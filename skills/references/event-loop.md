# Event Loop, Park, and Deadlines

> For Rust host code. This page explains how a polling job tells the engine
> "wake me at time T", how the host turns that into a real timer, and how
> external work wakes a parked loop. It is host-facing guidance; the internal
> driver state is in `docs/loop.md`.

## 1. What problem this solves

The event loop ticks jobs. A polling job that is waiting (a timer, an IO wait,
a channel drain that is not ready yet) must not busy-spin `tick()`. Instead it
reports _when_ it needs to run again and returns "blocked for now". The driver
then **parks** (sleeps) until either that time arrives or some external event
wakes it.

Two sides make this work:

- **Job side (inside the engine):** calls
  `ScopedContext::set_poll_hint(at: Instant)` to report the earliest time it
  should run again, then returns `JobState::Block` (or `JobState::Continue`,
  see below).
- **Host side (outside the engine):** installs a deadline waker with
  `RuntimeImpl::set_deadline_waker(...)` so the engine can ask the host to wake
  the loop at `at`. The host uses its own timer facility (tokio, a GUI runloop,
  a timerfd, ...); the engine spawns no timer threads.

Without a host deadline waker, a parked deadline never fires. In debug builds
the engine warns once: `deadline wake requested but no deadline waker is set`.

## 2. The pieces

| Piece                                    | Where                               | Meaning                                                                                                                                                                                            |
| ---------------------------------------- | ----------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `ScopedContext::set_poll_hint(at)`       | job code                            | "Earliest time this job needs another poll." Accumulates the **minimum** within one tick; consumed by the tick. A wake can be earlier than your hint (or spurious), so always re-check and re-arm. |
| `JobState::Block`                        | `queue_job` return                  | Job is waiting on an external event / deadline. It is re-queued and the loop must stay alive for it.                                                                                               |
| `JobState::Continue`                     | `queue_job` return                  | Job is re-queued, but does **not** keep the loop alive (unobserved / unref'd work).                                                                                                                |
| `JobState::Done`                         | `queue_job` return                  | Job finished; removed from the queue.                                                                                                                                                              |
| `TickStatus::Park(Option<Instant>)`      | tick result                         | No progress this round, but parked work exists. `Some(at)` is the earliest deadline; `None` means "wait for an external wake only".                                                                |
| `RuntimeImpl::set_deadline_waker(waker)` | host setup                          | Injects `Arc<dyn Fn(Instant) + Send + Sync>`. Called by the driver when parking with a deadline.                                                                                                   |
| `WakeHandle` (`wake_handle()`)           | host/producer                       | Clonable handle to wake a parked loop (`wake()`). Cheap no-op when not parked.                                                                                                                     |
| `RuntimeImpl::use_quantum_poll(ms)`      | host setup (`quantum_poll` feature) | Fallback: cap every park at `ms` so a missed wake degrades to periodic polling. `0` (default) = purely event-driven.                                                                               |

Related queue APIs (on `ContextImpl`, reachable via `ScopedContext` deref):

- `queue_job(runnable, gc_trace_nodes)` — polling job, may return `Block`/`Continue`/`Done`.
- `queue_oneshot_job(runnable, gc_trace_nodes)` — runs once, always completes.

### `JobState::Block` vs `JobState::Continue`

Both are re-queued and polled again later. The only difference is **whether this wait keeps the event loop / process alive**:

- **`Block`**: this work is not done and must be waited for. Effect: while it is waiting, the event loop does not exit as idle; it waits for the reported deadline (or an external wake) and runs again when woken. Typical: a ref'd timer, or IO/channel work that is awaited or required by later logic.
- **`Continue`**: keep polling when there is a chance, but this wait must not keep the loop/process alive by itself. Effect: if only such waits remain and there is no other active work, the loop may end normally (the process may exit); if the loop is still running because of other work, this job is still polled and can complete on time. Typical: an unref'd timer, or optional background polling.

Both can be paired with `set_poll_hint`. The hint only means "wake no later than this while the loop is still alive"; it cannot revive a loop that has already ended as idle.

Example (compare `zuqe-whatwg/src/timeout.rs::settle()`):

```rust
// Ref'd timer: must wait for it; do not let the loop exit early.
cx.set_poll_hint(deadline);
return Ok(JobState::Block);

// Unref'd timer: fire on time while the loop is alive, but allow exit if it is the only wait left.
cx.set_poll_hint(deadline);
return Ok(JobState::Continue);

// Waiting for a required external result (woken by wake_handle()/channel):
return Ok(JobState::Block);

// Optional background polling, nothing depends on it:
return Ok(JobState::Continue);
```

## 5. Multiple deadlines: min-wins, so always re-arm

`set_poll_hint` accumulates the **minimum (earliest)** deadline within one tick.
If several jobs call it in the same round, the driver sees only the earliest;
later hints do not override it. The hint is consumed by that tick — the next
tick starts fresh.

This means a wake is **not** "my deadline fired":

- The loop may wake at someone else's earlier deadline, then re-run _all_
  re-queued polling jobs.
- The loop may also wake earlier for other reasons: an external `wake()`, a
  signal-pipe wake, or (with `quantum_poll`) the quantum cap.
- `DeadlineWaker` is only required to wake at-or-after `at`, not exactly at `at`.

**Required pattern:** every polling job must be self-checking and must re-arm
its own hint on every round it is not ready.

```rust
ctx.queue_job(
    move |cx: &mut ScopedContext| {
        let now = std::time::Instant::now();
        if now < my_deadline {
            // Not mine yet (or a spurious/earlier wake). Re-arm MY deadline.
            cx.set_poll_hint(my_deadline);
            return Ok(JobState::Block); // or Continue, per liveness intent
        }
        // Ready: do the work.
        do_work(cx)?;
        Ok(JobState::Done)
    },
    (),
);
```

Why this composes: each blocked job re-arms its own deadline every round it
runs, so the global minimum reported to the driver is always the true earliest
deadline among currently-waiting jobs. A job whose hint was "shadowed" by an
earlier one this round simply runs on that earlier wake, sees it is not due,
and re-arms — so it is considered again on the next round. No job needs to know
about other jobs' hints.

Practical rules:

- Do not assume "I set a hint earlier, so the next wake is mine". Hints are
  per-tick and min-reduced.
- Do not skip `set_poll_hint` because "I already set it last time". Set it
  every time you return `Block`/`Continue` for a timed wait.
- Check readiness by your own clock/state (`Instant::now() >= deadline`,
  channel readable, etc.), not by the fact that you were polled.
- If the deadline is already due, do the work now; don't park.

## 6. Waking for non-timer work

Deadlines cover "wake me at time T". For "wake me when data arrives" use a wake
handle:

```rust
use zuqe::ScopedContext;

fn spawn_worker(ctx: &mut ScopedContext) {
    let wake = ctx.wake_handle(); // clonable, per-runtime

    std::thread::spawn(move || {
        // ... produce work / push into a channel or slot ...
        wake.wake(); // ask the parked loop to tick again
    });
}
```

`WakeHandle` also exposes `wake_from_signal()` / `signal_write_fd()` /
`signal_read_fd()` for POSIX signal integration (async-signal-safe self-pipe
path; see `WakeHandle` docs).

When using channels, prefer `ScopedContext::make_channel` /
`make_local_channel` (feature `crossbeam_channel`): the returned sender wakes
the loop automatically on send/drop, so producers cannot forget to wake.

## 7. `run_async` / `eval_wait` and parking

- With `async_support` (default), `Runtime::run_async()` is the async driver.
  When a tick returns `TickStatus::Park(hint)` it parks the task and hands the
  deadline to the installed deadline waker; a `wake()` makes it poll again.
- `Context::eval_wait(...).await` drives the same loop and also observes the
  entry Promise.
- Without `async_support`, the sync driver parks the calling thread on a
  condvar with the deadline timeout (so a deadline can wake it without a host
  timer thread), but external wake sources still need to call `wake()`.

## 8. Pitfalls

- **No deadline waker (async host) => timers hang.** Symptom: `setTimeout` /
  timer-based APIs never fire, loop stays parked. Fix: call
  `rt.set_deadline_waker(...)` during host setup (before running scripts).
- **Forgot `set_poll_hint` on a timed `Block` => sleeps forever (until some
  other wake).** The driver sees `Park(None)` and waits only for an external
  wake.
- **Assumed the wake was "my" deadline.** Hints are min-reduced per tick and
  wakes can be early/spurious (other deadlines, external `wake()`, quantum).
  Always re-check your own deadline/state; if not ready, set your hint again
  and return `Block`/`Continue`.
- **Long-running JS blocks the deadline.** `set_poll_hint` is only consumed
  when a tick returns to the driver; it cannot preempt bytecode already
  running. A tight JS loop, heavy synchronous computation, or a long
  synchronous native job on the JS thread keeps control from returning to
  `tick()`/park, so the deadline (even if the host wakes on time) is observed
  late. With no preempt hook installed there is no forced yield; a
  preempt hook (`set_preempt(fuel, handler)`, `fuel==0` disables) can
  enforce a budget at VM safepoints but only by cooperatively preempting/aborting
  the run, not suspending-and-resuming. For timer-sensitive hosts, keep JS work
  chunked and yield back to the loop (split into jobs/timers/microtasks). Do not
  confuse this with runtime termination interrupt (`Runtime::interrupt` /
  `take_interrupt`) or with park wake (`wake_handle` / `deadline_waker`).
- **Returned `Continue` for work that must keep the process alive.** The loop
  may go idle and the host may exit while the work is still pending. Use
  `Block` for ref'd/required waits; use `Continue` for unref'd/optional waits.
- **Did heavy work inside the deadline waker.** The waker runs on the JS thread
  at park time. Only schedule a wake; do not block.
- **Assumed the engine spawns a timer thread.** It does not. The host owns
  timing.
- **Captured a strong `Runtime` handle inside a queued job.** That forms a
  cycle (job → runtime → heap → job) and leaks the runtime. Capture weakly, or
  capture only a `WakeHandle` / plain data.
- **Captured GC handles in a polling job without tracing them.** Pass them as
  `gc_trace_nodes` (the second argument to `queue_job`) so the GC can see them.
  For no GC captures, pass `()`.
- **Used `wake_from_signal()` like a normal wake.** It is async-signal-safe and
  only writes a byte to the self-pipe; the host must watch `signal_read_fd()`
  and forward a normal `wake()`. Normal producer code should call `wake()`.

## 9. Quick checklist

- [ ] Async host installs `set_deadline_waker` before running scripts that use timers.
- [ ] The waker only schedules a wake (no blocking, no JS calls).
- [ ] Every timed polling job calls `set_poll_hint(deadline)` when it returns `Block`/`Continue`.
- [ ] Every timed polling job re-checks its own deadline/state on each run and re-arms its hint; it never assumes a wake was "mine" (min-wins per tick, wakes may be early/spurious).
- [ ] `Block` vs `Continue` matches liveness intent (ref'd keeps alive; unref'd does not).
- [ ] External producers wake the loop (`wake_handle().wake()` or a wake-capable channel).
- [ ] Jobs do not capture strong runtime handles; GC captures are traced.
