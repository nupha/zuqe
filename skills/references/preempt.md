# Preempt (cooperative preemption during bytecode execution)

While VM executes bytecode, fuel is consumed periodically at safepoints/backedges; when fuel is exhausted, the slow path invokes a preempt handler to decide whether to preempt the current run. Used for execution budgets, wall-clock deadlines, and periodic yields.

## Concept separation (do not confuse)

- **preempt (this mechanism)**: while JS is executing, a cooperative check/preemption at VM safepoints.
- **runtime termination interrupt**: `rt.interrupt(code)` / `rt.take_interrupt()`. Semantics: terminate the runtime (e.g. `process.exit`), make `run_async` return `Interrupted`. Not preempt.
- **event-loop wake / deadline waker**: `wake_handle.wake()` / `set_deadline_waker(...)`. Wakes a parked/sleeping loop; does not participate in safepoint checks while JS is executing.

Relationship: preempt and waker have no direct relation. Preempt happens at a safepoint while JS is executing; waker happens when the loop is parked. In wall-clock deadline scenarios they can be combined indirectly: the timer sets an atomic marker (and wakes the loop if parked); the preempt handler reads the marker at a safepoint and returns `true`.

## API

```rust
impl RuntimeImpl {
    pub fn set_preempt<F>(&mut self, fuel: u32, handler: F)
    where
        F: Fn(&RuntimeImpl) -> bool + 'static;

    pub fn unset_preempt(&mut self);
}
```

- `fuel`: safepoint budget between two handler checks. `fuel == 0` **disables** preempt (equivalent to unset; no handler installed).
- `handler`: called at a safepoint when fuel is exhausted. Returning `true` requests preemption (the engine aborts the current run at the safepoint); returning `false` continues execution and refills fuel.
- The preempt check is driven automatically by the VM at safepoints/backedges; the host only configures `set_preempt`.
- When a preempt fires, the engine sets a runtime interrupt flag (exit code equals the conventional shell SIGINT value 130; it is only a sentinel, not a semantic check).

## Fuel selection principle

`fuel` is a balance between:

- **Large enough to keep per-opcode cost negligible**: the handler should not be called too often (once per `fuel` safepoints), so per-safepoint cost stays cheap.
- **Small enough to observe deadlines promptly**: the handler must be able to fire in a reasonable time (default `PREEMPT_FUEL_DEFAULT` = 10000), so wall-clock deadlines take effect within a reasonable granularity.

Current default is `PREEMPT_FUEL_DEFAULT = 10000`; choose relative to 10000, tuning larger (fewer handler calls) or smaller (earlier deadline checks).

## Mechanism logic

1. **Enable**: `set_preempt(fuel>0, handler)` stores the handler and fuel.
2. **Fast path**: each safepoint decrements a per-context fuel counter; no handler call while fuel remains.
3. **Slow path**: when the counter is exhausted, refill `fuel` and call the handler.
4. **Decision**: `false` continues; `true` triggers preemption at the safepoint (cooperative, not an OS asynchronous JS interruption).
5. **Disable**: `set_preempt(0, _)` or `unset_preempt()`.

## Handler constraints

- Executed at a VM safepoint: must be lightweight, non-blocking, non-reentrant into JS.
- Only do atomic/plain state reads and simple checks (e.g. is the deadline reached).
- Do not do GC, allocation, lock waits, JS calls, or VM-internal mutation.

## Timer vs counter

- For bytecode-periodic preempt, the main mechanism is the **fuel counter**: pure user mode, cross-platform, no signal-context restrictions; semantics are execution quota.
- Hardware/OS timers suit wall-clock: on timeout they only set an atomic marker/wake; they must not run VM logic in timer/signal callbacks; safepoints still perform the check.
- Do not use an OS interrupt handler directly for VM preempt decisions.
