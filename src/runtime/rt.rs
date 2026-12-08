// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

use std::{any::Any, cell::Cell, ffi::c_void, process::ExitCode, sync::Arc};

use gc_lite::{GcHeap, GcPartitionId, GcTrace, GcTraceCtx, GcTraceFn};

use crate::{
    Runtime,
    atom::{Atom, AtomInfo, AtomKind, AtomRegistry, JS_ATOM_HASH_PRIVATE, JS_ATOM_HASH_SYMBOL},
    builtins::{
        array_buffer::JSSharedArrayBufferFunctions, promise::JSHostPromiseRejectionTracker,
    },
    class::{init_static_class_defs, static_class_count},
    config::{
        GC_ALLOC_CHECK_INTERVAL, GC_ARENA_CAP, GC_ARENA_MAX_ALLOC, THREAD_STACK_LIMIT_MARGIN,
        VM_STACK_ARENA_CAP,
    },
    context::ContextPtr,
    error::Exception,
    function::BCWrapper,
    gc::gc::{GC_TYPE_REGISTRY, GcTraceCallbackFn},
    module::{
        ModuleLoadFn, ModuleNormalizeFn, js_default_module_loader, js_default_module_normalizer,
    },
    object::{JS_PROP_THROW, JS_PROP_THROW_STRICT, Promise, ShapeRegistry},
    string::{StringData, StringRef},
    utils::js_get_thread_stack_pointer,
    value::JSValue,
    vm_stack::{ExecMode, FrameIndex, VmStack},
};

use super::park::ParkState;

/// Default in-process shared-memory backend for `SharedArrayBuffer`.
///
/// The backing store is a plain heap allocation (`Box<[u8]>`) wrapped by the
/// engine in `Arc<RwLock<..>>` (see `ABufData::Shared`). This makes the buffer
/// genuinely shared across all views and contexts within the same process via
/// `Arc` reference counting; it is *not* shared across processes.
///
/// `sab_free` is a no-op: the actual deallocation happens when the last
/// `Arc` strong reference drops.
fn default_sab_funcs() -> JSSharedArrayBufferFunctions {
    fn sab_alloc(_opaque: *mut c_void, capacity: usize) -> Result<Box<[u8]>, i32> {
        let v = vec![0; capacity];
        Ok(v.into_boxed_slice())
    }
    const fn sab_free(_opaque: *mut c_void, _len: usize) {}
    JSSharedArrayBufferFunctions {
        sab_alloc,
        sab_free,
        sab_opaque: std::ptr::null_mut(),
    }
}

/// Run-preempt handler called when safepoint fuel is exhausted.
/// Return `true` to preempt/stop the current run at the safepoint; `false` to
/// continue (engine refills fuel). Runs cooperatively at VM safepoints only.
pub trait PreemptFn: Fn(&RuntimeImpl) -> bool {}
impl<C> PreemptFn for C where C: Fn(&RuntimeImpl) -> bool {}

/// Host-defined per-runtime state, attached once at creation via
/// [`Runtime::create_with`](super::Runtime::create_with) and accessed through
/// [`RuntimeImpl::user_state`] / [`RuntimeImpl::user_state_mut`].
///
/// The state participates in GC: every `gc_collect_in` traces it, so a host
/// state that holds `JSValue`s must implement [`GcTrace`] to mark them (a
/// state with no GC references can use an empty `trace`).
///
/// There is deliberately **no blanket impl**: requiring an explicit
/// `impl RuntimeUserState for MyState {}` means `user_state::<T>()` only
/// accepts the host's registered state types, rejecting arbitrary/mistyped `T`
/// at compile time. The concrete type is still erased in storage, so a call
/// that names a *different* registered type is caught by `debug_assert!` in
/// debug builds and by the downcast in release.
pub trait RuntimeUserState: Any + GcTrace {}

/// Placeholder state for runtimes created without host state
/// ([`Runtime::create`](super::Runtime::create)). Holds no GC references.
pub(super) struct DummyUserState;

impl GcTrace for DummyUserState {
    #[inline(always)]
    fn trace(&self, _: &mut GcTraceCtx) {}
}

impl RuntimeUserState for DummyUserState {}

pub struct RuntimeImpl {
    /// atom registry
    pub(crate) atom_registry: AtomRegistry,
    /// Per-runtime cached values for const atoms (string and symbol).
    pub(crate) const_atom_values: Vec<(u32, StringRef)>,

    /// shape registry
    pub(crate) shape_registry: ShapeRegistry,

    /// C-stack recursion limit in bytes: recursion may consume at most this
    /// many bytes below the eval-entry SP. `0` = auto mode — the guard then
    /// derives the line from the thread's real stack bottom (see
    /// `js_check_thread_stack_overflow`).
    pub(crate) thread_stack_limit: usize,
    pub(crate) thread_stack_limit_addr: usize, // armed C-stack limit address (strict mode only)
    pub(crate) thread_stack_top: usize,        // eval-entry SP; baseline for the strict limit

    /// Bump-arena frame storage for the stackless interpreter.
    /// All active frame headers and data buffers live here.
    pub(crate) vm_stack: VmStack,
    /// Current frame being executed by the trampoline, set before each
    /// iteration. Used by GC to double-trace the active frame's func_obj.
    pub(crate) active_frame_index: FrameIndex,

    /// current exception
    pub(crate) cur_exception: Exception,
    /// Process-level interrupt flag
    pub(crate) interrupt_code: Option<ExitCode>,

    /// pre-compiled regexp in parsing state.
    #[cfg(feature = "builtin_regexp")]
    pub(crate) regexp_precompiled: Vec<crate::builtins::regexp::RegExpData>,

    pub(crate) module_normalize_func: ModuleNormalizeFn,
    pub(crate) module_load_func: ModuleLoadFn,

    // timestamp for internal use in module evaluation
    pub(crate) module_async_evaluation_next_timestamp: i64,

    /// Base URL of the script being evaluated by the host `eval` entry point.
    ///
    /// Unlike `debug.filename` (only recoverable by walking the live frame
    /// stack), this is bound to the runtime for the duration of a host eval so
    /// that async callbacks (promise reactions, timers) — which run as
    /// independent root frames detached from the caller's frame chain — can
    /// still resolve relative URLs against the correct base. Set in
    /// `Context::eval` and never reset (the next host eval overwrites it), since
    /// async callbacks from the previous eval have already drained by then.
    pub(crate) eval_base_url: Atom,

    /// callbacks to allocate, free and clone SharedArrayBuffers
    pub(crate) sab_funcs: Option<JSSharedArrayBufferFunctions>,

    /// list of living contexts
    pub(crate) context_list: Vec<ContextPtr>,

    /// gc heap
    pub(crate) gc_heap: GcHeap,
    /// gc partition id
    pub(crate) gc_part_hot: GcPartitionId,
    /// Hold currently running job gc tracer, so that GC can trace it.
    pub(crate) gc_job: Option<Box<dyn GcTraceFn>>,
    /// user defined gc trace callbacks (closures, registered via `gc_set_trace_handler`).
    /// Multiple callbacks are supported; each runs at every GC.
    pub(crate) gc_user_trace: Vec<Box<dyn GcTraceFn>>,
    /// fn-pointer gc trace callbacks `(fn, opaque)` — used by native extensions
    /// (zapi `set_gc_trace_func`) to trace JS values held in thread_locals.
    pub(crate) gc_trace_fns: Vec<(GcTraceCallbackFn, *mut std::ffi::c_void)>,
    /// allocation counter for batched should_gc() check
    pub(crate) gc_alloc_count: u32,
    /// number of allocations between should_gc() checks
    pub(crate) gc_alloc_check_interval: u32,
    /// gc-stress mode: every allocation check requests a minor so the debug
    /// barrier validator runs on nearly every write. Debug + `gc_generations`
    /// builds only; toggled by `RuntimeImpl::gc_set_stress`.
    #[cfg(all(debug_assertions, feature = "gc_generations"))]
    pub(crate) gc_stress: bool,
    /// gc request flag
    pub(crate) gc_req: bool,
    /// minor collection request flag (`gc_generations`). A major request wins.
    #[cfg(feature = "gc_generations")]
    pub(crate) gc_minor_req: bool,
    /// `memory_used` at the end of the last minor/major: bytes allocated since
    /// then are the young-byte budget used to trigger a minor.
    #[cfg(feature = "gc_generations")]
    pub(crate) young_base: usize,
    /// Young-byte threshold (`0` = minor disabled). Derived from the major
    /// threshold and adapted by the minor survival rate.
    #[cfg(feature = "gc_generations")]
    pub(crate) young_threshold: usize,
    /// Lower bound for `young_threshold` (`max(initial_major/8, GC_ARENA_CAP)`).
    #[cfg(feature = "gc_generations")]
    pub(crate) young_min: usize,
    /// Survive this many minors before promotion (X; `1` = promote-once).
    #[cfg(feature = "gc_generations")]
    pub(crate) young_promote_after: u8,

    /// Completed collection counters (Phase 0 observability). Updated only in
    /// the collection epilogue, never on the allocation hot path.
    ///
    /// Minor counters only exist in generational builds; `gc_minor_count()` and
    /// `gc_minor_freed()` return 0 without the feature. Major counters and the
    /// shared elapsed time are needed in every build (majors always run).
    #[cfg(feature = "gc_generations")]
    pub(crate) gc_minor_count: u64,
    pub(crate) gc_major_count: u64,
    /// Cumulative bytes reclaimed and time spent in completed collections.
    #[cfg(feature = "gc_generations")]
    pub(crate) gc_minor_freed: usize,
    pub(crate) gc_major_freed: usize,
    pub(crate) gc_time_ns: u64,

    /// Rooted pending Promises that must survive GC even if no user code holds a reference.
    pub(crate) gc_pending_promises: Vec<Promise>,
    /// Rooted pending async-function execution states. An AsyncState escapes its
    /// allocating scope at the first suspend; rooting it here (added on
    /// creation, removed at completion in `AsyncState::execute`) guarantees
    /// the resumable state survives GC regardless of promise-reaction edges.
    pub(crate) gc_pending_async_states: Vec<crate::function::AsyncState>,

    /// Per-runtime promise future registry (was thread_local, moved here
    /// to support multiple runtimes per thread).
    #[cfg(feature = "async_support")]
    pub(crate) promise_future_registry: crate::builtins::promise::PromiseFutureRegistry,

    #[deprecated]
    pub(crate) host_promise_rejection_tracker: Option<JSHostPromiseRejectionTracker>,
    #[deprecated]
    pub(crate) host_promise_rejection_tracker_opaque: *mut c_void,

    /// Cooperative preempt hook (bytecode safepoints). Not a runtime
    /// termination interrupt (`interrupt()` / `take_interrupt()`).
    pub(crate) preempt_handler: Option<Box<dyn PreemptFn>>,
    /// Fuel budget between preempt checks. 0 disables preempt checks.
    pub(crate) preempt_fuel: u32,

    /// Event-loop park state: lets `Parked` rounds suspend the driving thread
    /// (async parker thread / sync condvar) instead of hot-spinning. Shared
    /// externally through [`crate::WakeHandle`] for IO producers to wake us.
    pub(crate) park: Arc<ParkState>,

    /// Monotonically increasing counter for ShapeImpl::uid.
    /// Incremented on every shape allocation to guarantee unique shape IDs.
    /// Used by inline cache to detect ABA reuse of shape memory addresses.
    pub(crate) next_shape_uid: Cell<u32>,

    /// Pending FinalizationRegistry cleanups collected during GC.
    /// Each entry is (callback, held_value, context).
    #[cfg(feature = "builtin_weakref")]
    pub(crate) finrec_pending_cleanups: Vec<(JSValue, JSValue, ContextPtr)>,

    /// Host-controlled per-agent `AgentCanSuspend()` flag. `Atomics.wait`
    /// throws a TypeError when this is false (e.g. the main host thread under
    /// test262's `CanBlockIsFalse` flag), and blocks otherwise.
    pub(crate) agent_can_suspend: bool,

    /// Number of outstanding `Atomics.waitAsync` waiters registered by this
    /// runtime and not yet settled. Per-runtime (was a process-global static):
    /// a global count let a `waitAsync` in runtime A keep every other runtime's
    /// tick handler polling (`cross-runtime interference`). It is an `Arc` so
    /// the detached worker thread that settles the wait can decrement the count
    /// of the runtime that registered the waiter after the runtime is gone.
    #[cfg(feature = "builtin_atomic")]
    pub(crate) atomics_wait_async_count: std::sync::Arc<std::sync::atomic::AtomicUsize>,

    // ── zapi native extension state ──
    #[cfg(feature = "zapi")]
    pub(crate) zapi_next_serial: std::sync::atomic::AtomicI32,
    #[cfg(feature = "zapi")]
    pub(crate) zapi_body_registry:
        std::sync::Mutex<std::collections::HashMap<i32, (zuqe_zapi::ffi::ZqBodyFn, i32)>>,
    /// Per-runtime zapi class table: each entry pairs the engine-native
    /// `ClassDef` with the extension's ABI `ZqClassDef`. Class ids are assigned
    /// as `static_class_count() + index`, independently per runtime.
    #[cfg(feature = "zapi")]
    pub(crate) zapi_class_defs: Vec<crate::zapi::ZapiClassDef>,
    /// Owns the `ZapiTraceReg` allocations referenced by `gc_trace_fns` entries
    /// registered by zapi extensions. Boxed so the raw pointer stored in
    /// `gc_trace_fns` survives this Vec's growth; freed when the runtime drops.
    #[cfg(feature = "zapi")]
    pub(crate) zapi_gc_tracers: Vec<Box<crate::zapi::ZapiGcTracer>>,
    /// Owns the NUL-terminated copies of string constants installed on class
    /// prototypes at runtime (`ZqMember::const_str`). `FieldDef::STR` keeps a
    /// `&'static str` that the engine materializes lazily on first JS access, so
    /// the bytes must outlive every property of this runtime. They are freed
    /// with the runtime - declared after `gc_heap`, so the heap goes first.
    #[cfg(feature = "zapi")]
    pub(crate) zapi_class_strs: Vec<std::ffi::CString>,
    /// Live instances of zapi classes (`gc_generations` only).
    ///
    /// The zapi ABI has no write-barrier entry point, so an extension can write
    /// a young node into the opaque payload of an old instance without the GC
    /// knowing. Root-tracing every live instance on a minor re-traces those
    /// payloads through the extension's `gc_trace` callback, which closes that
    /// gap without an ABI change. Pruned on each minor; extensions normally
    /// hold few instances.
    #[cfg(all(feature = "zapi", feature = "gc_generations"))]
    pub(crate) zapi_instances: Vec<gc_lite::GcWeak<crate::object::ObjectImpl>>,
    /// Runtime-finalize hooks of the zapi modules imported into this runtime
    /// (deduped by pointer). Called once each, in reverse import order, at the
    /// end of `finalize()` so extensions can release runtime-scoped native
    /// state after the GC heap is gone. See `ZqModuleInfo::runtime_finalize`.
    #[cfg(feature = "zapi")]
    pub(crate) zapi_module_finalizers: Vec<unsafe extern "C" fn(*mut zuqe_zapi::ffi::ZqRuntime)>,

    //
    // ── MULTI-RUNTIME JOIN ──
    //
    pub(crate) join_state: JoinState,

    /// Child runtimes of this runtime, held **weakly**. The host's handle is
    /// the only strong owner of a child: dropping it ends the child's life
    /// immediately, and the parent stops ticking it. Children are ticked from
    /// this runtime's `tick()`; dead entries are pruned on the next round.
    ///
    /// `pub(super)` rather than `pub(crate)`: the tick list is engine-internal
    /// bookkeeping, and only the runtime module may touch it.
    #[cfg(feature = "child_runtime")]
    pub(super) children: Vec<std::rc::Weak<std::cell::UnsafeCell<RuntimeImpl>>>,
    /// The parent of this child runtime, held **strongly**: a child keeps its
    /// parent alive, so a parent always outlives its children and keeps
    /// driving them. The dependency direction is child → parent, which is the
    /// direction the tree is actually driven in.
    ///
    /// This is also the role marker: `None` means a root runtime, `Some` a
    /// child. Hosts gate process/thread-global features (signals, process
    /// exit, terminal control, ...) on [`Self::is_root`].
    ///
    /// The link is established in exactly one place —
    /// [`Runtime::create_child_with`](super::Runtime::create_child_with) — so
    /// the parent chain stays a tree: a runtime is never its own parent.
    #[cfg(feature = "child_runtime")]
    pub(super) parent: Option<super::Runtime>,

    /// Host-provided user state. Fixed at creation; the box is owned by the
    /// runtime and dropped with it. The object itself may still be mutated
    /// through [`RuntimeImpl::user_state_mut`].
    pub(crate) user_state: Box<dyn RuntimeUserState>,
    /// Concrete type of `user_state`, recorded only in debug builds so a
    /// mismatched `user_state::<T>()` fails as early as possible with a clear
    /// message. Not stored in release (the downcast still guards it).
    #[cfg(debug_assertions)]
    pub(crate) user_state_type: std::any::TypeId,

    /// Attached JIT, if any (feature `jit`). Not traced by GC: it holds no
    /// `JSValue`s — the interpreter remains the only owner of frame state.
    #[cfg(feature = "jit")]
    pub(crate) jit: Option<Box<crate::jit::JitState>>,
}

impl Drop for RuntimeImpl {
    fn drop(&mut self) {
        self.finalize();
    }
}

/// State of a runtime within a [`JoinNextFuture`](super::JoinNextFuture) stream.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum JoinState {
    /// Being ticked, not yet idle.
    Active = 0,
    /// `tick()` returned Idle, waiting to be yielded.
    Idle = 1,
    /// Already yielded to the caller.
    Yielded = 2,
}
impl RuntimeImpl {
    /// Clonable handle for external producers (IO threads / tokio tasks) to
    /// wake a parked event loop — call `wake()` after pushing new work into a
    /// channel or result slot so the next `tick()` sees it promptly.
    pub fn wake_handle(&self) -> crate::runtime::WakeHandle {
        crate::runtime::WakeHandle(self.park.clone())
    }

    /// Return the cached value (String or Symbol) for a const atom,
    /// minting and caching one on first use. The node is a GC root with
    /// AtomInfo carrying the const atom id, so `to_atom` round-trips and
    /// symbol `===` (id-based) work correctly. Strings use content-based
    /// hash; symbols use `JS_ATOM_HASH_SYMBOL`/`JS_ATOM_HASH_PRIVATE`.
    pub(crate) fn const_atom_value(&mut self, id: u32) -> Result<StringRef, i32> {
        debug_assert!(
            crate::atom::is_const_atom(id),
            "const_atom_value called with non-const atom id {id}"
        );
        if let Some((_, s)) = self.const_atom_values.iter().find(|(k, _)| *k == id) {
            return Ok(*s);
        }

        let atom = Atom::from_id(id);
        let kind = atom.const_kind();
        // The const table only produces String (text_hash) and Symbol kinds.
        // Symbols carry a type-marker atom_hash so generic descriptor
        // inspection (`is_normal_desc_string`) treats the node as a normal
        // well-known symbol; Private_brand keeps its brand marker.
        let atom_hash = match kind {
            AtomKind::Symbol => {
                if atom == Atom::CONST_Private_brand {
                    JS_ATOM_HASH_PRIVATE
                } else {
                    JS_ATOM_HASH_SYMBOL
                }
            }
            _ => atom.const_text_hash(),
        };
        let s = StringRef::create_root(
            self,
            StringData::from_static(atom.const_str()),
            Some(AtomInfo::new(
                std::num::NonZeroU32::new(id).unwrap(),
                kind,
                atom_hash,
            )),
        )?;

        self.const_atom_values.try_reserve(1).map_err(|_| -1)?;
        self.const_atom_values.push((id, s));
        Ok(s)
    }

    /// Enable/disable the fallback quantum poll for the parked event loop.
    ///
    /// `ms > 0`: every park is capped at this interval — a producer that
    /// misses its wake degrades to a cheap periodic poll instead of a lost
    /// wakeup. `ms = 0` (the default): purely event driven — every `Again`
    /// waiting point must have a wake source (wake channel, slot
    /// commit/drop, timer deadline, signal) or the loop sleeps forever.
    /// Call on the runtime's own thread; takes effect on the next park.
    #[cfg(feature = "quantum_poll")]
    pub fn use_quantum_poll(&self, ms: u32) {
        self.park.set_quantum_ms(ms);
    }

    /// Inject the host's deadline waker: called on the JS thread whenever the
    /// event loop parks with a deadline (timer / quantum fallback); the
    /// implementation must arrange for the loop to be woken at (or after)
    /// that instant, e.g. `tokio::spawn(sleep_until(at)).await` +
    /// `WakeHandle::wake`. Async hosts must install one, or timer deadlines
    /// never fire. Call before running any script.
    pub fn set_deadline_waker(&mut self, waker: std::sync::Arc<crate::runtime::DeadlineWaker>) {
        *self.park.deadline_waker.lock().unwrap() = Some(waker);
    }

    pub(super) fn new(user_state: Box<dyn RuntimeUserState>) -> Result<Self, i32> {
        // Record the concrete state type before the box is moved into the struct.
        #[cfg(debug_assertions)]
        let user_state_type = {
            let any: &dyn Any = user_state.as_ref();
            any.type_id()
        };

        // create gc heap and partition for this runtime
        let mut gc_heap = GcHeap::new(&GC_TYPE_REGISTRY);
        gc_heap.set_memory_limit(0); // no memory limit
        gc_heap.set_gc_threshold(8); // small threshould to trigger gc ASAP

        let gc_part_id = gc_heap.create_partition(GC_ARENA_CAP, GC_ARENA_MAX_ALLOC);

        // `VM_STACK_ARENA_CAP` is expressed in bytes, calc (bytes / sizeof(JSValue)) for slots capacity
        let arena_cap = VM_STACK_ARENA_CAP / std::mem::size_of::<JSValue>();

        let mut rt = Self {
            atom_registry: AtomRegistry::new(),
            const_atom_values: Vec::new(),
            shape_registry: ShapeRegistry::new(),

            vm_stack: VmStack::with_capacity(arena_cap),
            active_frame_index: FrameIndex::NULL,

            sab_funcs: Some(default_sab_funcs()),

            eval_base_url: Atom::NULL,

            context_list: Vec::with_capacity(1),

            // No strict limit by default: auto mode, derived from the real
            // thread stack bottom at check time.
            thread_stack_limit: 0,
            thread_stack_top: 0,
            thread_stack_limit_addr: 0,

            cur_exception: Exception::No,
            interrupt_code: None,

            #[cfg(feature = "builtin_regexp")]
            regexp_precompiled: Vec::new(),

            module_normalize_func: js_default_module_normalizer,
            module_load_func: js_default_module_loader,
            module_async_evaluation_next_timestamp: 0,

            gc_heap,
            gc_part_hot: gc_part_id,
            gc_job: None,
            gc_req: false,
            #[cfg(feature = "gc_generations")]
            gc_minor_req: false,
            #[cfg(feature = "gc_generations")]
            young_base: 0,
            #[cfg(feature = "gc_generations")]
            young_threshold: 0,
            #[cfg(feature = "gc_generations")]
            young_min: 0,
            // Debug builds promote after one minor: the shorter young phase
            // exposes a missing old→young barrier sooner. Release keeps two.
            #[cfg(feature = "gc_generations")]
            young_promote_after: if cfg!(debug_assertions) { 1 } else { 2 },
            #[cfg(feature = "gc_generations")]
            gc_minor_count: 0,
            gc_major_count: 0,
            #[cfg(feature = "gc_generations")]
            gc_minor_freed: 0,
            gc_major_freed: 0,
            gc_time_ns: 0,
            gc_alloc_count: 0,
            gc_alloc_check_interval: GC_ALLOC_CHECK_INTERVAL,
            #[cfg(all(debug_assertions, feature = "gc_generations"))]
            gc_stress: false,
            gc_user_trace: Vec::new(),
            gc_trace_fns: Vec::new(),
            gc_pending_promises: Vec::new(),
            gc_pending_async_states: Vec::new(),

            preempt_handler: None,
            preempt_fuel: 0,

            park: Arc::new(ParkState::new()),

            next_shape_uid: Cell::new(1),
            #[cfg(feature = "builtin_weakref")]
            finrec_pending_cleanups: Vec::new(),

            agent_can_suspend: true,

            #[cfg(feature = "builtin_atomic")]
            atomics_wait_async_count: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),

            #[cfg(feature = "async_support")]
            promise_future_registry: crate::builtins::promise::PromiseFutureRegistry::new(),

            #[cfg(feature = "zapi")]
            zapi_next_serial: std::sync::atomic::AtomicI32::new(1),
            #[cfg(feature = "zapi")]
            zapi_body_registry: std::sync::Mutex::new(std::collections::HashMap::new()),
            #[cfg(feature = "zapi")]
            zapi_class_defs: Vec::new(),
            #[cfg(feature = "zapi")]
            zapi_gc_tracers: Vec::new(),
            #[cfg(feature = "zapi")]
            zapi_class_strs: Vec::new(),
            #[cfg(feature = "zapi")]
            zapi_module_finalizers: Vec::new(),
            #[cfg(all(feature = "zapi", feature = "gc_generations"))]
            zapi_instances: Vec::new(),

            host_promise_rejection_tracker_opaque: std::ptr::null_mut(),
            host_promise_rejection_tracker: None,

            join_state: JoinState::Active,
            #[cfg(feature = "child_runtime")]
            children: Vec::new(),
            #[cfg(feature = "child_runtime")]
            parent: None,

            user_state,
            #[cfg(debug_assertions)]
            user_state_type,
            #[cfg(feature = "jit")]
            jit: None,
        };

        rt.refresh_thread_stack_top();

        init_static_class_defs()?;

        // Startup allocations belong to "already accounted" memory: rebase the
        // young budget and derive it from the (tiny) initial major threshold.
        #[cfg(feature = "gc_generations")]
        {
            rt.young_base = rt.gc_heap.memory_used();
            rt.young_min = (rt.gc_heap.gc_threshold() / 8).max(GC_ARENA_CAP / 2);
            rt.young_threshold = rt.young_min;
        }

        Ok(rt)
    }

    /// unique id for this runtime
    #[inline(always)]
    pub fn id(&self) -> usize {
        self as *const Self as usize
    }

    /// The attached JIT state, if a JIT is attached (feature `jit`).
    #[cfg(feature = "jit")]
    #[inline(always)]
    pub(crate) fn jit(&self) -> Option<&crate::jit::JitState> {
        self.jit.as_deref()
    }

    /// Borrow the host state attached at creation.
    ///
    /// `T` must be the exact type passed to
    /// [`Runtime::create_with`](super::Runtime::create_with). Debug builds trip
    /// a `debug_assert!` on mismatch; release builds panic from the downcast.
    pub fn user_state<T: RuntimeUserState>(&self) -> &T {
        #[cfg(debug_assertions)]
        debug_assert_eq!(
            self.user_state_type,
            std::any::TypeId::of::<T>(),
            "user_state type mismatch: requested {}",
            std::any::type_name::<T>()
        );
        let any: &dyn Any = self.user_state.as_ref();
        any.downcast_ref::<T>().expect("user_state type mismatch")
    }

    /// Mutably borrow the host state attached at creation. The state object can
    /// be mutated, but the slot itself is fixed at creation (no setter).
    pub fn user_state_mut<T: RuntimeUserState>(&mut self) -> &mut T {
        #[cfg(debug_assertions)]
        debug_assert_eq!(
            self.user_state_type,
            std::any::TypeId::of::<T>(),
            "user_state type mismatch: requested {}",
            std::any::type_name::<T>()
        );
        let any: &mut dyn Any = self.user_state.as_mut();
        any.downcast_mut::<T>().expect("user_state type mismatch")
    }

    /// Whether this is a root runtime (`Runtime::create`), as opposed to a
    /// child runtime (`Runtime::create_child`). Marker only — tick/GC are
    /// unaffected. Hosts gate process/thread-global features on this.
    #[cfg(feature = "child_runtime")]
    #[inline(always)]
    pub const fn is_root(&self) -> bool {
        self.parent.is_none()
    }

    /// Whether this is a child runtime created via `Runtime::create_child`.
    #[cfg(feature = "child_runtime")]
    #[inline(always)]
    pub const fn is_child(&self) -> bool {
        self.parent.is_some()
    }

    /// The parent of this child runtime, if any.
    ///
    /// A child holds its parent strongly, so the parent always outlives it.
    #[cfg(feature = "child_runtime")]
    pub fn parent(&self) -> Option<super::Runtime> {
        self.parent.clone()
    }

    /// Whether this runtime still has an outstanding `Atomics.waitAsync`
    /// waiter that has not yet settled. Host event loops register a tick
    /// handler returning this to keep polling while the worker thread resolves
    /// the promise. Per-runtime: a `waitAsync` in one runtime never reports
    /// pending work in another.
    #[cfg(feature = "builtin_atomic")]
    pub fn has_pending_wait_async(&self) -> bool {
        self.atomics_wait_async_count
            .load(std::sync::atomic::Ordering::Relaxed)
            > 0
    }

    /// Total number of classes known to this runtime
    #[inline(always)]
    pub(crate) fn class_count(&self) -> usize {
        #[cfg(feature = "zapi")]
        {
            static_class_count() + self.zapi_class_defs.len()
        }
        #[cfg(not(feature = "zapi"))]
        {
            static_class_count()
        }
    }

    /// (Re)arm `thread_stack_limit_addr` (the C-stack limit the guard checks), in this order of
    /// precedence:
    ///
    /// 1. `thread_stack_limit` (strict mode): `thread_stack_limit` bytes below the
    ///    eval-entry SP.
    /// 2. The current thread's real stack bottom plus `THREAD_STACK_LIMIT_MARGIN` —
    ///    the engine queries the thread's own bounds, so this is fixed for the
    ///    thread's lifetime and recomputed when re-armed.
    /// 3. No limit address (`0`): the platform can't report the thread's stack
    ///    bottom and no strict limit was set, so unbounded recursion would crash.
    fn update_thread_stack_limit(&mut self) {
        self.thread_stack_limit_addr = if self.thread_stack_limit != 0 {
            self.thread_stack_top - self.thread_stack_limit
        } else {
            let bottom = crate::utils::js_get_thread_stack_bottom();
            if bottom != 0 {
                bottom + THREAD_STACK_LIMIT_MARGIN
            } else {
                if !Runtime::CAN_AUTO_THREAD_STACK_LIMIT {
                    log::warn!(
                        "auto mode C-stack guard unavailable: this platform can't \
                         report the thread stack bottom; unbounded recursion will crash \
                         the process. Set a strict thread stack limit to keep the guard."
                    );
                }
                0 // no guard line
            }
        };
    }

    /// Set the C-stack recursion limit in bytes: JS recursion may consume at
    /// most this much native stack below the eval-entry SP. `0` (default) =
    /// auto mode — the guard is derived from the thread's real stack bottom,
    /// keeping `THREAD_STACK_LIMIT_MARGIN` head-room for the throw path.
    ///
    /// Will throw stack overflow error when stack using exceeds this limit.
    pub fn set_thread_stack_limit(&mut self, nbytes: usize) {
        self.thread_stack_limit = nbytes;
        self.update_thread_stack_limit();
    }

    /// Refresh the eval-entry stack top and re-arm the C-stack guard line.
    /// Called at the outermost eval entry point: after Rust-side init has
    /// unwound, `thread_stack_top` anchors at the shallowest frame so the strict
    /// limit, if set, is measured from there.
    pub(crate) fn refresh_thread_stack_top(&mut self) {
        self.thread_stack_top = js_get_thread_stack_pointer();
        self.update_thread_stack_limit();
    }

    /// Resize the bump-arena used for frame storage. Returns `Err(())` when the
    /// host cannot allocate the requested size (caller raises `throw_stack_fail`).
    pub fn set_vm_stack_arena(&mut self, size: usize) -> Result<(), ()> {
        self.vm_stack.set_arena_capacity(size)
    }

    /// Set the maximum total live virtual stack size in bytes (bump + heap).
    /// Exceeding it raises `throw_stack_depth_exceeded` on the next frame alloc.
    pub const fn set_vm_stack_limit(&mut self, bytes: usize) {
        self.vm_stack.set_vm_stack_limit(bytes);
    }

    /// Peek current exception
    #[inline(always)]
    pub const fn exception(&self) -> Exception {
        self.cur_exception
    }

    #[inline(always)]
    pub fn clear_exception(&mut self) {
        std::mem::take(&mut self.cur_exception);
    }

    /// put a new exception to cur_exception. The old exception is discarded.
    /// The new value must have been removed from scope protection by the caller
    /// (e.g., via `ScopedContext::throw` which calls `remove_node`).
    #[cold]
    pub(crate) fn set_exception(&mut self, exc: Exception) {
        #[cfg(debug_assertions)]
        if let Exception::Error(val) = &exc
            && let Some(n) = val.as_gc_node()
        {
            unsafe {
                debug_assert!(
                    !n.as_ref().is_local(),
                    "exception value must not be LOCAL when stored in cur_exception"
                );

                n.as_ref().debug_assert_node_valid_simple();
            }
        }

        self.cur_exception = exc;
    }

    /// Set the interrupt flag with given exit code.
    /// Unlike set_exception(), this does NOT go through the Exception mechanism.
    pub const fn interrupt(&mut self, code: ExitCode) {
        self.interrupt_code = Some(code);
    }

    /// Take the interrupt exit code, if any. Clears the flag.
    pub const fn take_interrupt(&mut self) -> Option<ExitCode> {
        self.interrupt_code.take()
    }

    /// Whether an interrupt flag is set. Use this instead of
    /// `interrupt_code.is_some()` at hot-path check sites.
    #[inline(always)]
    pub const fn has_interrupt(&self) -> bool {
        self.interrupt_code.is_some()
    }

    /// Get mutable reference to the VmStack for stackless frame ops.
    #[inline(always)]
    pub(crate) const fn vm_stack_mut(&mut self) -> &mut VmStack {
        &mut self.vm_stack
    }

    /// Get immutable reference to the VmStack.
    #[inline(always)]
    pub(crate) const fn vm_stack(&self) -> &VmStack {
        &self.vm_stack
    }

    /// Whether the innermost active frame executes JS bytecode.
    ///
    /// This answers "who owns the current GC scope", not "who called":
    ///
    /// - `true`  — the scope belongs to a JS frame. Values allocated there are
    ///   backed by the traced arena stack once the frame stores them, so call
    ///   results may drop their LOCAL protection while a callee runs.
    /// - `false` — a native frame or a host context. Such scopes are
    ///   short-lived, and the values they hold live in Rust locals that the GC
    ///   cannot see, so LOCAL protection must be kept.
    ///
    /// `BCWrapper` (not the narrow `BytecodeFunction` cast) is used on purpose:
    /// generator and async frames are bytecode carriers too, and classifying
    /// them as native would silently reintroduce the caller-scope leak.
    pub(crate) fn is_bytecode_frame_active(&self) -> bool {
        !self.active_frame_index.is_null()
            && BCWrapper::try_from(JSValue::from(
                self.vm_stack.frame(self.active_frame_index).func_obj,
            ))
            .is_ok()
    }

    /// get current running function
    pub(crate) fn current_function(&self) -> JSValue {
        if !self.active_frame_index.is_null() {
            let head = self.vm_stack.frame(self.active_frame_index);
            head.func_obj.into()
        } else {
            JSValue::UNDEFINED
        }
    }

    /// test if current stack-frame is in strict mode.
    pub(crate) fn is_strict_mode(&self) -> bool {
        if !self.active_frame_index.is_null() {
            let idx = self.active_frame_index.as_usize();
            self.vm_stack
                .frames
                .get(idx)
                .is_some_and(|head| head.mode.contains(ExecMode::STRICT))
        } else {
            false
        }
    }

    /// test if allowed to throw error according to `flags`
    #[inline(always)]
    pub fn can_throw(&self, flags: u32) -> bool {
        flags & JS_PROP_THROW != 0 || (flags & JS_PROP_THROW_STRICT != 0 && self.is_strict_mode())
    }

    fn finalize(&mut self) {
        log::trace!("[rt_fin] {self:p}");

        self.cur_exception = Exception::default();

        self.interrupt_code = None;

        // clear pending FinalizationRegistry cleanups (no context to queue them)
        #[cfg(feature = "builtin_weakref")]
        self.finrec_pending_cleanups.clear();

        // Partition release with a host pre-drop pass:
        //
        // Phase 1a (prepare, &GcHeap): clear scope caches + weak slots, take
        //   the node link WITHOUT dropping payloads.
        // Phase 1b (pre-drop, &mut self): run runtime side-effects for dying
        //   payloads (atom removal, object finalize) through the runtime's
        //   own &mut self — no drop_fn executes here, so no re-entrancy.
        // Phase 1c (drop): payload Drop impls are trivial (no RuntimeImpl
        //   access) — re-entrancy is impossible by construction.
        // Phase 2 (dealloc, &mut self): free the memory of all finalized
        //   nodes. No Drop callbacks run here.
        //
        // Before Phase 1 we pop gc_top_scope from all contexts so that
        // ContextImpl::drop finds gc_top_scope == None and skips the
        // gc_heap_mut() access entirely.

        // Pre-step: pop gc_top_scope from all contexts.
        for ctx_ptr in &mut self.context_list {
            drop(ctx_ptr.gc_top_scope.take());
        }

        self.context_list.clear();
        self.shape_registry.clear();

        let pid = self.gc_part_id();
        let link = self.gc_heap().finalize_partition_prepare(pid);
        if let Some(link) = link {
            self.pre_drop_cleanup(&link);

            let registry = self.gc_heap().type_registry();
            gc_lite::GcHeap::sweep_drop_payloads(&link, registry);

            self.gc_heap_mut().dealloc_partition(pid, link);
        }

        // zapi module runtime-finalize: the GC heap is gone and no trace
        // callback can run again, so extensions can safely release their
        // runtime-scoped native state (thread_locals, boxed GC-trace opaques).
        // Reverse import order (LIFO, like destructors). The callback must not
        // call any JS API.
        #[cfg(feature = "zapi")]
        {
            let finalizers = std::mem::take(&mut self.zapi_module_finalizers);
            let rt = self as *mut RuntimeImpl as *mut zuqe_zapi::ffi::ZqRuntime;
            for f in finalizers.into_iter().rev() {
                unsafe { f(rt) };
            }
        }
    }
    /// Process pending FinalizationRegistry cleanups.
    /// Called after GC to queue oneshot jobs for collected targets.
    #[cfg(feature = "builtin_weakref")]
    pub(crate) fn process_finrec_cleanups(&mut self) {
        use crate::microtask::OneshotJob;
        use std::ops::DerefMut;

        let pending = std::mem::take(&mut self.finrec_pending_cleanups);
        if pending.is_empty() {
            return;
        }

        for (callback, held_value, mut ctx_ptr) in pending {
            // Check if the context is still alive
            if !self.context_list.contains(&ctx_ptr) {
                continue;
            }

            let job = OneshotJob {
                runnable: Box::new(move |cx| {
                    callback.call(cx, JSValue::UNDEFINED, &[held_value])?;
                    Ok(())
                }),
                gc_trace: Some(Box::new(move |gcx| {
                    callback.trace(gcx);
                    held_value.trace(gcx);
                })),
            };

            // Push the job directly to the context's oneshot queue
            let ctx_impl: &mut crate::context::ContextImpl = DerefMut::deref_mut(&mut ctx_ptr);
            ctx_impl.oneshot_jobs.push_back(job);
        }
    }
}

pub(crate) fn js_check_thread_stack_overflow(rt: &RuntimeImpl, alloca_size: usize) -> bool {
    // `thread_stack_limit_addr` is the pre-armed limit address (auto or strict mode); the
    // hot path only compares.
    let sp = js_get_thread_stack_pointer() - alloca_size;
    rt.thread_stack_limit_addr > 0 && sp < rt.thread_stack_limit_addr
}

#[cfg(test)]
mod tests {
    use super::*;

    struct HostState {
        n: i32,
    }
    impl GcTrace for HostState {
        fn trace(&self, _: &mut GcTraceCtx) {}
    }
    impl RuntimeUserState for HostState {}

    #[test]
    fn user_state_roundtrip() {
        let mut rt = crate::Runtime::create_with(HostState { n: 7 }).unwrap();
        assert_eq!(rt.user_state::<HostState>().n, 7);
        rt.user_state_mut::<HostState>().n = 9;
        assert_eq!(rt.user_state::<HostState>().n, 9);
    }

    #[test]
    fn default_user_state() {
        let rt = crate::Runtime::create().unwrap();
        let _: &DummyUserState = rt.user_state::<DummyUserState>();
    }

    #[test]
    #[cfg(feature = "gc_generations")]
    fn promote_zero_disables_minor_and_reenables() -> Result<(), i32> {
        let mut rt = crate::Runtime::create()?;
        let before = rt.gc_minor_count();

        rt.gc_set_promote_after(0);
        assert_eq!(rt.young_threshold, 0, "0 must disable the minor budget");
        assert_eq!(rt.gc_minor(), 0, "gc_minor must be a no-op when disabled");
        assert_eq!(rt.gc_minor_count(), before);
        rt.gc_minor_request();
        rt.gc_collect_dispatch();
        assert_eq!(rt.gc_minor_count(), before, "no minor request may fire");

        rt.gc_set_promote_after(2);
        assert!(rt.young_threshold > 0, "2 must restore the minor budget");
        assert_eq!(rt.gc_minor(), 0, "empty heap frees nothing");
        assert_eq!(rt.gc_minor_count(), before + 1);

        rt.gc_set_promote_after(9);
        assert_eq!(rt.young_promote_after, 2, "values above 2 clamp to 2");
        Ok(())
    }

    #[test]
    fn gc_counters_track_completed_collections() -> Result<(), i32> {
        use crate::eval::{EvalFlags, EvalName, EvalType};

        let mut rt = crate::Runtime::create()?;
        let mut ctx = rt.create_context(crate::ScopedContext::ECMA_CONTEXT_SETUP)?;
        ctx.eval(
            b"for (let i = 0; i < 10000; i++) { ({ a: i }); }",
            &EvalName::Name("gc-counters.js".into()),
            EvalType::Global,
            EvalFlags::empty(),
        )?;

        let majors = rt.gc_major_count();
        rt.gc_collect();

        assert_eq!(rt.gc_major_count(), majors + 1);
        #[cfg(not(feature = "gc_generations"))]
        assert_eq!(
            rt.gc_minor_count(),
            0,
            "no minor collections without the feature"
        );
        assert!(rt.gc_major_freed() > 0, "major freed bytes accumulate");
        assert!(rt.gc_time_ns() > 0, "major time accumulates");
        Ok(())
    }
}
