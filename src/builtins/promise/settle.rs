// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

use std::ptr::NonNull;

use gc_lite::{GcHead, GcTrace, GcTraceCtx};

use crate::{
    ErrorKind, Exception, GcBind, JS_CLASS_PROMISE_REJECT_FUNCTION, JobGcTrace, JobGcTrace2,
    JobGcTrace3,
    atom::Atom,
    context::ScopedContext,
    error::JSResult,
    object::{JS_SpeciesConstructor, Object, PromiseResolveFunc},
    utils::unlikely,
    value::JSValue,
};

use super::{Promise, PromiseState};

/// Promise resolving function data
#[derive(Debug)]
pub struct PromiseResolvePayload {
    /// the target Promise
    pub(super) promise: Promise,

    /// Generation of the resolving-functions pair this function belongs to.
    /// Both functions of a pair share it; the promise records the highest
    /// generation that has started resolving (see `PromisePayload::begin_resolve`).
    pub(super) pair_gen: u32,
}

impl GcTrace for PromiseResolvePayload {
    fn trace(&self, gcx: &mut GcTraceCtx) {
        self.promise.trace(gcx);
    }
}

impl PromiseResolveFunc {
    pub fn class_call(
        ctx: &mut ScopedContext,
        func_obj: JSValue,
        _this_val: JSValue,
        args: &[JSValue],
        _flags: i32,
    ) -> JSResult {
        let prf = PromiseResolveFunc::try_from(func_obj).unwrap();
        let class_id = prf.class_id();

        let (mut promise, pair_gen) = {
            let s = prf.payload();
            (s.promise, s.pair_gen)
        };

        // [[AlreadyResolved]]: a call from this pair, or from an older pair
        // that has already resolved, is a no-op.
        if !promise.payload().begin_resolve(pair_gen) {
            return Ok(JSValue::UNDEFINED);
        }

        let is_reject = class_id == JS_CLASS_PROMISE_REJECT_FUNCTION;
        let resolution = if !args.is_empty() {
            args[0]
        } else {
            JSValue::UNDEFINED
        };

        if is_reject || !resolution.is_object() {
            promise.settle(ctx, resolution, is_reject);
            return Ok(JSValue::UNDEFINED);
        } else if unlikely(resolution.is_same(promise.into())) {
            let err_val = ctx
                .create_error_object(
                    ErrorKind::Type,
                    "promise self resolution",
                    ctx.throw_need_backtrace(),
                )
                .map_or(Exception::OutOfMemory.to_value(ctx), JSValue::from);
            promise.reject(ctx, err_val);
            return Ok(JSValue::UNDEFINED);
        } else if let Ok(then) = resolution.get_property(ctx, Atom::CONST_then) {
            if then.is_callable() {
                ctx.queue_oneshot_job(
                    move |cx| js_promise_resolve_thenable_job(cx, promise, resolution, then),
                    JobGcTrace3 {
                        a: prf,
                        b: resolution,
                        c: then,
                    },
                );
            } else {
                promise.settle(ctx, resolution, is_reject);
            }
        } else {
            let err_val = ctx.take_exception().to_value(ctx);
            promise.reject(ctx, err_val);
        }

        Ok(JSValue::UNDEFINED)
    }

    pub fn payload(&self) -> &PromiseResolvePayload {
        unsafe {
            self.0
                .as_ref()
                .payload_promise_resolving_function()
                .unwrap()
        }
    }

    pub fn payload_mut(&mut self) -> &mut PromiseResolvePayload {
        unsafe {
            self.0
                .as_mut()
                .payload_promise_resolving_function_mut()
                .unwrap()
        }
    }
}

#[derive(Debug, Clone, Copy, GcTrace)]
pub(super) struct PromiseReaction {
    pub(super) resolving_funcs: [JSValue; 2],
    pub(super) handler: JSValue,
}

impl Default for PromiseReaction {
    fn default() -> Self {
        Self {
            resolving_funcs: [const { JSValue::UNDEFINED }; 2],
            handler: JSValue::UNDEFINED,
        }
    }
}

impl GcBind for PromiseReaction {
    /// A reaction is not a node: the promise payload traces it. The edges its
    /// slot records are the two resolvers and the handler.
    fn bind_node(&self, ctx: &ScopedContext, owner: NonNull<GcHead>) {
        for f in self.resolving_funcs {
            ctx.bind_node_value(owner, f);
        }
        ctx.bind_node_value(owner, self.handler);
    }
}

impl JobGcTrace for PromiseReaction {
    #[inline(always)]
    fn job_gc_trace(&self, gcx: &mut GcTraceCtx) {
        self.trace(gcx);
    }
}

impl JobGcTrace for PromiseResolveFunc {
    #[inline(always)]
    fn job_gc_trace(&self, gcx: &mut GcTraceCtx) {
        self.trace(gcx);
    }
}

impl Promise {
    /// Add a chained reaction to Promise.
    ///
    /// Arguments:
    /// - `reaction_funcs` - [success, fail] reaction callback functions, user's logic.
    /// - `cap_resolving_funcs` - resolving functions of wrapper promise,
    ///   which activates the `reaction_funcs` execution.
    pub(crate) fn reaction(
        &mut self,
        ctx: &mut ScopedContext,
        reaction_funcs: [JSValue; 2],
        cap_resolving_funcs: [JSValue; 2],
    ) -> Result<(), i32> {
        let success = PromiseReaction {
            resolving_funcs: cap_resolving_funcs,
            handler: {
                let h = reaction_funcs[0];
                if h.is_callable() {
                    h
                } else {
                    JSValue::UNDEFINED
                }
            },
        };
        let fail = PromiseReaction {
            resolving_funcs: cap_resolving_funcs,
            handler: {
                let h = reaction_funcs[1];
                if h.is_callable() {
                    h
                } else {
                    JSValue::UNDEFINED
                }
            },
        };

        let (state, result, is_handled) = {
            let s = self.payload();
            (s.state(), s.result(), s.is_handled())
        };

        match state {
            PromiseState::Pending => {
                // store + write barrier in one step: the promise may already
                // be old while the reaction handlers are young.
                let self_node = self.gc_node_ptr();
                self.payload_mut()
                    .add_reaction(ctx, self_node, success, fail);
            }
            _ => {
                if state == PromiseState::Rejected
                    && !is_handled
                    && let Some(cb) = ctx.rt().host_promise_rejection_tracker
                {
                    let opaque = ctx.rt().host_promise_rejection_tracker_opaque;
                    cb(ctx, *self, result, true as i32, opaque);
                }

                let act = if state == PromiseState::Fulfilled {
                    success
                } else {
                    fail
                };

                // add a job to poll promise reaction in runtime tick
                let is_reject = state == PromiseState::Rejected;
                ctx.queue_oneshot_job(
                    move |cx| js_promise_reaction_job(cx, act, result, is_reject),
                    JobGcTrace2 { a: act, b: result },
                );
            }
        }

        self.payload_mut().set_handled(true);
        Ok(())
    }

    /// Create wrapper promise for `then()`, register reaction handlers to `self` promise.
    /// `resolve` and `reject` are callback functions.
    pub fn then(
        &mut self,
        ctx: &mut ScopedContext,
        success: JSValue,
        fail: JSValue,
    ) -> Result<Object, i32> {
        let ctor = JS_SpeciesConstructor(ctx, (*self).into(), JSValue::UNDEFINED)?;
        let (wrap_promise, rr) = Self::create_with_ctor(ctx, ctor)?;

        self.reaction(ctx, [success, fail], rr)?;
        Ok(wrap_promise)
    }

    /// Internal `PerformPromiseThen` equivalent: create a wrapper promise and
    /// register reaction handlers **without** looking up `@@species`.  Use this
    /// from host code (e.g. Streams pipeTo) that must not call the
    /// user-visible `Promise.prototype.then`.
    pub fn perform_then(
        &mut self,
        ctx: &mut ScopedContext,
        success: JSValue,
        fail: JSValue,
    ) -> Result<Object, i32> {
        let (wrap_promise, rr) = Self::create_with_ctor(ctx, JSValue::UNDEFINED)?;
        self.reaction(ctx, [success, fail], rr)?;
        Ok(wrap_promise)
    }

    /// Save result `value` and update promise status to 'fulfilled' or 'rejected'.
    /// Call chained reactions which was registered by `then()`, `catch()` or `finally()`.
    ///
    /// In zuqe, `Promise::resolve()` / `Promise::reject()` bypass the
    /// resolving-function closure and settle the promise directly. Multiple
    /// code paths (e.g. abort/error vs. normal completion in Streams) may
    /// race to settle the same promise. To match the spec's observable
    /// behaviour (second settle is a silent no-op), we return early when the
    /// promise is no longer Pending.
    fn settle(&mut self, ctx: &mut ScopedContext, value: JSValue, is_reject: bool) {
        // Per ECMAScript 2027 §27.5.1.3 (CreateResolvingFunctions), the resolve
        // and reject functions produced by `CreateResolvingFunctions` share a
        // `promiseOrEmpty` record whose `[[Value]]` is set to **empty** after the
        // first invocation. Subsequent calls hit the early-return step
        // (`If promiseOrEmpty.[[Value]] is empty, return undefined`) and are
        // no-ops. The corresponding `FulfillPromise` (§27.5.1.4) and
        // `RejectPromise` (§27.5.1.7) both carry the normative assertion
        // `Assert: promise.[[PromiseState]] is pending`, which is guaranteed to
        // hold because the resolving-function closure prevents double-settling.
        if self.payload().state() != PromiseState::Pending {
            #[cfg(debug_assertions)]
            eprintln!(
                "[zuqe] Promise::{} called on already-{} promise (state={:?}) — no-op per ECMA-262 §27.5.1.3",
                if is_reject { "reject" } else { "resolve" },
                if is_reject { "rejected" } else { "fulfilled" },
                self.payload().state(),
            );
            return;
        }

        // Remove from pending_promises — the Promise is no longer Pending.
        // O(1) via the slot index recorded when it was rooted.
        let self_node = self.gc_node_ptr();
        self.unroot_pending(ctx);

        let (state, is_handled) = {
            let s = if is_reject {
                PromiseState::Rejected
            } else {
                PromiseState::Fulfilled
            };
            let p = self.payload_mut();
            p.set_state(s);
            // store + write barrier in one step: the promise may be old here
            // and `value` young (the pre-store `bind_node_value` is gone).
            p.set_result(ctx, self_node, value);

            (s, p.is_handled())
        };

        if state == PromiseState::Rejected
            && !is_handled
            && let Some(f) = ctx.rt().host_promise_rejection_tracker
        {
            let opaque = ctx.rt().host_promise_rejection_tracker_opaque;
            f(ctx, *self, value, 0, opaque);
        }

        // call chained reactions
        let mut reactions = self.payload_mut().take_reactions();
        for act in reactions[is_reject as usize].drain(..) {
            ctx.queue_oneshot_job(
                move |cx| js_promise_reaction_job(cx, act, value, is_reject),
                JobGcTrace2 { a: act, b: value },
            );
        }
    }

    /// Update promise state to fulfilled with result `value`.
    /// Call chained reactions.
    #[inline(always)]
    pub fn resolve(&mut self, ctx: &mut ScopedContext, value: JSValue) {
        self.settle(ctx, value, false);
    }

    /// Update promise state to rejected with result `value`.
    /// Call chained reactions.
    #[inline(always)]
    pub fn reject(&mut self, ctx: &mut ScopedContext, value: JSValue) {
        self.settle(ctx, value, true);
    }
}

/// Execute a Promise reaction job for a settled Promise.
///
/// # Description
///
/// The originating Promise is guaranteed to be already fulfilled or rejected
/// when this function is called; this function is never invoked while the Promise is pending.
/// So, this is a oneshot microtask, it won't schedule any new jobs.
pub(super) fn js_promise_reaction_job(
    ctx: &mut ScopedContext,
    action: super::PromiseReaction,
    arg: JSValue,
    is_reject: bool,
) -> Result<(), i32> {
    let mut result = if action.handler.is_undefined() {
        if is_reject {
            let _ = ctx.throw_value(arg);
            JSValue::EXCEPTION
        } else {
            arg
        }
    } else {
        action
            .handler
            .call(ctx, JSValue::UNDEFINED, std::slice::from_ref(&arg))
            .unwrap_or(JSValue::EXCEPTION)
    };

    let is_reject: bool = if result.is_exception() {
        result = ctx.take_exception().to_value(ctx);
        true
    } else {
        false
    };

    let func = &action.resolving_funcs[is_reject as usize];

    // as an extension, we support undefined as value to avoid
    // creating a dummy promise in the 'await' implementation of async functions
    if !func.is_undefined() {
        // This is a job: a `?` here would drop the reaction job without
        // settling anything downstream. Swallowing it keeps the chain intact —
        // a failed settle leaves the derived Promise pending, which is the
        // failure mode the caller can already observe.
        let _ = func.call(ctx, JSValue::UNDEFINED, std::slice::from_ref(&result));
    }

    Ok(())
}

pub(super) fn js_promise_resolve_thenable_job(
    ctx: &mut ScopedContext,
    promise: Promise,
    thenable: JSValue,
    then_func: JSValue,
) -> Result<(), i32> {
    // `?` here would escape the job, and the event loop drops an escaped job
    // without settling anything — the Promise would stay pending forever. So
    // every failure below is turned into a rejection (or swallowed, once
    // rejecting is itself impossible) instead of being returned.
    let rr = match promise.make_resolving_functions(ctx) {
        Ok(rr) => rr,
        Err(_) => {
            let err_val = ctx.take_exception().to_value(ctx);
            let mut p = promise;
            p.reject(ctx, err_val);
            return Ok(());
        }
    };
    if then_func.call(ctx, thenable, &rr).is_err() {
        let err_val = ctx.take_exception().to_value(ctx);
        let _ = rr[1].call(ctx, JSValue::UNDEFINED, std::slice::from_ref(&err_val));
    }

    Ok(())
}
