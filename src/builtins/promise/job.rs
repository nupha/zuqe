// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

use gc_lite::{GcTrace, GcTraceCtx};

use crate::{JSValue, JobGcTrace, ScopedContext};

use super::{Promise, PromiseReaction, PromiseResolveFunc};

impl JobGcTrace for PromiseReaction {
    #[inline(always)]
    fn job_trace_values(&self, gcx: &mut GcTraceCtx) {
        self.trace(gcx);
    }
}

impl JobGcTrace for PromiseResolveFunc {
    #[inline(always)]
    fn job_trace_values(&self, gcx: &mut GcTraceCtx) {
        self.trace(gcx);
    }
}

pub(crate) struct JobGcTraceValues {
    pub(crate) rr: [JSValue; 2],
    pub(crate) roots: Vec<JSValue>,
}

impl JobGcTrace for JobGcTraceValues {
    fn job_trace_values(&self, tr: &mut GcTraceCtx) {
        for v in self.rr.iter().chain(self.roots.iter()) {
            v.trace(tr);
        }
    }
}

pub(crate) struct JobGcTrace2<A, B> {
    pub a: A,
    pub b: B,
}

impl<A, B> JobGcTrace for JobGcTrace2<A, B>
where
    A: JobGcTrace,
    B: JobGcTrace,
{
    #[inline(always)]
    fn job_trace_values(&self, tr: &mut GcTraceCtx) {
        self.a.job_trace_values(tr);
        self.b.job_trace_values(tr);
    }
}

pub(crate) struct JobGcTrace3<A, B, C> {
    pub a: A,
    pub b: B,
    pub c: C,
}

impl<A, B, C> JobGcTrace for JobGcTrace3<A, B, C>
where
    A: JobGcTrace,
    B: JobGcTrace,
    C: JobGcTrace,
{
    #[inline(always)]
    fn job_trace_values(&self, tr: &mut GcTraceCtx) {
        self.a.job_trace_values(tr);
        self.b.job_trace_values(tr);
        self.c.job_trace_values(tr);
    }
}

pub(crate) struct JobGcTrace4<A, B, C, D> {
    pub a: A,
    pub b: B,
    pub c: C,
    pub d: D,
}

impl<A, B, C, D> JobGcTrace for JobGcTrace4<A, B, C, D>
where
    A: JobGcTrace,
    B: JobGcTrace,
    C: JobGcTrace,
    D: JobGcTrace,
{
    #[inline(always)]
    fn job_trace_values(&self, tr: &mut GcTraceCtx) {
        self.a.job_trace_values(tr);
        self.b.job_trace_values(tr);
        self.c.job_trace_values(tr);
        self.d.job_trace_values(tr);
    }
}

/// JobGcTrace wrapper for 5 values (used by js_dynamic_import).
pub(crate) struct JobGcTrace5<A, B, C, D, E> {
    pub a: A,
    pub b: B,
    pub c: C,
    pub d: D,
    pub e: E,
}

impl<A: JobGcTrace, B: JobGcTrace, C: JobGcTrace, D: JobGcTrace, E: JobGcTrace> JobGcTrace
    for JobGcTrace5<A, B, C, D, E>
{
    fn job_trace_values(&self, gcx: &mut GcTraceCtx) {
        self.a.job_trace_values(gcx);
        self.b.job_trace_values(gcx);
        self.c.job_trace_values(gcx);
        self.d.job_trace_values(gcx);
        self.e.job_trace_values(gcx);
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
    action: PromiseReaction,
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
