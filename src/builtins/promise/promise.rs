// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

use std::{
    cell::{Cell, RefCell},
    ptr::NonNull,
    sync::{Arc, Mutex, Weak},
};

use gc_lite::{GcHead, GcRef, GcTrace};

use crate::{
    JS_CLASS_PROMISE, JobGcTrace2, JobState, WriteBarrier, WriteBarrierVec,
    atom::Atom,
    builtins::error::js_aggregate_error_constructor,
    context::{ContextImpl, ScopedContext},
    error::JSResult,
    function::{CallContext, Callback, FunctionKind, NativeFunction, js_function_name_value},
    object::{JS_PROP_C_W_E, JSProperty, Object, ObjectImpl, PayloadPtr, Promise},
    runtime::ParkState,
    value::JSValue,
};
#[cfg(feature = "crossbeam_channel")]
use crate::{TryRecvError, WakeReceiver};

use super::{PromiseReaction, PromiseResolvePayload};

pub type JSHostPromiseRejectionTracker = fn(
    ctx: &mut ContextImpl,
    promise: Promise,
    reason: JSValue,
    is_handled: ::core::ffi::c_int,
    opaque: *mut ::core::ffi::c_void,
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PromiseState {
    Pending,
    Fulfilled,
    Rejected,
}

/// Controls whether a waiting Promise keeps the event loop alive when it is not
/// observed (`await` / `.then()`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromiseKeepAlive {
    /// Keep the event loop alive while waiting, even when not observed.
    Always,
    /// Keep the event loop alive only while observed; allow idle exit when unobserved.
    WhileObserved,
}

/// One poll's outcome for a job-driven Promise.
///
/// Unlike `Result<Option<JSValue>, i32>`, the reject value travels as a value
/// rather than as a thrown exception, so it survives being produced on one tick
/// and delivered on the next.
pub enum PromisePoll {
    /// Fulfil the Promise.
    Fulfil(JSValue),
    /// Nothing yet; poll again.
    Pending,
    /// Reject the Promise with this value.
    Reject(JSValue),
}

#[derive(Debug, GcTrace)]
pub struct PromisePayload {
    #[gc(skip)]
    state: PromiseState,
    /// list of pending reactions: #0 for fulfills, #1 for rejects.
    reactions: [WriteBarrierVec<PromiseReaction>; 2],
    /// promise result — written at settlement, when the promise may already be
    /// old, so the store and the barrier live in one `set` call.
    result: WriteBarrier<JSValue>,

    /// Note: only useful to debug
    #[deprecated]
    is_handled: bool,

    /// Generation of the last resolving-functions pair that attempted to
    /// resolve this promise (its `[[AlreadyResolved]]` mark).
    ///
    /// A resolving pair carries a strictly increasing generation. The first
    /// call of a pair records its generation here; any call from that pair — or
    /// from an older, already-used pair — is then a no-op. This reproduces the
    /// spec's per-pair `promiseOrEmpty` record (CreateResolvingFunctions) with
    /// no shared heap allocation: the resolve-thenable job makes a fresh pair
    /// with a larger generation, so older pairs stay locked out while the new
    /// one may still settle the promise.
    #[gc(skip)]
    resolved_gen: Cell<u32>,

    /// Next generation to hand out to a resolving-functions pair.
    #[gc(skip)]
    next_resolve_gen: Cell<u32>,

    /// Index of this promise in `RuntimeImpl::gc_pending_promises`, or
    /// `usize::MAX` when it is not root-pending. Maintained by
    /// [`Promise::root_pending`] / [`Promise::unroot_pending`] so settling is
    /// O(1) instead of a linear scan (n concurrent pending promises would
    /// otherwise settle in O(n²)).
    #[gc(skip)]
    pending_idx: Cell<usize>,
}

impl Default for PromisePayload {
    fn default() -> Self {
        Self {
            state: PromiseState::Pending,
            reactions: [WriteBarrierVec::new(), WriteBarrierVec::new()],
            result: WriteBarrier::new(JSValue::UNDEFINED),
            is_handled: false,
            resolved_gen: Cell::new(0),
            next_resolve_gen: Cell::new(0),
            pending_idx: Cell::new(usize::MAX),
        }
    }
}

impl PromisePayload {
    #[inline(always)]
    pub const fn state(&self) -> PromiseState {
        self.state
    }

    #[inline(always)]
    pub(crate) const fn set_state(&mut self, s: PromiseState) {
        self.state = s
    }

    #[inline(always)]
    pub const fn result(&self) -> JSValue {
        self.result.get()
    }

    /// Settlement write: store + barrier in one step, so a promise promoted to
    /// old before it settles records the result edge. `owner` is the promise
    /// node itself — pass `self.gc_head_ptr()` from the `Promise` wrapper.
    #[inline]
    pub(super) fn set_result(&mut self, ctx: &ScopedContext, owner: NonNull<GcHead>, val: JSValue) {
        self.result.set_node(ctx, owner, val);
    }

    /// add pending reaction callback functions — store + barrier in one step
    /// (the promise may already be old while the handlers are young).
    #[inline]
    pub(super) fn add_reaction(
        &mut self,
        ctx: &ScopedContext,
        owner: NonNull<GcHead>,
        success: PromiseReaction,
        fail: PromiseReaction,
    ) {
        self.reactions[0].push_node(ctx, owner, success);
        self.reactions[1].push_node(ctx, owner, fail);
    }

    /// take pending reactions out, reset reactions list to empty.
    #[inline(always)]
    pub(super) fn take_reactions(&mut self) -> [Vec<PromiseReaction>; 2] {
        std::mem::take(&mut self.reactions).map(WriteBarrierVec::into_vec)
    }

    /// Whether any reaction (then/catch/await) is attached. A promise with no
    /// reactions is observed by nobody; the `*_while_observed` constructors use
    /// this to decide whether to keep the event loop alive.
    #[inline(always)]
    pub(crate) const fn has_reactions(&self) -> bool {
        !self.reactions[0].is_empty() || !self.reactions[1].is_empty()
    }

    #[deprecated]
    pub(super) const fn is_handled(&self) -> bool {
        self.is_handled
    }

    #[deprecated]
    pub(super) const fn set_handled(&mut self, v: bool) {
        self.is_handled = v;
    }

    /// Hand out a fresh resolving-pair generation. Strictly increasing per
    /// promise, so a pair made later always outranks one made earlier.
    #[inline]
    pub(crate) fn bump_resolve_gen(&self) -> u32 {
        let g = self.next_resolve_gen.get().wrapping_add(1);
        self.next_resolve_gen.set(g);
        g
    }

    /// Mark resolving pair `pair_gen` as the one that has started resolving.
    /// Returns `false` when a pair of that generation, or a newer one, already
    /// did — the `[[AlreadyResolved]]` no-op case.
    #[inline]
    pub(crate) fn begin_resolve(&self, pair_gen: u32) -> bool {
        if self.resolved_gen.get() >= pair_gen {
            false
        } else {
            self.resolved_gen.set(pair_gen);
            true
        }
    }
}

/// Shared backing storage of a [`PromiseResultSlot`]. The wake hook lives
/// here (not on the slot handle) so every clone of the slot — including the
/// ones held by producer threads/tasks — wakes the parked event loop on
/// `commit`.
pub(crate) struct SlotInner<D: Send> {
    pub(crate) value: Mutex<Option<D>>,
    /// Park state of the runtime that bound this slot to a polling job; set
    /// by `attach_wake` when the job is created. `Weak` so a slot outliving
    /// its runtime doesn't keep the parker thread alive.
    wake: Mutex<Option<Weak<ParkState>>>,
}

pub struct PromiseResultSlot<D: Send> {
    pub(crate) data: Arc<SlotInner<D>>,
}

impl<D: Send> Clone for PromiseResultSlot<D> {
    fn clone(&self) -> Self {
        Self {
            data: self.data.clone(),
        }
    }
}

impl<D: Send> Drop for PromiseResultSlot<D> {
    fn drop(&mut self) {
        // A committer disappeared. If it never committed, the polling job can
        // only discover `strong_count == 1` on its *next* poll — wake the
        // parked loop so that poll happens now instead of the promise (and
        // the event loop) hanging. Already-committed drops are skipped:
        // commit() woke the loop. Infrastructure-level guarantee: producers
        // cannot forget to wake, the slot does it for them.
        let committed = self.data.value.lock().unwrap().is_some();
        if !committed
            && let Some(park) = self
                .data
                .wake
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|w| w.upgrade())
        {
            park.wake();
        }
    }
}

impl<D: Send + 'static> PromiseResultSlot<D> {
    /// Create a slot bound to `ctx`'s runtime park state.
    ///
    /// Binding is mandatory so a `commit()`/drop from any clone (typically an
    /// IO thread) always wakes the parked event loop, with no extra attach step
    /// to forget.
    pub(crate) fn new(ctx: &ScopedContext) -> Self {
        let slot = Self {
            data: Arc::new(SlotInner {
                value: Mutex::new(None),
                wake: Mutex::new(None),
            }),
        };
        slot.attach_wake(&ctx.rt().park);
        slot
    }

    pub fn is_empty(&self) -> bool {
        self.data.value.lock().unwrap().is_none()
    }

    /// Whether every committer is gone, so no value can ever be committed.
    ///
    /// A consumer that drives the slot itself (rather than through a polling
    /// job) uses this to stop instead of waiting forever. Holds while the lock
    /// is taken so a concurrent `commit` is never mistaken for abandonment.
    pub fn committers_gone(&self) -> bool {
        let guard = self.data.value.lock().unwrap();
        if guard.is_some() {
            return false;
        }
        Arc::strong_count(&self.data) == 1
    }

    /// Submit a value into the slot.
    pub fn commit(&self, data: D) -> Result<(), D> {
        {
            let mut guard = self.data.value.lock().unwrap();
            if guard.is_some() {
                return Err(data);
            }
            guard.replace(data);
        }
        // Wake the parked event loop (if bound) so the polling job observes
        // the value promptly instead of waiting out the park quantum.
        if let Some(park) = self
            .data
            .wake
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|w| w.upgrade())
        {
            park.wake();
        }
        Ok(())
    }

    /// Take the committed value, if any. Lets a caller that drives the slot
    /// itself (rather than through `create_with_result_slot`) observe the
    /// result.
    pub fn try_take(&self) -> Option<D> {
        self.data.value.lock().unwrap().take()
    }

    /// Bind this slot to the runtime's park state. Internal: `new(ctx)` does this.
    fn attach_wake(&self, park: &Arc<crate::runtime::ParkState>) {
        *self.data.wake.lock().unwrap() = Some(Arc::downgrade(park));
    }
}

#[cfg(feature = "async_support")]
mod async_slot {
    use super::*;

    pub struct PromiseSlotCommitFut<D: Send + Unpin + 'static> {
        slot: PromiseResultSlot<D>,
        data: Option<D>,
    }

    impl<D: Send + Unpin + 'static> Future for PromiseSlotCommitFut<D> {
        type Output = ();

        fn poll(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Self::Output> {
            let this = self.get_mut();
            let data = this.data.take().unwrap();

            match this.slot.commit(data) {
                Ok(()) => std::task::Poll::Ready(()),
                Err(d) => {
                    this.data.replace(d);
                    // Re-schedule for re-polling on the next executor tick.
                    cx.waker().wake_by_ref();
                    std::task::Poll::Pending
                }
            }
        }
    }

    impl<D: Send + Unpin + 'static> PromiseResultSlot<D> {
        pub fn commit_async(&self, data: D) -> PromiseSlotCommitFut<D> {
            PromiseSlotCommitFut {
                slot: self.clone(),
                data: Some(data),
            }
        }
    }
}

#[cfg(feature = "async_support")]
pub use async_slot::PromiseSlotCommitFut;

impl Promise {
    /// create Promise object with given executor function.
    /// `new_target` - the 'new' operator target.
    /// `executor` must be a callable object.
    fn create_with_executor(
        ctx: &mut ScopedContext,
        executor: Object,
        ctor: JSValue,
    ) -> Result<Self, i32> {
        executor.ensure_callable(ctx)?;

        // create Promise instance
        let isa = PromisePayload::default();
        let promise = Self(
            ctx.ordinary_create_from_constructor_payload(
                ctor,
                PayloadPtr::new(JS_CLASS_PROMISE, isa),
            )?
            .0,
        );

        // call executor function with (resolve, reject) arguments
        let rr = promise.make_resolving_functions(ctx)?;
        if executor.call(ctx, JSValue::UNDEFINED, &rr).is_err() {
            let err_val = ctx.take_exception().to_value(ctx);
            rr[1].call(ctx, JSValue::UNDEFINED, std::slice::from_ref(&err_val))?;
        }

        // Register in pending_promises so GC never collects a Pending Promise
        // and loses its reactions/settle callbacks.
        if promise.payload().state() == PromiseState::Pending {
            promise.root_pending(ctx);
        }

        Ok(promise)
    }

    /// Create Promise (with constructor) and associated \[resolve, reject\] resolving functions pair.
    ///
    /// returns Object (could be Promise or derived class instance) and \[resolve, reject\] functions.
    /// `ctor` is the constructor function value to instantiate Promise object:
    ///  - when provided, will call this function to create customized Promise object,
    ///  - when it is `undefined`, creates default Promise object.
    ///
    /// Resolving functions hold reference to Promise.
    pub(super) fn create_with_ctor(
        ctx: &mut ScopedContext,
        ctor: JSValue,
    ) -> Result<(Object, [JSValue; 2]), i32> {
        let executor = NativeFunction::create(
            ctx,
            Callback::Func(Promise::executor_handler),
            Atom::CONST_empty_string,
            2,
            0,
            ctx.function_proto(),
            // resolving functions, initially undefined.
            // these two fields will be replace by real Function object
            // in callback handler, which takes two arguments: resolve, reject.
            Some([JSValue::UNDEFINED, JSValue::UNDEFINED].into()),
        )?;

        let promise: Object = if ctor.is_undefined() {
            Self::create_with_executor(ctx, executor.into(), JSValue::UNDEFINED)?.into()
        } else {
            ctor.call_ctor(ctx, std::slice::from_ref(&executor.into()))
                .and_then(Object::try_from)?
        };

        // collect resolving functions
        let mut resolving_funcs = [JSValue::UNDEFINED, JSValue::UNDEFINED];
        let exec_payload = executor.payload();

        for (i, f) in resolving_funcs.iter_mut().enumerate() {
            let v = exec_payload.data(i).unwrap();
            v.ensure_callable(ctx)?; // guard resolving function
            *f = v;
        }

        Ok((promise, resolving_funcs))
    }

    /// Create default Promise and its associated \[resolve, reject\] resolving functions pair.
    ///
    /// Resolving functions hold reference to Promise.
    pub fn create(ctx: &mut ScopedContext) -> Result<(Self, [JSValue; 2]), i32> {
        Self::create_with_ctor(ctx, JSValue::UNDEFINED).map(|(p, rr)| {
            debug_assert_eq!(p.class_id(), JS_CLASS_PROMISE);
            (Self(p.0), rr)
        })
    }

    /// Create Promise with background polling job.
    ///
    /// The `job` function could return:
    ///  - Some(value) - resolve promise with value.
    ///  - None - job need to be run again.
    ///  - Err(err) - reject promise with err.
    ///
    /// `keep_alive` controls whether a waiting (not-yet-settled) Promise keeps
    /// the event loop alive when it is not observed (`await` / `.then()`).
    pub fn create_with_job(
        ctx: &mut ScopedContext,
        keep_alive: PromiseKeepAlive,
        job: impl Fn(&mut ScopedContext) -> Result<Option<JSValue>, i32> + 'static,
    ) -> Result<Self, i32> {
        Self::create_with_job_roots(ctx, keep_alive, Vec::new(), job)
    }

    /// [`create_with_job`](Self::create_with_job) with extra GC roots.
    ///
    /// `roots` are JS values the `job` closure captured as raw handles (a
    /// callback it will call, say). Nothing else references them once the
    /// creating call returns, so the engine marks them on every collection for
    /// as long as the job lives.
    pub fn create_with_job_roots(
        ctx: &mut ScopedContext,
        keep_alive: PromiseKeepAlive,
        roots: Vec<JSValue>,
        job: impl Fn(&mut ScopedContext) -> Result<Option<JSValue>, i32> + 'static,
    ) -> Result<Self, i32> {
        Self::create_with_job_poll(ctx, roots, keep_alive, move |cx| match job(cx) {
            Ok(Some(v)) => Ok(PromisePoll::Fulfil(v)),
            Ok(None) => Ok(PromisePoll::Pending),
            // A `?`-style failure keeps its old meaning: the pending exception
            // becomes the rejection reason.
            Err(code) => Err(code),
        })
    }

    /// Poll-driven constructor whose job reports all three outcomes directly:
    /// a value to fulfil, "nothing yet", or a value to **reject** with.
    ///
    /// The reject value travels as a value rather than as a thrown exception,
    /// so a poll that produced it on an earlier tick cannot lose it to a
    /// collection between the two steps.
    pub(crate) fn create_with_job_poll<J>(
        ctx: &mut ScopedContext,
        roots: Vec<JSValue>,
        keep_alive: PromiseKeepAlive,
        job: J,
    ) -> Result<Self, i32>
    where
        J: Fn(&mut ScopedContext) -> Result<PromisePoll, i32> + 'static,
    {
        Self::create_with_job_inner(ctx, roots, move |cx, promise, rr| match job(cx) {
            Ok(PromisePoll::Fulfil(v)) => {
                rr[0].call(cx, JSValue::UNDEFINED, std::slice::from_ref(&v))?;
                Ok(JobState::Done)
            }
            Ok(PromisePoll::Pending) => {
                let wait = match keep_alive {
                    PromiseKeepAlive::Always => JobState::Block,
                    PromiseKeepAlive::WhileObserved => {
                        if promise.payload().has_reactions() {
                            JobState::Block
                        } else {
                            JobState::Continue
                        }
                    }
                };
                Ok(wait)
            }
            Ok(PromisePoll::Reject(v)) => {
                rr[1].call(cx, JSValue::UNDEFINED, std::slice::from_ref(&v))?;
                Ok(JobState::Done)
            }
            Err(code) => {
                // Settlement still happens in `create_with_job_inner`.
                Err(code)
            }
        })
    }

    /// Shared plumbing for `create_with_job` and the hold-when-awaited channel
    /// constructors: create the pending Promise, its \[resolve, reject\]
    /// functions, and queue `job` (which receives the promise and the resolving
    /// functions, and returns the `JobState` directly).
    ///
    /// An `Err` from `job` rejects the Promise with the pending exception. The
    /// event loop drops a job that returned an error without re-queueing it, so
    /// without this a constructor that used `?` on a failure path would leave
    /// its Promise pending forever. Settling here makes "return `Err` after
    /// throwing" mean "reject", which is what every caller already assumes.
    fn create_with_job_inner(
        ctx: &mut ScopedContext,
        roots: Vec<JSValue>,
        job: impl Fn(&mut ScopedContext, Promise, &[JSValue; 2]) -> Result<JobState, i32> + 'static,
    ) -> Result<Self, i32> {
        let promise = Self(
            ctx.ordinary_create_from_constructor_payload(
                JSValue::UNDEFINED,
                PayloadPtr::new(JS_CLASS_PROMISE, PromisePayload::default()),
            )?
            .0,
        );

        let rr = promise.make_resolving_functions(ctx)?;
        ctx.queue_job(
            move |cx| match job(cx, promise, &rr) {
                Ok(state) => Ok(state),
                Err(_) => {
                    // The job failed. Reject a still-pending Promise with the
                    // pending exception, then report a normal completion: the
                    // Promise that owned this job is settled, and a job that
                    // returns `Err` is dropped by the loop without settling
                    // anything (see promise.md §3.1).
                    if promise.state() == PromiseState::Pending {
                        let reason = cx.take_exception().to_value(cx);
                        let _ = rr[1].call(cx, JSValue::UNDEFINED, std::slice::from_ref(&reason));
                    }
                    Ok(JobState::Done)
                }
            },
            JobGcTrace2 { a: rr, b: roots },
        );

        promise.root_pending(ctx);

        Ok(promise)
    }

    /// Create Promise driven by a [`PromiseResultSlot`].
    ///
    /// The slot is created here (bound to `ctx`'s runtime park state) and
    /// returned to the caller, so it can be used, typically from another
    /// thread, to submit a single value of type `D` via
    /// [`PromiseResultSlot::commit`]. When the value is taken,
    /// `convert` is called inside a JS context to turn it into a
    /// `JSValue` and resolve the Promise.
    ///
    /// `keep_alive` controls whether a waiting (not-yet-settled) Promise keeps
    /// the event loop alive when it is not observed (`await` / `.then()`).
    pub fn create_with_result_slot<D: Send + 'static>(
        ctx: &mut ScopedContext,
        keep_alive: PromiseKeepAlive,
        roots: Vec<JSValue>,
        convert: impl FnOnce(&mut ScopedContext, D) -> JSResult + 'static,
    ) -> Result<(Self, PromiseResultSlot<D>), i32> {
        let slot = PromiseResultSlot::new(ctx);
        let promise =
            Self::create_with_result_slot_inner(ctx, slot.clone(), keep_alive, roots, convert)?;
        Ok((promise, slot))
    }

    /// [`create_with_result_slot`](Self::create_with_result_slot) driven by a
    /// caller-supplied slot.
    ///
    /// `roots` are extra GC roots for a `convert` built from raw JS handles:
    /// they stay reachable while the job waits, so a collection between
    /// install and commit cannot free them.
    pub(crate) fn create_with_result_slot_inner<D: Send + 'static>(
        ctx: &mut ScopedContext,
        slot: PromiseResultSlot<D>,
        keep_alive: PromiseKeepAlive,
        roots: Vec<JSValue>,
        convert: impl FnOnce(&mut ScopedContext, D) -> JSResult + 'static,
    ) -> Result<Self, i32> {
        // A value already committed is fine: a producer thread can settle
        // before the job is installed, and the first poll takes it.

        // The job keeps a strong `Arc` for its whole lifetime, so a value
        // committed right before the committers drop their references stays
        // reachable. When it is still empty and `strong_count` is 1 (only the
        // job holds a strong reference), all committers are gone without
        // committing: warn in debug, then end the job to clean up.
        let data = slot.data.clone();
        let convert_slot = RefCell::new(Some(convert));

        Promise::create_with_job_inner(ctx, roots, move |cx, promise, rr| {
            let Some(value) = data.value.lock().unwrap().take() else {
                if Arc::strong_count(&data) == 1 {
                    #[cfg(debug_assertions)]
                    debug_assert!(false, "[promise result slot] dropped without commit");
                    // All committers dropped without committing, so no value can
                    // ever arrive. `create_with_job_inner` rejects the still-pending
                    // Promise with this exception.
                    return Err(
                        cx.throw_internal_error("promise result slot dropped without commit")
                    );
                }
                let wait = match keep_alive {
                    PromiseKeepAlive::Always => JobState::Block,
                    PromiseKeepAlive::WhileObserved => {
                        if promise.payload().has_reactions() {
                            JobState::Block
                        } else {
                            JobState::Continue
                        }
                    }
                };
                return Ok(wait);
            };

            if let Some(conv) = convert_slot.borrow_mut().take() {
                // A failed conversion returns `Err`; `create_with_job_inner`
                // rejects the still-pending Promise with the pending exception.
                let v = conv(cx, value)?;
                rr[0].call(cx, JSValue::UNDEFINED, std::slice::from_ref(&v))?;
                Ok(JobState::Done)
            } else {
                #[cfg(debug_assertions)]
                unreachable!("slot value already handled");
                #[cfg(not(debug_assertions))]
                {
                    Err(cx.throw_internal_error("slot value already handled"))
                }
            }
        })
    }

    /// Create Promise driven by a `Receiver`-backed channel.
    ///
    /// The returned Promise is resolved or rejected according to values
    /// received from `rx`. When a value of type `D` is received, `convert`
    /// is called once inside a JS context to produce a `JSResult`, whose
    /// outcome is used to resolve or reject the Promise. If the channel is
    /// disconnected before a value is received, the Promise is rejected
    /// with an internal error.
    ///
    /// `keep_alive` controls whether a waiting (not-yet-settled) Promise keeps
    /// the event loop alive when it is not observed (`await` / `.then()`).
    #[cfg(feature = "crossbeam_channel")]
    pub fn create_with_receiver<D: Send + 'static>(
        ctx: &mut ScopedContext,
        rx: WakeReceiver<D>,
        keep_alive: PromiseKeepAlive,
        convert: impl FnOnce(&mut ScopedContext, D) -> JSResult + 'static,
    ) -> Result<Self, i32> {
        let convert_slot = RefCell::new(Some(convert));

        Self::create_with_job_inner(ctx, Vec::new(), move |cx, promise, rr| {
            match rx.try_recv() {
                Ok(data) => {
                    let mut slot = convert_slot.borrow_mut();
                    if let Some(conv) = slot.take() {
                        // A failed conversion returns `Err`; `create_with_job_inner`
                        // rejects a still-pending Promise with the pending
                        // exception, so the caller always settles.
                        let v = conv(cx, data)?;
                        rr[0].call(cx, JSValue::UNDEFINED, std::slice::from_ref(&v))?;
                        Ok(JobState::Done)
                    } else {
                        Err(cx.throw_internal_error("result already handled"))
                    }
                }
                Err(TryRecvError::Empty) => {
                    let wait = match keep_alive {
                        PromiseKeepAlive::Always => JobState::Block,
                        PromiseKeepAlive::WhileObserved => {
                            if promise.payload().has_reactions() {
                                JobState::Block
                            } else {
                                JobState::Continue
                            }
                        }
                    };
                    Ok(wait)
                }
                Err(TryRecvError::Disconnected) => {
                    // The producer vanished without a value; `create_with_job_inner`
                    // rejects the still-pending Promise with this exception.
                    Err(cx.throw_internal_error("channel disconnected"))
                }
            }
        })
    }

    /// Create Promise driven by an internal bounded channel.
    ///
    /// Returns a pair of `(Promise, WakeSender<D>)`. The sender can be used,
    /// typically from another thread, to send a single value of type `D`;
    /// every successful send — and dropping the sender — wakes the parked
    /// event loop automatically, so the polling job runs promptly. When the
    /// value is received, `convert` is called inside a JS context
    /// to turn it into a `JSValue` and resolve the Promise. If the channel is
    /// disconnected before a value is sent, the Promise is rejected with an
    /// internal error.
    ///
    /// `keep_alive` controls whether a waiting (not-yet-settled) Promise keeps
    /// the event loop alive when it is not observed (`await` / `.then()`).
    #[cfg(feature = "crossbeam_channel")]
    pub fn create_with_channel<D: Send + 'static>(
        ctx: &mut ScopedContext,
        keep_alive: PromiseKeepAlive,
        convert: impl FnOnce(&mut ScopedContext, D) -> JSResult + 'static,
    ) -> Result<(Self, crate::WakeSender<D>), i32> {
        let (tx, rx) = ctx.make_channel(1);
        let promise = Promise::create_with_receiver(ctx, rx, keep_alive, convert)?;
        Ok((promise, tx))
    }

    /// Create \[resolve, reject\] resolving functions pair for `self` promise object.
    ///
    /// Resolving functions hold reference to Promise.
    pub(super) fn make_resolving_functions(
        &self,
        ctx: &mut ScopedContext,
    ) -> Result<[JSValue; 2], i32> {
        let mut resolving_funcs = [JSValue::UNDEFINED, JSValue::UNDEFINED]; // [resolve, reject]
        let pair_gen = self.payload().bump_resolve_gen();

        // Shape of a function with `length` and `name` (both configurable) and
        // this realm's function prototype — the same shape a plain bytecode
        // function starts from, pre-built once and cached per context so the
        // two resolving functions need no incremental property transitions.
        let shape = ctx.function_object_shape(FunctionKind::Normal, false)?;
        let name_val = js_function_name_value(ctx, Atom::CONST_empty_string)?;

        for i in 0..2 {
            let p = PromiseResolvePayload {
                promise: *self,
                pair_gen, // shared between the two functions of this pair
            };
            let mut func = ctx.create_instance_with_shape(
                shape.clone(),
                PayloadPtr::new(
                    if i == 0 {
                        crate::JS_CLASS_PROMISE_RESOLVE_FUNCTION
                    } else {
                        crate::JS_CLASS_PROMISE_REJECT_FUNCTION
                    },
                    p,
                ),
            )?;

            // Slot order follows `function_object_shape`: 0 = length, 1 = name.
            func.set_prop_slot_non_gc(0, JSProperty::Normal(JSValue::from(1)));
            func.set_prop_slot(1, JSProperty::Normal(name_val));
            resolving_funcs[i as usize] = func.into();
        }

        Ok(resolving_funcs)
    }

    #[inline(always)]
    pub const fn gc_ref(&self) -> GcRef<ObjectImpl> {
        self.0
    }

    /// get Promise payload
    #[inline(always)]
    pub fn payload(&self) -> &PromisePayload {
        #[cfg(debug_assertions)]
        {
            unsafe { self.0.as_ref() }.payload_promise().unwrap()
        }
        #[cfg(not(debug_assertions))]
        unsafe {
            self.0.as_ref().payload_promise().unwrap_unchecked()
        }
    }

    /// get Promise payload
    #[inline(always)]
    pub fn payload_mut(&mut self) -> &mut PromisePayload {
        #[cfg(debug_assertions)]
        {
            unsafe { self.0.as_mut() }.payload_promise_mut().unwrap()
        }
        #[cfg(not(debug_assertions))]
        unsafe {
            self.0.as_mut().payload_promise_mut().unwrap_unchecked()
        }
    }

    /// get Promise state.
    #[inline(always)]
    pub fn state(&self) -> PromiseState {
        self.payload().state()
    }

    /// get Promise result.
    /// returned value is duplicated, caller must free it.
    #[inline(always)]
    pub fn result(&self) -> JSValue {
        self.payload().result()
    }

    /// Add this Pending promise to the runtime's GC root list and record its
    /// slot, so [`unroot_pending`](Self::unroot_pending) can remove it in O(1).
    pub(crate) fn root_pending(&self, ctx: &mut ScopedContext) {
        let idx = ctx.rt().gc_pending_promises.len();
        ctx.rt_mut().gc_pending_promises.push(*self);
        self.payload().pending_idx.set(idx);
    }

    /// Remove this promise from the runtime's GC root list in O(1): `swap_remove`
    /// then fix the index of the element that moved into the vacated slot.
    /// A no-op when the promise is not root-pending (already settled).
    pub(crate) fn unroot_pending(&self, ctx: &mut ScopedContext) {
        let idx = self.payload().pending_idx.replace(usize::MAX);
        if idx == usize::MAX {
            return;
        }
        let rt = ctx.rt_mut();
        debug_assert!(
            rt.gc_pending_promises
                .get(idx)
                .is_some_and(|p| p.gc_node_ptr() == self.gc_node_ptr()),
            "stale pending_idx {idx} for promise {:p}",
            self.gc_node_ptr()
        );
        rt.gc_pending_promises.swap_remove(idx);
        if let Some(moved) = rt.gc_pending_promises.get(idx) {
            moved.payload().pending_idx.set(idx);
        }
    }
}

//
// Hooks for Promise class
//
impl Promise {
    /// callback to execute a promise:
    /// setting resolve and reject functions as attaching data of 'executor'.
    /// arg#0: resolve function, arg#1: reject function
    fn executor_handler(ctx: &mut ScopedContext, mut cc: CallContext) -> JSResult {
        for i in 0..2 {
            if !cc.data(i).is_undefined() {
                return Err(ctx.throw_type_error("resolving function already set"));
            } else {
                let _ = cc.replace_data(ctx, i, cc.arg(i));
            }
        }
        Ok(JSValue::UNDEFINED)
    }

    /// see ECMAScript spec `Promise.resolve()` and `Promise.reject()` for details.
    fn from_resolve_or_reject_value(
        ctx: &mut ScopedContext,
        value: JSValue,
        is_reject: bool,
    ) -> Result<Self, i32> {
        let (promise, resolving_funcs) = Self::create(ctx)?;
        resolving_funcs[is_reject as usize].call(
            ctx,
            JSValue::UNDEFINED,
            std::slice::from_ref(&value),
        )?;
        Ok(promise)
    }

    /// Create an Promise with resolving a value.
    /// see ECMAScript spec `Promise.resolve()` for details.
    #[inline(always)]
    pub fn from_resolve_value(ctx: &mut ScopedContext, value: JSValue) -> Result<Self, i32> {
        Self::from_resolve_or_reject_value(ctx, value, false)
    }

    /// Create an Promise with rejecting a value.
    /// see ECMAScript spec `Promise.reject()` for details.
    #[inline(always)]
    pub fn from_reject_value(ctx: &mut ScopedContext, value: JSValue) -> Result<Self, i32> {
        Self::from_resolve_or_reject_value(ctx, value, true)
    }
}

pub const PROMISE_MAGIC_all: i32 = 0;
pub const PROMISE_MAGIC_allSettled: i32 = 1;
pub const PROMISE_MAGIC_any: i32 = 2;

// Keyed variants (Promise.allKeyed / Promise.allSettledKeyed). The reject bit
// (4) marks the reject twin of an allSettledKeyed resolve element; resolve_type
// (bits 0-1) distinguishes `all` (0) from `allSettled` (1). `allKeyed` reuses
// PROMISE_MAGIC_all (0) since it has no reject twin.
pub const PROMISE_MAGIC_allKeyed: i32 = PROMISE_MAGIC_all;
pub const PROMISE_MAGIC_allSettledKeyed: i32 = PROMISE_MAGIC_allSettled | 4;

pub(crate) fn remainingElementsCount_add(
    ctx: &mut ScopedContext,
    mut resolve_element_env: JSValue,
    addend: i32,
) -> Result<i32, i32> {
    let mut remainingElementsCount = resolve_element_env
        .get_property_u32(ctx, 0)?
        .to_number(ctx)?
        .to_i32();

    remainingElementsCount += addend;
    resolve_element_env.set_property_u32(ctx, 0, JSValue::from(remainingElementsCount))?;

    Ok(if remainingElementsCount == 0 { 1 } else { 0 })
}

pub fn js_promise_all_resolve_element(ctx: &mut ScopedContext, mut cc: CallContext) -> JSResult {
    let resolve_type = cc.magic() & 3;
    let is_reject = cc.magic() & 4 != 0;

    let alreadyCalled = cc.data(0).to_bool()?;
    let mut values = cc.data(2);
    let resolve = cc.data(3);
    let resolve_element_env = cc.data(4);
    let index = cc.data(1).to_number(ctx)?.to_i32();

    if alreadyCalled {
        return Ok(JSValue::UNDEFINED);
    }

    let _ = cc.replace_data(ctx, 0, JSValue::TRUE);

    let obj: JSValue = if resolve_type == PROMISE_MAGIC_allSettled {
        let mut ob = ctx.create_base_object()?;

        // Interned once and reused: `allSettled` may run per element.
        let status_val =
            ctx.create_string_interned(if is_reject { "rejected" } else { "fulfilled" })?;

        // Both own props in one shape transition (no intermediate shape).
        ob.add_own_properties(
            ctx,
            &[
                (
                    Atom::CONST_status,
                    JS_PROP_C_W_E,
                    JSValue::make_string(status_val),
                ),
                (
                    if is_reject {
                        Atom::CONST_reason
                    } else {
                        Atom::CONST_value
                    },
                    JS_PROP_C_W_E,
                    cc.arg(0),
                ),
            ],
        )?;

        ob.into()
    } else {
        cc.arg(0)
    };

    // Protect obj from GC before writing into values. define_property_value_u32
    // may trigger destruct_fast_array which allocates and could fire arena GC.
    // obj is a LOCAL of the current child scope (NFuncPayload::call uses
    // with_new_scope), but protect explicitly to be safe.
    ctx.gc_protect_transient(&obj);
    values.define_property_value_u32(ctx, index as u32, obj, JS_PROP_C_W_E)?;

    match remainingElementsCount_add(ctx, resolve_element_env, -1)? {
        1 => {
            let arg = if resolve_type == PROMISE_MAGIC_any {
                js_aggregate_error_constructor(ctx, values).err()?
            } else {
                values
            };
            resolve.call(ctx, JSValue::UNDEFINED, std::slice::from_ref(&arg))?;
        }
        0 => {}
        _ => {
            unreachable!()
        }
    }

    Ok(JSValue::UNDEFINED)
}

pub(crate) fn js_promise_constructor(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let exec_func = cc.arg(0).ensure_callable(ctx)?;
    Promise::create_with_executor(ctx, exec_func, cc.this()).map(JSValue::from)
}
