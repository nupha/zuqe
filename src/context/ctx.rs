// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

use std::{
    cell::Cell,
    collections::VecDeque,
    ffi::c_void,
    ptr::NonNull,
    time::{SystemTime, UNIX_EPOCH},
};

use gc_lite::{GcHead, GcHeap, GcNode, GcRef, GcScope, GcScopeStackId, GcTrace, GcTraceCtx};

use crate::{
    JS_CLASS_ARRAY_BUFFER, JS_CLASS_ASYNC_FROM_SYNC_ITERATOR, JS_CLASS_ASYNC_FUNCTION,
    JS_CLASS_ASYNC_GENERATOR, JS_CLASS_ASYNC_GENERATOR_FUNCTION, JS_CLASS_ASYNC_ITERABLE_ITERATOR,
    JS_CLASS_DATAVIEW, JS_CLASS_FLOAT64_ARRAY, JS_CLASS_GENERATOR, JS_CLASS_GENERATOR_FUNCTION,
    JS_CLASS_ITERATOR, JS_CLASS_ITERATOR_CONCAT, JS_CLASS_ITERATOR_HELPER, JS_CLASS_ITERATOR_WRAP,
    JS_CLASS_ITERATOR_ZIP, JS_CLASS_PROMISE, JS_CLASS_SHARED_ARRAY_BUFFER, JS_CLASS_UINT8C_ARRAY,
    OneshotJob, PollingJob, ScopeResult,
    atom::Atom,
    builtins::global::js_global_props,
    class::ClassID,
    context::{ScopedContext, scope::GcScopeType},
    error::STD_ERROR_COUNT,
    gcref_wrapper,
    module::{JSFreeModuleEnum, ModuleDef, js_free_modules},
    object::{JS_PROP_CONFIGURABLE, JS_PROP_WRITABLE, Object, Shape},
    runtime::{RuntimeImpl, RuntimePtr},
    value::JSValue,
};

/// Size of [`ContextImpl::func_shapes`]: one slot per
/// [`FunctionKind`](crate::function::FunctionKind) × `has_prototype`.
pub(crate) const FUNC_SHAPE_COUNT: usize = 8;

/// Class prototype and constructor object
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct ProtoCtorPair {
    pub(crate) proto: Option<Object>,
    pub(crate) ctor: Option<Object>,
}

/// An execution context, holds environment with global object, calling stack, and execution state.
pub struct ContextImpl {
    rt: RuntimePtr,

    /// Class prototypes+constructors slot.
    pub(crate) class_slots: Vec<ProtoCtorPair>,
    /// Standard error prototypes slot.
    pub(crate) error_protos: [JSValue; STD_ERROR_COUNT],

    pub(crate) iterator_proto: Option<Object>,
    pub(crate) async_iterator_proto: Option<Object>,

    /// Initial shape for Array objects
    pub(crate) array_shape: Option<Shape>,

    /// Cached shapes for function objects, indexed by
    /// `FunctionKind as usize * 2 + has_prototype` (VM-P7a). Holds the
    /// `length`/`name`(/`prototype`) slots every function object carries, so a
    /// closure is created with one shape instead of three transitions.
    pub(crate) func_shapes: [Option<Shape>; FUNC_SHAPE_COUNT],

    pub(crate) throw_type_error: JSValue,
    pub(crate) array_proto_values: JSValue,

    /// the eval() function
    pub(crate) eval_func: JSValue,

    /// 传统的全局对象（类似ES3的全局环境），存储普通的全局变量（如var声明的变量）
    /// 默认WRITABLE，权限更宽松
    global_obj: Option<Object>,
    /// let/const或特殊标记(DEFINE_GLOBAL_LEX_VAR)定义的变量
    /// 强调CONFIGURABLE和约束写权限, 禁止复杂属性行为（如代理式操作）
    global_var_obj: Option<Object>,

    /// Random number generator state
    pub(crate) random_state: u64,

    /// Run-preempt fuel counter: decremented at safepoints/backedges while
    /// executing bytecode; when it reaches 0 the preempt handler is consulted.
    /// 0 while preemption is disabled.
    pub(crate) preempt_counter: Cell<u32>,

    /// List of loaded modules
    pub(crate) loaded_modules: Vec<ModuleDef>,

    pub(crate) allow_eval: bool,

    /// pending one-shot micro-tasks (always complete)
    pub(crate) oneshot_jobs: VecDeque<OneshotJob>,
    /// pending polling micro-tasks (may return `Again`)
    pub(crate) polling_jobs: VecDeque<PollingJob>,

    /// user defined tick handlers
    pub(crate) tick_handlers: Vec<fn(&mut ScopedContext) -> bool>,

    /// Advisory earliest re-poll time set by a polling job via
    /// [`ScopedContext::set_poll_hint`] (e.g. a timer's next deadline);
    /// taken by each `tick()` round and reported to the driver so a `Parked`
    /// round can suspend until the deadline instead of hot-spinning.
    pub(crate) poll_hint: Cell<Option<std::time::Instant>>,

    /// The top-level GC scope for this context.
    /// Its stack_id identifies which scope stack this context uses.
    /// Dropped in ContextImpl::drop before releasing the scope stack.
    pub(crate) gc_top_scope: Option<gc_lite::GcScope<'static>>,

    /// Per-realm interned symbols ([`ScopedContext::realm_symbol`]):
    /// description -> symbol JSValue. Traced; identity is scoped to this
    /// realm, matching ECMA "per-realm well-known symbol" semantics
    /// (e.g. %Intl%.[[FallbackSymbol]]).
    pub(crate) realm_symbols: Vec<(String, JSValue)>,
}

impl GcTrace for ContextImpl {
    fn trace(&self, gcx: &mut GcTraceCtx) {
        self.class_slots.iter().for_each(|x| {
            if let Some(o) = x.proto.as_ref() {
                o.trace(gcx);
            }
            if let Some(o) = x.ctor.as_ref() {
                o.trace(gcx);
            }
        });
        self.error_protos.iter().for_each(|x| x.trace(gcx));

        if let Some(x) = self.array_shape.as_ref() {
            x.trace(gcx)
        }
        self.func_shapes.iter().flatten().for_each(|x| x.trace(gcx));
        if let Some(x) = self.iterator_proto {
            x.trace(gcx)
        }
        if let Some(x) = self.async_iterator_proto {
            x.trace(gcx)
        }
        self.array_proto_values.trace(gcx);

        self.throw_type_error.trace(gcx);
        self.eval_func.trace(gcx);
        self.loaded_modules.iter().for_each(|x| x.trace(gcx));

        if let Some(o) = self.global_obj.as_ref() {
            o.trace(gcx)
        };
        if let Some(o) = self.global_var_obj.as_ref() {
            o.trace(gcx)
        };

        self.polling_jobs.iter().for_each(|x| x.trace(gcx));
        self.oneshot_jobs.iter().for_each(|x| x.trace(gcx));

        self.realm_symbols.iter().for_each(|(_, v)| v.trace(gcx));
    }
}

impl Drop for ContextImpl {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        unsafe {
            let r = GcRef::<ContextImpl>::from_ref_unchecked(self);
            log::trace!("[ContextImpl::drop] {:?}", r.node_info());
        }

        // Drop the top-level scope first (pops it from the scope stack),
        // then release the scope stack.
        // All child scopes should have been destroyed by RAII (GcScope lives
        // on the stack, shorter than ContextImpl which lives in the GC heap).
        if let Some(scope) = self.gc_top_scope.take() {
            let stack_id = scope.stack_id();
            drop(scope);
            self.rt_mut().gc_heap_mut().release_scope_stack(stack_id);
        }

        self.finalize();
    }
}

impl ContextImpl {
    fn new(rt: &mut RuntimeImpl) -> Result<Self, i32> {
        let class_proto = {
            let n = rt.class_count();
            let mut lst = Vec::<ProtoCtorPair>::with_capacity(n);
            lst.extend(std::iter::repeat_n(ProtoCtorPair::default(), n));
            lst
        };

        let c = Self {
            rt: (&*rt).into(),

            array_shape: None,
            func_shapes: std::array::from_fn(|_| None),

            class_slots: class_proto,
            error_protos: [const { JSValue::UNDEFINED }; STD_ERROR_COUNT],

            iterator_proto: None,
            async_iterator_proto: None,
            array_proto_values: JSValue::UNDEFINED,
            throw_type_error: JSValue::UNDEFINED,
            eval_func: JSValue::UNDEFINED,

            global_obj: None,
            global_var_obj: None,

            random_state: 0,
            preempt_counter: Cell::new(0),
            loaded_modules: Vec::new(),

            allow_eval: true,

            polling_jobs: VecDeque::new(),
            oneshot_jobs: VecDeque::new(),
            tick_handlers: Vec::new(),
            poll_hint: Cell::new(None),

            realm_symbols: Vec::new(),

            gc_top_scope: None,
        };

        Ok(c)
    }

    #[inline(always)]
    pub fn id(&self) -> usize {
        self as *const Self as usize
    }

    /// Get the scope stack ID for this context.
    #[inline(always)]
    pub fn scope_stack_id(&self) -> GcScopeStackId {
        self.gc_top_scope
            .as_ref()
            .expect("top_level_scope must be set")
            .stack_id()
    }

    /// Set class prototype with GC write barrier.
    /// `ContextImpl` is a GC node, and `proto` is a GC reference (Object).
    /// Without the barrier, if `self` is BLACK and `proto` is WHITE,
    /// the proto could be prematurely collected.
    ///
    /// STW GC re-traces the context root every minor, so this barrier is
    /// redundant today (measured: only ~44 calls per process, all during
    /// setup). Kept as the defence the day an incremental/concurrent major
    /// appears — do not remove without re-running that decision.
    pub(crate) fn set_class_proto(&mut self, class_id: ClassID, proto: Object) {
        let self_node = self.gc_head_ptr();
        self.bind_node(self_node, proto.gc_node_ptr());
        self.class_slots[class_id as usize].proto = Some(proto);
    }

    /// Check if the current execution is using the arena-based stackless
    /// interpreter (trampoline/execute_with_arena) or the legacy StackFrame
    /// path (execute_with_realm_scope).
    ///
    /// When `active_trampoline_frame` is non-null, we are in the trampoline.
    /// Otherwise the legacy path is active (or no execution at all).
    #[inline(always)]
    pub fn is_arena_mode(&self) -> bool {
        !self.rt.active_frame_index.is_null()
    }

    /// get runtime ptr
    #[inline(always)]
    pub(crate) const fn rt_ptr(&self) -> RuntimePtr {
        self.rt
    }

    /// get runtime ref
    #[inline(always)]
    pub fn rt(&self) -> &RuntimeImpl {
        &self.rt
    }

    #[inline(always)]
    #[deprecated(note = "An alias of ::rt()")]
    pub fn rt_ref(&self) -> &RuntimeImpl {
        &self.rt
    }

    /// get runtime mut
    #[inline(always)]
    pub fn rt_mut(&mut self) -> &mut RuntimeImpl {
        &mut self.rt
    }

    #[inline(always)]
    pub fn gc_heap(&self) -> &GcHeap {
        self.rt.gc_heap()
    }

    #[inline(always)]
    pub fn gc_heap_mut(&mut self) -> &mut GcHeap {
        self.rt.gc_heap_mut()
    }

    /// Write barrier for one GC edge: `owner` now references `child`.
    ///
    /// The single entry point for write barriers. Values that reference no GC
    /// node are a no-op, so callers can pass JS values unconditionally. Use
    /// [`bind_node`](Self::bind_node) / [`bind_node_value`](Self::bind_node_value)
    /// when the owner is already a node pointer.
    #[inline]
    pub fn bind_value(&self, owner: JSValue, child: JSValue) {
        let Some(owner) = owner.as_gc_node() else {
            return;
        };
        self.bind_node_value(owner, child);
    }

    /// Node form of [`bind_value`](Self::bind_value): record `owner` → `child`.
    #[inline]
    pub(crate) fn bind_node(&self, owner: NonNull<GcHead>, child: NonNull<GcHead>) {
        let mut rt = self.rt;
        rt.bind_node(owner, child);
    }

    /// Node-owner form for the common "owner is already a node, child is a
    /// value" case. Crate-internal; hosts pass both as `JSValue` through
    /// [`bind_value`](Self::bind_value).
    #[inline]
    pub(crate) fn bind_node_value(&self, owner: NonNull<GcHead>, child: JSValue) {
        let Some(child) = child.as_gc_node() else {
            return;
        };
        self.bind_node(owner, child);
    }

    /// Mark `owner` dirty for minor GC (generational remembered-set re-scan,
    /// not tri-color marking) when its traced reachability changes without a
    /// specific child edge to report via [`bind_value`](Self::bind_value).
    /// No-op when `owner` is not a GC node.
    #[cfg(feature = "gc_generations")]
    #[inline]
    pub fn gc_set_minor_dirty_value(&self, owner: JSValue) {
        let Some(owner) = owner.as_gc_node() else {
            return;
        };
        self.gc_set_minor_dirty_node(owner);
    }

    /// Node form of [`gc_set_minor_dirty_value`](Self::gc_set_minor_dirty_value).
    #[cfg(feature = "gc_generations")]
    #[inline(always)]
    pub(crate) fn gc_set_minor_dirty_node(&self, owner: NonNull<GcHead>) {
        let mut rt = self.rt;
        rt.gc_set_minor_dirty_node(owner);
    }

    /// get global object
    #[inline(always)]
    pub const fn global_obj(&self) -> Object {
        #[cfg(debug_assertions)]
        {
            self.global_obj.unwrap()
        }
        #[cfg(not(debug_assertions))]
        unsafe {
            self.global_obj.unwrap_unchecked()
        }
    }

    /// get global var object
    #[inline(always)]
    pub const fn global_var_obj(&self) -> Object {
        #[cfg(debug_assertions)]
        {
            self.global_var_obj.unwrap()
        }
        #[cfg(not(debug_assertions))]
        unsafe {
            self.global_var_obj.unwrap_unchecked()
        }
    }

    pub fn class_proto(&self, class_id: ClassID) -> Option<Object> {
        self.class_slots
            .get(class_id as usize)
            .and_then(|x| x.proto)
    }

    pub fn class_constructor(&self, class_id: ClassID) -> Option<Object> {
        self.class_slots.get(class_id as usize).and_then(|x| x.ctor)
    }

    #[cfg(feature = "builtin_regexp")]
    #[inline]
    pub fn regexp_ctor(&self) -> Object {
        debug_assert!(self.class_slots.len() > crate::JS_CLASS_REGEXP as usize);
        self.class_constructor(crate::JS_CLASS_REGEXP).unwrap()
    }

    #[inline]
    pub(crate) fn promise_ctor(&self) -> Object {
        debug_assert!(self.class_slots.len() > JS_CLASS_PROMISE as usize);
        self.class_constructor(JS_CLASS_PROMISE).unwrap()
    }

    /// initialize random state
    pub(crate) fn init_random_seed(&mut self) {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;

        // seed must not be zero.
        self.random_state = if seed != 0 { seed } else { 1 };
    }

    fn finalize(&mut self) {
        self.polling_jobs.clear();
        self.oneshot_jobs.clear();

        // free loaded modules
        js_free_modules(self, JSFreeModuleEnum::JS_FREE_MODULE_ALL);
        #[cfg(debug_assertions)]
        debug_assert!(self.loaded_modules.is_empty());

        self.class_slots.clear();

        self.error_protos = [const { JSValue::UNDEFINED }; STD_ERROR_COUNT];
        self.array_proto_values = JSValue::UNDEFINED;
        self.throw_type_error = JSValue::UNDEFINED;
        self.eval_func = JSValue::UNDEFINED;

        self.array_shape.take();
        self.func_shapes.iter_mut().for_each(|s| {
            s.take();
        });
        self.iterator_proto.take();
        self.async_iterator_proto.take();
        self.global_obj.take();
        self.global_var_obj.take();
    }
}

impl<'c> ScopedContext<'c> {
    /// Standard ECMAScript context setup function.
    /// Can be passed to `RuntimeImpl::create_context`.
    pub const ECMA_CONTEXT_SETUP: fn(&mut ScopedContext) -> Result<(), i32> =
        |ctx: &mut ScopedContext| -> Result<(), i32> {
            // setup global namespace
            {
                let mut gobj = ctx.global_obj();

                // define name `globalThis` and `global`
                let val = JSValue::from(gobj);
                gobj.define_property_value(
                    ctx,
                    Atom::CONST_globalThis,
                    val,
                    JS_PROP_CONFIGURABLE | JS_PROP_WRITABLE,
                )?;
                gobj.define_property_value(
                    ctx,
                    Atom::CONST_global,
                    val,
                    JS_PROP_CONFIGURABLE | JS_PROP_WRITABLE,
                )?;

                // global funcs
                gobj.install_fields(ctx, js_global_props)?;

                // Reflect: lazy init
                #[cfg(feature = "builtin_reflect")]
                gobj.install_fields(ctx, crate::builtins::reflect::js_reflect_obj)?;

                // JSON: lazy init
                #[cfg(feature = "builtin_json")]
                gobj.install_fields(ctx, crate::builtins::json::js_json_obj)?;

                // Math: lazy init
                #[cfg(feature = "builtin_math")]
                {
                    ctx.init_random_seed();
                    gobj.install_fields(ctx, crate::builtins::math::js_math_obj)?;
                }

                // Atomics: lazy init
                #[cfg(feature = "builtin_atomic")]
                gobj.install_fields(ctx, crate::builtins::atomics::js_atomics_obj)?;
            }

            //
            // init intrinsic base classes
            //

            ctx.intrinsic_base_object(); // Object
            ctx.intrinsic_base_function(); // Function
            ctx.intrinsic_base_errors(); // Error
            ctx.intrinsic_base_array(); // Array
            ctx.intrinsic_base_number(); // Number
            ctx.intrinsic_base_boolean(); // Boolean
            ctx.intrinsic_base_string(); // String
            ctx.intrinsic_base_symbol(); // Symbol

            #[cfg(feature = "big_int")]
            ctx.intrinsic_base_bigint(); // BigInt

            ctx.intrinsic_eval(); // `eval()` function

            //
            // init using classes
            //
            let mut use_classes = vec![
                // generator
                JS_CLASS_GENERATOR,
                JS_CLASS_GENERATOR_FUNCTION,
                // async
                JS_CLASS_PROMISE,
                JS_CLASS_ASYNC_FUNCTION,
                JS_CLASS_ASYNC_GENERATOR, // indicates the object returned by calling an async function* function
                JS_CLASS_ASYNC_GENERATOR_FUNCTION, // indicates the async function* function itself
                JS_CLASS_ASYNC_FROM_SYNC_ITERATOR,
                JS_CLASS_ASYNC_ITERABLE_ITERATOR,
                // Iterator
                JS_CLASS_ITERATOR,
                JS_CLASS_ITERATOR_HELPER,
                JS_CLASS_ITERATOR_WRAP,
                JS_CLASS_ITERATOR_CONCAT,
                JS_CLASS_ITERATOR_ZIP,
                // array buffer & dataview
                JS_CLASS_ARRAY_BUFFER,
                JS_CLASS_SHARED_ARRAY_BUFFER,
                JS_CLASS_DATAVIEW,
            ];

            // BigInt
            #[cfg(feature = "big_int")]
            use_classes.push(crate::JS_CLASS_BIG_INT);

            // TypedArray
            use_classes.extend(JS_CLASS_UINT8C_ARRAY..=JS_CLASS_FLOAT64_ARRAY);

            // Proxy
            #[cfg(feature = "builtin_proxy")]
            use_classes.push(crate::JS_CLASS_PROXY);

            // RegExp
            #[cfg(feature = "builtin_regexp")]
            use_classes.extend_from_slice(&[
                crate::JS_CLASS_REGEXP,
                crate::JS_CLASS_REGEXP_STRING_ITERATOR,
            ]);

            // Map/Set
            #[cfg(feature = "builtin_mapset")]
            use_classes.extend_from_slice(&[
                crate::JS_CLASS_MAP,
                crate::JS_CLASS_SET,
                crate::JS_CLASS_WEAKMAP,
                crate::JS_CLASS_WEAKSET,
                crate::JS_CLASS_MAP_ITERATOR,
                crate::JS_CLASS_SET_ITERATOR,
            ]);

            // Date
            #[cfg(feature = "builtin_date")]
            use_classes.push(crate::JS_CLASS_DATE);

            // WeakRef & FinalizationRegistry
            #[cfg(feature = "builtin_weakref")]
            use_classes.extend_from_slice(&[
                crate::JS_CLASS_WEAKREF,
                crate::JS_CLASS_FINALIZATION_REGISTRY,
            ]);

            // Intl classes. Their class ids are statically determined (contiguous
            // range JS_CLASS_INTL_COLLATOR..=JS_CLASS_INTL_SEGMENTER), so they are
            // simply listed in `use_classes` like every other builtin class.
            #[cfg(feature = "intl402")]
            use_classes.extend_from_slice(&[
                crate::JS_CLASS_INTL_COLLATOR,
                crate::JS_CLASS_INTL_DATE_TIME_FORMAT,
                crate::JS_CLASS_INTL_DURATION_FORMAT,
                crate::JS_CLASS_INTL_DISPLAY_NAMES,
                crate::JS_CLASS_INTL_LIST_FORMAT,
                crate::JS_CLASS_INTL_LOCALE,
                crate::JS_CLASS_INTL_NUMBER_FORMAT,
                crate::JS_CLASS_INTL_PLURAL_RULES,
                crate::JS_CLASS_INTL_RELATIVE_TIME_FORMAT,
                crate::JS_CLASS_INTL_SEGMENTER,
            ]);

            ctx.use_classes(&use_classes)?;

            // Intl namespace object (after classes are registered & used).
            #[cfg(feature = "intl402")]
            {
                let intl_obj = crate::builtins::intl::js_intl_init(ctx)?;
                ctx.global_obj().define_property_value_str(
                    ctx,
                    "Intl",
                    intl_obj.into(),
                    JS_PROP_CONFIGURABLE | JS_PROP_WRITABLE,
                )?;
            }

            // Array.fromAsync (ES2024): defined in JS to reuse the VM's async
            // machinery. Strict mode so `A.length = k` throws on failure.
            ctx.with_new_scope(|cx| {
                cx.eval(
                    crate::builtins::array::FROM_ASYNC_JS.as_bytes(),
                    &crate::EvalName::Name("<Array.fromAsync>".into()),
                    crate::EvalType::Global,
                    crate::EvalFlags::STRICT,
                )
            })?;

            Ok(())
        };
}

/// A context that represents top-level GC scope.
///
/// Created by `RuntimeImpl::create_context`. Unlike `ScopedContext`, this type
/// is `Copy` and does **not** own a GC scope — the top-level scope is managed
/// by `RuntimeImpl`. Use `as_scoped()` or `with_new_scope()` to obtain a
/// `ScopedContext` for operations that require a scope.
///
/// `TopLevelContext` derefs to `ContextImpl`, so all context methods that
/// don't need a scope are available directly.
///
/// # Notice: Root Scope GC Lifetime
///
/// The top-level GC scope (depth = 1) lives for the **entire lifetime** of
/// the `Context`. Any GC node that ends up cached in this root scope — either
/// via [`Self::with_root_scope`] or via [`ScopeResult::promote`] from a child
/// scope — will be **permanently reachable** and therefore **never collected**
/// by the garbage collector until the `Context` itself is dropped.
///
/// In long-running scenarios, the user is responsible for ensuring that values
/// no longer needed are not retained in the root scope. Use
/// [`Self::with_new_scope`] to isolate temporary work into child scopes so that
/// intermediate values are released when the child scope exits, rather than
/// being promoted to the root scope.
#[derive(Clone, Copy)]
pub struct Context<'c> {
    pub(super) ctx_ptr: ContextPtr,
    pub(super) _marker: std::marker::PhantomData<&'c ()>,
}

impl<'c> std::ops::Deref for Context<'c> {
    type Target = ContextImpl;

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        self.ctx_ptr.deref()
    }
}

// SAFETY: ContextImpl is a LOCAL GC node (allocated via alloc_local).
// LOCAL nodes are reset to GRAY at the start of every GC cycle (mark_prepare),
// so they are never BLACK. Write barrier (bind/with_mut) is only needed when
// a BLACK master references a WHITE slave — since ContextImpl is never BLACK,
// it has no write barrier requirement. DerefMut is safe to use directly.
impl<'c> std::ops::DerefMut for Context<'c> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.ctx_ptr.gc_ref().as_ptr().as_ptr() }
    }
}

impl<'c> From<Context<'c>> for ContextPtr {
    #[inline(always)]
    fn from(value: Context<'c>) -> Self {
        value.ctx_ptr
    }
}

impl<'c> From<&Context<'c>> for ContextPtr {
    #[inline(always)]
    fn from(value: &Context<'c>) -> Self {
        value.ctx_ptr
    }
}

impl<'c> From<&mut Context<'c>> for ContextPtr {
    #[inline(always)]
    fn from(value: &mut Context<'c>) -> Self {
        value.ctx_ptr
    }
}

impl std::fmt::Debug for Context<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<Context {:p}>", self.id() as *const c_void)
    }
}

impl<'c> Context<'c> {
    /// Obtain `ScopedContext` representing the top-level GC scope.
    #[inline]
    pub fn root_scope(&self) -> ScopedContext<'c> {
        let stack_id = self.ctx_ptr.scope_stack_id();
        ScopedContext {
            ctx_ptr: self.ctx_ptr,
            gc_scope: GcScopeType::Ref { stack_id, index: 0 },
        }
    }

    /// Run closure in root scope.
    pub fn with_root_scope<R>(&mut self, f: impl FnOnce(ScopedContext<'_>) -> R) -> R {
        f(self.root_scope())
    }

    /// Call `f` synchronously inside `target`'s context.
    ///
    /// This is the one synchronous door between two runtimes. It is an
    /// associated function, not a method: the call runs entirely in `target`,
    /// so the calling context plays no part. `this` is `undefined`.
    ///
    /// Heap discipline — `f`, every argument **and the returned value** all
    /// belong to `target`'s heap. The caller must not keep the result past
    /// the target's lifetime; if the result has to outlive the call, dump it
    /// (see `JSValue::dump`) and restore it on the other side.
    ///
    /// The callee must return synchronously (a returned promise is just a
    /// value to the caller) and must not create or close runtimes — re-entering
    /// the runtime tree from inside a tree tick is a re-entrancy hazard.
    ///
    /// A thrown exception fails the call with `Err`; the exception stays
    /// pending in `target`'s runtime, where
    /// [`Context::take_exception_as_text`] picks it up. Nothing is swallowed.
    pub fn call_in_ctx(target: &Context<'c>, f: JSValue, args: &[JSValue]) -> Result<JSValue, i32> {
        let mut cx = target.root_scope();
        f.call(&mut cx, JSValue::UNDEFINED, args)
    }

    /// Create a child scope, run closure in it.
    pub(crate) fn with_new_scope<R: ScopeResult>(
        &mut self,
        f: impl FnOnce(&mut ScopedContext<'_>) -> R,
    ) -> R {
        self.root_scope().with_new_scope(f)
    }
}

/// A light-weight context raw pointer, efficent to copy, like a raw pointer.
/// It can be dereferenced to ref or mut ref automatically.
/// Safety: you are responsible to take more care to use it safe, keep in mind pointer could be dangling.
///
/// This is suggested to use internally only,
/// for public api, use `Context` instead, which is same but has lifetime restriction.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub(crate) struct ContextPtr(GcRef<ContextImpl>);

gcref_wrapper!(ContextPtr, ContextImpl);

impl PartialEq for ContextPtr {
    #[inline(always)]
    fn eq(&self, other: &Self) -> bool {
        self.id() == other.id()
    }
}

impl std::fmt::Debug for ContextPtr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<ContextPtr {:p}>", self.id() as *const c_void)
    }
}

impl RuntimeImpl {
    /// Create a context with a top-level GC scope.
    ///
    /// # Safety
    ///
    /// The returned `TopLevelContext` references a GC scope stored in
    /// `RuntimeImpl`. The caller must ensure the `RuntimeImpl` outlives the
    /// `TopLevelContext`.
    pub fn create_context<'a>(
        &mut self,
        setup: impl FnOnce(&mut ScopedContext) -> Result<(), i32>,
    ) -> Result<Context<'a>, i32> {
        let inner = ContextImpl::new(self)?;

        let ctx_ptr = {
            let par = self.gc_part_id();
            let heap = self.gc_heap_mut();

            let stack_id = heap.acquire_scope_stack(par);
            let gc_top_scope = heap.new_scope(stack_id);

            let mut ctx =
                ContextPtr::from(gc_top_scope.alloc_local(inner).map_err(|_| -1)?.into_raw());

            ctx.gc_top_scope = Some(unsafe {
                // Store the top-level scope in ContextImpl so it lives as long
                // as the context. It will be dropped in ContextImpl::drop.
                // SAFETY: GcScope lives in ContextImpl which is a GC node on the
                // heap, while GcScope borrows GcHeap which outlives all GC nodes.
                // The lifetime transmute is safe because GcScope only uses the
                // lifetime for borrow checking; internally it uses NonNull.
                std::mem::transmute::<GcScope<'_>, GcScope<'static>>(gc_top_scope)
            });

            ctx
        };

        // Register to context list.
        self.context_list.push(ctx_ptr);

        let mut ctx = Context {
            ctx_ptr,
            _marker: std::marker::PhantomData,
        };

        // Initialize in a sub-scope. Allocations are protected by LOCAL in the
        // sub-scope during setup. When the sub-scope drops, LOCAL is removed,
        // but the objects remain reachable through ContextImpl fields
        // (global_obj, global_var_obj, etc.) which are roots via context_list.
        ctx.with_new_scope(|cx| {
            // DON'T CHANGE FOLLOWING ORDER

            // base object must be initialized before creating global
            cx.init_core_objects()?;
            // make global namespace
            cx.global_obj = Some(cx.create_base_object()?);
            // make global var object
            cx.global_var_obj = Some(cx.create_base_object_with_proto(None)?);

            // user initialization
            setup(cx)
        })?;

        Ok(ctx)
    }
}
