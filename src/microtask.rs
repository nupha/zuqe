// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

use gc_lite::{GcTrace, GcTraceCtx, GcTraceFn};

use crate::{ScopedContext, context::ContextImpl, value::JSValue};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum JobState {
    /// Job completed; removed from queue.
    Done,
    /// Job is blocked waiting for an external event (I/O, Timer, Promise
    /// resolve, …). Re-queued for the next tick **and** counts as parked:
    /// the event loop must not exit while a blocked job is pending.
    Block,
    /// Job is still in progress and will be re-queued for the next tick,
    /// but does NOT count as parked — the event loop may go idle (and the
    /// process exit) while this job is pending. Used by promises that only
    /// need polling while observed (awaited / `.then`-ed).
    Continue,
}

/// A polling job running in background, known as 'micro task'.
/// May return `Block` or `Continue` to be re-queued for the next tick.
pub(crate) struct PollingJob {
    /// It's safe to call js functions inside this closure.
    runnable: Box<dyn Fn(&mut ScopedContext) -> Result<JobState, i32>>,
    /// To trace gc nodes that are referenced by this job.
    pub(crate) gc_trace: Option<Box<dyn GcTraceFn>>,
}

impl GcTrace for PollingJob {
    #[inline(always)]
    fn trace(&self, gcx: &mut GcTraceCtx) {
        if let Some(f) = self.gc_trace.as_ref() {
            f(gcx)
        }
    }
}

impl PollingJob {
    #[inline(always)]
    pub fn run(&self, ctx: &mut ScopedContext) -> Result<JobState, i32> {
        (self.runnable)(ctx)
    }
}

/// One-shot job — executed once and always completes; never retried.
pub(crate) struct OneshotJob {
    pub(crate) runnable: Box<dyn Fn(&mut ScopedContext) -> Result<(), i32>>,
    pub(crate) gc_trace: Option<Box<dyn GcTraceFn>>,
}

impl OneshotJob {
    #[inline(always)]
    pub fn run(self, ctx: &mut ScopedContext) -> Result<(), i32> {
        (self.runnable)(ctx)
    }
}

impl GcTrace for OneshotJob {
    #[inline(always)]
    fn trace(&self, gcx: &mut GcTraceCtx) {
        if let Some(f) = self.gc_trace.as_ref() {
            f(gcx)
        }
    }
}

pub trait JobGcTrace {
    fn job_gc_trace(&self, gcx: &mut GcTraceCtx);
}

impl JobGcTrace for () {
    #[inline(always)]
    fn job_gc_trace(&self, _: &mut GcTraceCtx) {}
}

impl JobGcTrace for JSValue {
    #[inline(always)]
    fn job_gc_trace(&self, gcx: &mut GcTraceCtx) {
        self.trace(gcx);
    }
}

impl<T: JobGcTrace> JobGcTrace for [T] {
    #[inline(always)]
    fn job_gc_trace(&self, gcx: &mut GcTraceCtx) {
        for v in self {
            v.job_gc_trace(gcx);
        }
    }
}

impl<T: JobGcTrace, const N: usize> JobGcTrace for [T; N] {
    #[inline(always)]
    fn job_gc_trace(&self, gcx: &mut GcTraceCtx) {
        self.as_slice().job_gc_trace(gcx);
    }
}

impl<T: JobGcTrace> JobGcTrace for Vec<T> {
    #[inline(always)]
    fn job_gc_trace(&self, gcx: &mut GcTraceCtx) {
        self.as_slice().job_gc_trace(gcx);
    }
}

impl<T: JobGcTrace> JobGcTrace for Box<[T]> {
    #[inline(always)]
    fn job_gc_trace(&self, gcx: &mut GcTraceCtx) {
        (**self).job_gc_trace(gcx);
    }
}

impl<T: JobGcTrace> JobGcTrace for &[T] {
    #[inline(always)]
    fn job_gc_trace(&self, gcx: &mut GcTraceCtx) {
        (*self).job_gc_trace(gcx);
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
    fn job_gc_trace(&self, tr: &mut GcTraceCtx) {
        self.a.job_gc_trace(tr);
        self.b.job_gc_trace(tr);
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
    fn job_gc_trace(&self, tr: &mut GcTraceCtx) {
        self.a.job_gc_trace(tr);
        self.b.job_gc_trace(tr);
        self.c.job_gc_trace(tr);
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
    fn job_gc_trace(&self, tr: &mut GcTraceCtx) {
        self.a.job_gc_trace(tr);
        self.b.job_gc_trace(tr);
        self.c.job_gc_trace(tr);
        self.d.job_gc_trace(tr);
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
    fn job_gc_trace(&self, gcx: &mut GcTraceCtx) {
        self.a.job_gc_trace(gcx);
        self.b.job_gc_trace(gcx);
        self.c.job_gc_trace(gcx);
        self.d.job_gc_trace(gcx);
        self.e.job_gc_trace(gcx);
    }
}

impl ContextImpl {
    /// Add a pending micro-task (polling mode, may return `Block` or `Continue`).
    ///
    /// The job lives in this context's runtime heap. A job that captures a
    /// **strong** handle to that same runtime (or to a runtime that holds it)
    /// forms a cycle — job → runtime → heap → job — and the runtime can never
    /// be freed. Capture such handles weakly.
    pub fn queue_job<GCN, F>(&mut self, runnable: F, gc_trace_nodes: GCN)
    where
        GCN: JobGcTrace + 'static,
        F: Fn(&mut ScopedContext) -> Result<JobState, i32> + 'static,
    {
        self.polling_jobs.push_back(PollingJob {
            runnable: Box::new(runnable),
            gc_trace: Some(Box::new(move |gcx| gc_trace_nodes.job_gc_trace(gcx))),
        });
    }

    /// Add a one-shot micro-task — executed once and always completes; never retried.
    ///
    /// See [`ContextImpl::queue_job`] for the capture discipline a job must
    /// follow.
    pub fn queue_oneshot_job<GCN, F>(&mut self, runnable: F, gc_trace_nodes: GCN)
    where
        GCN: JobGcTrace + 'static,
        F: Fn(&mut ScopedContext) -> Result<(), i32> + 'static,
    {
        self.oneshot_jobs.push_back(OneshotJob {
            runnable: Box::new(runnable),
            gc_trace: Some(Box::new(move |gcx| gc_trace_nodes.job_gc_trace(gcx))),
        });
    }
}
