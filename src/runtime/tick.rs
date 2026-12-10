// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

use std::time::Instant;

use gc_lite::GcNode;

use crate::{
    Exception, JobTraceRef,
    context::{ContextPtr, ScopedContext},
    microtask::JobState,
};

#[cfg(feature = "crossbeam_channel")]
use crate::{WakeReceiver, WakeSender};

use super::{RuntimeImpl, RuntimePtr};

impl<'c> ScopedContext<'c> {
    #[inline(always)]
    pub fn add_tick_handler(&mut self, f: fn(&mut ScopedContext) -> bool) {
        self.tick_handlers.push(f);
    }

    /// Clonable handle to this context's runtime event loop. Capture it on
    /// the JS thread and move it into producer tasks/threads (channel senders
    /// etc.); calling `wake()` after pushing work re-ticks the parked loop.
    /// Per-runtime — holding handles of many runtimes at once is fine.
    #[inline(always)]
    pub fn wake_handle(&self) -> crate::runtime::WakeHandle {
        self.rt().wake_handle()
    }

    /// Create a bounded channel whose sender wakes this event loop
    /// automatically on every send and on drop. The `n` parameter is the
    /// channel capacity. Pair it with a channel poller job so a `Parked`
    /// round is woken by the producer.
    #[cfg(feature = "crossbeam_channel")]
    pub fn make_channel<D: Send + 'static>(
        &self,
        n: usize,
    ) -> (WakeSender<D>, crate::WakeReceiver<D>) {
        let (tx, rx) = crate::channel::bounded(n);
        (
            WakeSender::from(tx, self.wake_handle()),
            WakeReceiver::from(rx),
        )
    }

    /// Create an unbounded channel whose sender wakes this event loop
    /// automatically on every send and on drop (all senders gone). Pair it
    /// with a channel poller job so a `Parked` round is woken by the
    /// producer — the infrastructure guarantee behind "every `Again` wait
    /// has a wake source"; producers cannot forget.
    ///
    /// `D` need not be `Send`: JS-thread-only channels (e.g. carrying
    /// `Object` handles) are supported; `send_async` (for cross-thread
    /// producers) does require `Send`.
    #[cfg(feature = "crossbeam_channel")]
    pub fn make_local_channel<D: 'static>(&self) -> (WakeSender<D>, crate::WakeReceiver<D>) {
        let (tx, rx) = crate::channel::unbounded();
        (
            WakeSender::from(tx, self.wake_handle()),
            WakeReceiver::from(rx),
        )
    }

    /// Advise the event-loop driver of the earliest time a polling job needs
    /// to run again (e.g. a timer's next deadline). A `Parked` round then
    /// suspends until this instant (or an external wake) instead of spinning.
    /// Accumulates the minimum across jobs of one tick; consumed by `tick()`.
    pub fn set_poll_hint(&mut self, at: Instant) {
        let prev = self.poll_hint.replace(Some(at));
        if let Some(d) = prev
            && d < at
        {
            self.poll_hint.set(Some(d));
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum TickStatus {
    /// This round made real progress: a job completed (Done/Err), a tick
    /// handler reported new work, or a oneshot job is still queued. The
    /// caller should call `tick()` again immediately to advance.
    Progress,
    /// No real progress this round, but a polling job is still spinning on
    /// `Block` (waiting on external IO or a timer deadline). Those jobs are
    /// re-queued (never lost) but produced no new work. The `Option<Instant>`
    /// is the earliest deadline any such job reported via
    /// `set_poll_hint` (`None` = wait for external wake only). The caller
    /// decides: the sync loop suspends on a condvar, the async path parks via
    /// the parker thread (Pending), and the agent `drain_jobs` terminates —
    /// so a pure-`Block` wait can never dead-loop or hot-spin.
    Park(Option<Instant>),
    /// The event loop is genuinely idle (no Progress, no Parked) or was
    /// interrupted. Every caller terminates its drive loop.
    Idle,
}

/// Merge one runtime's tick outcome into the tree aggregate.
fn merge_status(
    st: TickStatus,
    progress: &mut bool,
    parked: &mut bool,
    hint: &mut Option<Instant>,
) {
    match st {
        TickStatus::Progress => *progress = true,
        TickStatus::Park(h) => {
            *parked = true;
            if let Some(d) = h {
                *hint = Some(hint.map_or(d, |x| x.min(d)));
            }
        }
        TickStatus::Idle => {}
    }
}

/// Run background jobs for one round of the runtime at `rt` **and its
/// children**.
///
/// The aggregate is the strongest outcome across the tree: `Progress` if any
/// runtime made progress, else `Park` (earliest reported deadline) if any is
/// blocked, else `Idle`. A root runtime's interrupt stops the whole tree.
///
/// `rt` must point at a live runtime. Every `&mut RuntimeImpl` borrow below
/// is scoped, and none of them is live while a child runs: a child may
/// re-enter this runtime (e.g. to call a callback that lives in its heap),
/// and that must not alias a live `&mut RuntimeImpl`.
///
/// Taking a raw pointer rather than `&mut RuntimeImpl` is what lets a
/// context drive its own runtime: a context knows its runtime, so it has no
/// business being handed one.
pub(super) fn tick_tree(mut rt: RuntimePtr) -> TickStatus {
    let self_status = (*rt).tick_self();

    // A root interrupt (e.g. `process.exit`) stops the whole tree.
    #[cfg(feature = "child_runtime")]
    if (&*rt).is_root() && (&*rt).has_interrupt() {
        return TickStatus::Idle;
    }

    let mut progress = false;
    let mut parked = false;
    let mut hint: Option<Instant> = None;
    merge_status(self_status, &mut progress, &mut parked, &mut hint);

    #[cfg(feature = "child_runtime")]
    {
        // The live children, as strong handles: the snapshot is what lets the
        // tree tick drop this runtime's `&mut RuntimeImpl` borrow before a
        // child runs, and the strong handles keep the children alive for the
        // whole round. The tick list itself is left in place — a child
        // created during the round is pushed onto it and must not be lost.
        //
        // Inline for the usual case: a runtime has few children, and this
        // buffer is rebuilt on every tick of the tree.
        let mut out =
            smallvec::SmallVec::<[super::Runtime; 4]>::with_capacity((&*rt).children.len());
        for w in (&*rt).children.iter() {
            if let Some(rc) = w.upgrade() {
                out.push(super::Runtime::from_inner(rc));
            }
        }
        for mut child in out {
            merge_status(child.tick(), &mut progress, &mut parked, &mut hint);
        }
        // Prune the children that died during the round.
        (&mut *rt).children.retain(|w| w.upgrade().is_some());
    }

    if progress {
        TickStatus::Progress
    } else if parked {
        TickStatus::Park(hint)
    } else {
        TickStatus::Idle
    }
}

impl RuntimeImpl {
    /// Run this runtime's own jobs for one round (no children).
    ///
    /// The tree tick lives on [`Runtime::tick`](super::Runtime::tick): it
    /// drives the children through their own handles so that this runtime's
    /// `&mut RuntimeImpl` borrow is not live while a child runs.
    pub(super) fn tick_self(&mut self) -> TickStatus {
        let mut had_progress = false;
        let mut had_blocked = false;
        let mut hint: Option<Instant> = None;

        for mut ctx in self.context_list.iter().copied() {
            ctx.with_new_scope(|cx| {
                // 1. Run all one-shot jobs first (always complete, never retry).
                //    New oneshot jobs may be queued during execution, so keep
                //    draining until the queue is empty.
                if !cx.oneshot_jobs.is_empty() {
                    while let Some(job) = cx.oneshot_jobs.pop_front() {
                        self.gc_job.replace(JobTraceRef::of(&job)); // hold job gc tracer so GC can trace it during run()
                        // Run each microtask in its own GC scope: the temporaries
                        // one job allocates (e.g. async resolve functions /
                        // Promise objects created per `await`) are released when
                        // that job ends. A single shared scope would pin every
                        // step's locals until the whole queue drains — and since
                        // each `await` enqueues the next job, an await loop would
                        // accumulate ~unbounded memory. See test262/microtask GC.
                        let res = cx.with_new_scope(|job_cx| job.run(job_cx));
                        self.gc_job.take(); // release gc tracer

                        if res.is_err() {
                            // ES §9.5: a failed one-shot job is dropped and its
                            // exception isolated, never leaked into later work.
                            log::warn!("[task error] job failed: {:?}", self.cur_exception);
                            self.cur_exception = Exception::No;
                            continue;
                        } else if self.interrupt_code.is_some() {
                            // Interrupt detected — stop now
                            break;
                        }
                    }
                }

                if self.interrupt_code.is_none() {
                    // 2. Run polling jobs (may return `Again`) — one round only.
                    //    Skip if interrupt is pending.
                    let num = cx.polling_jobs.len();
                    for _ in 0..num {
                        let Some(job) = cx.polling_jobs.pop_front() else {
                            break;
                        };

                        // put job trace to temp holder and run the job
                        self.gc_job.replace(crate::microtask::JobTraceRef::of(&job));
                        let res = job.run(cx);
                        self.gc_job.take();

                        match res {
                            Ok(JobState::Block) => {
                                // Re-queue for the next round. A pending-channel
                                // promise (fetch/fs/...) is waiting on IO; it only
                                // resolves once the IO thread pushes a value into the
                                // channel. We do NOT set `may_have_new_job` here — this
                                // round made no real progress, so the sync `eval_wait`
                                // loop must not busy-exit and the agent `drain_jobs`
                                // must be able to terminate. The job is safely
                                // re-queued and will be polled again next round (or by
                                // the next `tick()` caller), so it is never lost.
                                had_blocked = true;
                                cx.polling_jobs.push_back(job);
                            }
                            Ok(JobState::Continue) => {
                                // Same re-queue safety as `Again`, but does NOT count
                                // as `Parked`: an unobserved (fire-and-forget) promise
                                // must not keep the event loop — and thus the process —
                                // alive. The job is never lost, so it keeps polling on
                                // any later round driven by other work.
                                cx.polling_jobs.push_back(job);
                            }
                            Ok(JobState::Done) => {
                                had_progress = true;
                            }
                            Err(_) => {
                                // ES §9.5 host hook: a job that fails must not
                                // take the loop down, and must not leak its
                                // exception into unrelated work. Drop the job and
                                // isolate the exception exactly as an uncaught
                                // error is isolated elsewhere (see the assertion
                                // at the end of `tick_self`).
                                //
                                // The job is dropped, so anything it owned to
                                // settle stays unsettled; that is the job's own
                                // contract (promise.md §3.1), and every engine
                                // constructor turns a failure into a rejection
                                // before returning.
                                log::warn!("[task error] job failed: {:?}", self.cur_exception);
                                self.cur_exception = Exception::No;
                                // Don't re-queue — treat as Done.
                                had_progress = true;
                            }
                        }

                        // Interrupt detected — stop now
                        if self.interrupt_code.is_some() {
                            break;
                        }
                    }

                    if self.interrupt_code.is_none() {
                        // 3. customized tick handlers
                        let ctx_ptr = ContextPtr::from(cx.gc_ref());
                        for f in ctx_ptr.tick_handlers.iter() {
                            if f(cx) {
                                had_progress = true;
                            }

                            // Interrupt detected — stop now
                            if self.interrupt_code.is_some() {
                                break;
                            }
                        }

                        // Oneshot jobs may also be queued by polling handlers; keep ticking if any remain.
                        if !cx.oneshot_jobs.is_empty() {
                            had_progress = true;
                        }
                    }

                    // Collect the earliest deadline any polling job reported
                    // this round (jobs ran above; take clears the cell).
                    if let Some(d) = cx.poll_hint.take() {
                        hint = Some(match hint {
                            Some(h) => h.min(d),
                            None => d,
                        });
                    }
                }
            });

            // Skip remaining contexts if interrupted
            if self.interrupt_code.is_some() {
                break;
            }
        }

        // ES §9.5: any exception left behind by a job is a bug in debug builds,
        // and must be isolated (cleared) in release builds.
        debug_assert_eq!(
            self.cur_exception,
            Exception::No,
            "[task bug] a job or tick handler left exception behind: {:?}",
            self.cur_exception
        );
        if !matches!(self.cur_exception, Exception::No) {
            log::warn!("[task leaked an exception] {:?}", self.cur_exception);
            self.cur_exception = Exception::No;
        }

        // Interrupt check — independent from exception.
        if self.interrupt_code.is_some() {
            return TickStatus::Idle;
        }

        // The tick is the fallback safepoint for a due threshold (the batched
        // allocation check normally promotes it to `gc_req` first).
        if self.gc_should_collect() || self.gc_heap().should_gc() {
            self.gc_collect_dispatch();
        }

        // Process FinalizationRegistry cleanups collected during GC
        #[cfg(feature = "builtin_weakref")]
        self.process_finrec_cleanups();

        // Automatic JIT poll: this is the event-loop safe point (after the
        // per-context job scopes closed, after the collection above), so the
        // queue keeps draining during long `eval_wait` / host tick loops. A
        // no-op without a JIT, with `auto_poll` off, while a native activation
        // is still on the stack, or when nothing is queued.
        #[cfg(feature = "jit")]
        crate::jit::poll_if_queued(self);

        // Progress takes priority: if any real work was produced this round,
        // advance immediately (a co-existing `Again` job is already re-queued
        // and will be polled next round). Only when there is no real progress
        // but a polling job is still pending do we report `Parked`, carrying
        // the earliest reported re-poll deadline so the driver can suspend.
        if had_progress {
            TickStatus::Progress
        } else if had_blocked {
            TickStatus::Park(hint)
        } else {
            TickStatus::Idle
        }
    }
}

#[cfg(test)]
mod tests {

    use crate::{
        JSValue, Runtime, ScopedContext, TickStatus,
        builtins::promise::{Promise, PromiseKeepAlive, PromiseState},
        eval::{EvalFlags, EvalName, EvalType},
    };

    /// Drive the event loop until it stops (no more jobs to run).
    fn drain(rt: &mut Runtime) {
        while matches!(rt.tick(), TickStatus::Progress) {}
    }

    /// 回归：`commit` 后立刻 drop 全部外部强引用、job 尚未轮询时，已提交的值必须仍可取到。
    ///
    /// job 持有强 `Arc`，轮询用 `strong_count == 1` 判断提交者消失；
    /// 数据保活与提交者存活检测不再耦合在同一个 `Weak` 上。
    #[test]
    fn result_slot_commit_then_drop_is_not_lost() -> Result<(), i32> {
        let mut rt = Runtime::create()?;
        let mut ctx = rt.create_context(ScopedContext::ECMA_CONTEXT_SETUP)?;

        let promise = ctx.with_root_scope(|mut cx| {
            let (p, slot) = Promise::create_with_result_slot(
                &mut cx,
                PromiseKeepAlive::Always,
                Vec::new(),
                |_, v: i32| Ok(JSValue::from(v)),
            )?;
            // 复现竞态：commit 后立刻 drop，job 尚未开始轮询。
            slot.commit(42).unwrap();
            drop(slot);
            Ok::<Promise, i32>(p)
        })?;

        drain(&mut rt);

        assert_eq!(promise.state(), PromiseState::Fulfilled);
        assert_eq!(promise.result(), JSValue::from(42));
        Ok(())
    }

    /// 回归：全部提交者 drop 且未 commit 时，job 确定性 settle 而非永久挂住。
    ///
    /// debug 构建走 `debug_assert` 立刻炸（开发期安全网）；release 构建以 internal error 拒绝。
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "dropped without commit")]
    fn result_slot_drop_without_commit_detected() {
        let mut rt = Runtime::create().unwrap();
        let mut ctx = rt
            .create_context(ScopedContext::ECMA_CONTEXT_SETUP)
            .unwrap();

        let _ = ctx.with_root_scope(|mut cx| {
            let (p, slot) = Promise::create_with_result_slot(
                &mut cx,
                PromiseKeepAlive::Always,
                Vec::new(),
                |_, v: i32| Ok(JSValue::from(v)),
            )
            .unwrap();
            drop(slot);
            p
        });

        drain(&mut rt);
    }

    /// release 构建：不 commit 直接 drop → promise 以 internal error 拒绝，事件循环正常退出。
    #[cfg(not(debug_assertions))]
    #[test]
    fn result_slot_drop_without_commit_rejects() -> Result<(), i32> {
        let mut rt = Runtime::create()?;
        let mut ctx = rt.create_context(ScopedContext::ECMA_CONTEXT_SETUP)?;

        let promise = ctx.with_root_scope(|mut cx| {
            let (p, slot) = Promise::create_with_result_slot(
                &mut cx,
                PromiseKeepAlive::Always,
                Vec::new(),
                |_, v: i32| Ok(JSValue::from(v)),
            )?;
            drop(slot);
            Ok::<Promise, i32>(p)
        })?;

        drain(&mut rt);

        assert_eq!(promise.state(), PromiseState::Rejected);
        Ok(())
    }

    /// Task 341: a job that returns Again and sets a poll hint must be woken by
    /// the deadline waker (no external wake), so the loop makes progress.
    #[test]
    fn poll_hint_deadline_wakes_blocked_job() -> Result<(), i32> {
        use crate::microtask::JobState;
        use std::sync::{
            Arc,
            atomic::{AtomicU32, Ordering},
        };

        let mut rt = Runtime::create()?;
        let wake = rt.wake_handle();
        // Deadline waker simulates the host timer: wake the loop when the deadline is due.
        (*rt).set_deadline_waker(Arc::new(move |_at| {
            wake.wake();
        }));
        let mut ctx = rt.create_context(ScopedContext::ECMA_CONTEXT_SETUP)?;

        let hits = Arc::new(AtomicU32::new(0));
        ctx.with_root_scope(|mut cx| {
            let hits = Arc::clone(&hits);
            cx.queue_job(
                move |cx| {
                    let n = hits.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // Ask to be polled again after 5ms, then park (no external wake).
                        cx.set_poll_hint(
                            std::time::Instant::now() + std::time::Duration::from_millis(5),
                        );
                        Ok(JobState::Block)
                    } else {
                        Ok(JobState::Done)
                    }
                },
                Vec::<JSValue>::new(),
            );
        });

        let st1 = rt.tick();
        assert!(
            matches!(st1, TickStatus::Park(Some(_))),
            "expected Park(Some), got {:?}",
            st1
        );
        // deadline_waker already called wake(); next tick should run the job again.
        let st2 = rt.tick();
        assert!(
            matches!(st2, TickStatus::Progress | TickStatus::Idle),
            "expected Progress/Idle, got {:?}",
            st2
        );
        assert!(
            hits.load(Ordering::SeqCst) >= 2,
            "job should have been polled again after deadline"
        );
        Ok(())
    }

    /// 回归：`Atomics.waitAsync` 的 pending 计数是 per-runtime 的。
    ///
    /// 旧实现用进程级 `WAIT_ASYNC_COUNT`:A runtime 挂起的 waitAsync 会让
    /// B runtime 的 tick handler 读到共享计数而持续返回 Progress（跨 runtime
    /// 事件循环忙轮询）。现在每个 runtime 只看到自己的计数;而等待表本身保持
    /// 进程级——B 里的 `Atomics.notify` 仍能唤醒 A 注册的 waiter（跨 agent
    /// SAB 同步语义，配套 test262 的 agent 测试)。
    #[cfg(feature = "builtin_atomic")]
    #[test]
    fn wait_async_pending_is_per_runtime() -> Result<(), i32> {
        use std::sync::{Arc, RwLock};

        use crate::builtins::array_buffer::ArrayBuffer;

        let mut rt_a = Runtime::create()?;
        let mut ctx_a = rt_a.create_context(ScopedContext::ECMA_CONTEXT_SETUP)?;
        let mut rt_b = Runtime::create()?;
        let mut ctx_b = rt_b.create_context(ScopedContext::ECMA_CONTEXT_SETUP)?;

        // Host pattern: keep polling while this runtime has an unsettled wait.
        ctx_a.with_root_scope(|mut cx| {
            cx.add_tick_handler(|cx| cx.rt().has_pending_wait_async());
        });

        // One shared backing Arc → both runtimes expose the "same" SAB bytes.
        let shared: Arc<RwLock<Box<[u8]>>> = Arc::new(RwLock::new(vec![0u8; 4].into_boxed_slice()));
        ctx_a.with_root_scope(|mut cx| {
            let sab = ArrayBuffer::from_shared(&mut cx, shared.clone())?;
            cx.global_obj()
                .set_property_str(&mut cx, "__sab", sab.into())?;
            Ok::<(), i32>(())
        })?;
        ctx_b.with_root_scope(|mut cx| {
            let sab = ArrayBuffer::from_shared(&mut cx, shared)?;
            cx.global_obj()
                .set_property_str(&mut cx, "__sab", sab.into())?;
            Ok::<(), i32>(())
        })?;

        // timeout = +Infinity → only `notify` can wake it.
        ctx_a.eval(
            b"Atomics.waitAsync(new Int32Array(__sab), 0, 0, Infinity)",
            &EvalName::Name("a.js".into()),
            EvalType::Global,
            EvalFlags::empty(),
        )?;

        // Registered on A only — B must not see it.
        assert!(rt_a.has_pending_wait_async());
        assert!(!rt_b.has_pending_wait_async());

        // B's loop stays idle; A's keeps polling while its waiter is pending.
        assert_eq!(rt_b.tick(), TickStatus::Idle);
        assert_eq!(rt_a.tick(), TickStatus::Progress);

        // Cross-runtime notify: B wakes A's waiter (registry is process-global).
        let woken = ctx_b.eval(
            b"Atomics.notify(new Int32Array(__sab), 0)",
            &EvalName::Name("b.js".into()),
            EvalType::Global,
            EvalFlags::empty(),
        )?;
        assert_eq!(woken.as_int(), Some(1), "B's notify wakes A's waiter");

        // The worker eventually settles the wait and drops the per-runtime count.
        for _ in 0..500 {
            if !rt_a.has_pending_wait_async() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
            rt_a.tick();
        }
        assert!(
            !rt_a.has_pending_wait_async(),
            "waitAsync waiter settled after cross-runtime notify"
        );
        drain(&mut rt_a);
        assert_eq!(rt_a.tick(), TickStatus::Idle);
        // Still no noise on B.
        assert_eq!(rt_b.tick(), TickStatus::Idle);
        Ok(())
    }

    /// 回归：interleaved tick 下 A 的 job/异常不会泄漏到 B，B 事件循环保持空闲。
    #[test]
    fn interleaved_tick_jobs_stay_in_own_runtime() -> Result<(), i32> {
        let mut rt_a = Runtime::create()?;
        let mut ctx_a = rt_a.create_context(ScopedContext::ECMA_CONTEXT_SETUP)?;
        let mut rt_b = Runtime::create()?;
        let mut ctx_b = rt_b.create_context(ScopedContext::ECMA_CONTEXT_SETUP)?;

        // A queues a multi-step chain plus a job that throws mid-chain.
        ctx_a.eval(
            br#"Promise.resolve(1)
                .then(v => { globalThis.__marker = "a-worked"; return v + 1; })
                .then(v => { throw new Error("boom"); })
                .then(() => 0);"#,
            &EvalName::Name("a.js".into()),
            EvalType::Global,
            EvalFlags::empty(),
        )?;

        // Interleave: B is polled between every A tick and must stay idle,
        // never observing A's jobs or the exception A's loop swallows.
        for _ in 0..50 {
            assert_eq!(
                rt_b.tick(),
                TickStatus::Idle,
                "B must stay idle while A's jobs run"
            );
            rt_a.tick();
        }
        drain(&mut rt_a);

        let marker_a = ctx_a.eval(
            b"globalThis.__marker === 'a-worked'",
            &EvalName::Name("a.js".into()),
            EvalType::Global,
            EvalFlags::empty(),
        )?;
        assert_eq!(marker_a, JSValue::from(true), "A's chain ran inside A");
        let marker_b = ctx_b.eval(
            b"globalThis.__marker",
            &EvalName::Name("b.js".into()),
            EvalType::Global,
            EvalFlags::empty(),
        )?;
        assert_eq!(marker_b, JSValue::UNDEFINED, "A's side effects stay in A");
        assert_eq!(rt_b.tick(), TickStatus::Idle);
        Ok(())
    }

    /// 回归：FR cleanup 在两次 GC 之间只由 `finrec_pending_cleanups` 持有。
    ///
    /// 第一次 GC 把 target 回收、把 (callback, held_value) 排进 pending；tick
    /// 尚未排空时再触发一次 GC，这两个值必须被根扫描保住，否则排队项会拿着
    /// 已释放节点进入下一轮 tick。
    #[cfg(feature = "builtin_weakref")]
    #[test]
    fn finrec_pending_values_survive_gc_before_tick() -> Result<(), i32> {
        let mut rt = Runtime::create()?;
        let mut ctx = rt.create_context(ScopedContext::ECMA_CONTEXT_SETUP)?;

        ctx.eval(
            br#"
                globalThis.__got = 0;
                globalThis.__fr = new FinalizationRegistry(v => { globalThis.__got = v.marker; });
                (() => { const target = {}; __fr.register(target, { marker: 42 }); })();
            "#,
            &EvalName::Name("finrec.js".into()),
            EvalType::Global,
            EvalFlags::empty(),
        )?;

        rt.gc_collect();
        assert_eq!(
            rt.finrec_pending_cleanups.len(),
            1,
            "target collected and cleanup queued"
        );

        // GC again before the queue is drained: the queued callback/held value
        // are the only owners in this window.
        rt.gc_collect();
        rt.process_finrec_cleanups();
        drain(&mut rt);

        let got = ctx.eval(
            b"globalThis.__got",
            &EvalName::Name("finrec.js".into()),
            EvalType::Global,
            EvalFlags::empty(),
        )?;
        assert_eq!(got, JSValue::from(42), "held value survives the extra GC");
        Ok(())
    }
}
