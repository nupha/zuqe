# Promise and Rust Future Bridge

> For Rust host code. This page shows how to create, settle, and wait for JS
> Promises from the host. It focuses on what host code can do and what effects
> to expect (not engine internals).

```rust
use zuqe::builtins::promise::Promise;
```

## 1. Observe a Promise

`Promise` is the Rust handle for a JS Promise value. You can convert a
`JSValue` to `Promise` with `TryFrom<JSValue>`.

- `state()` returns `Pending`, `Fulfilled`, or `Rejected`.
- `result()` returns the fulfilled value or rejection reason.

`state()` / `result()` are intended for host-side tests and diagnostics, not as
JS-facing APIs.

## 2. Create and settle a Promise directly

Use `Promise::create(ctx)` when host code wants to settle a Promise later.

- `create` returns a pending `Promise` plus two JS functions: `[resolve, reject]`.
- `resolve(ctx, value)` fulfills the Promise with `value`.
- `reject(ctx, value)` rejects the Promise with `value`.
- `then(ctx, on_fulfilled, on_rejected)` attaches reactions and returns the
  new Promise object produced by `then`.

```rust
let (mut promise, _resolving) = Promise::create(ctx)?;
promise.resolve(ctx, JSValue::from(42));
```

## 3. Drive a Promise from host work

Pick the constructor that matches where the work runs and how the result
arrives.

### 3.1 Poll on the JS thread: `create_with_job`

`Promise::create_with_job(ctx, keep_alive, roots, job)` creates a Promise driven
by a polling job that runs on the JS thread during the event loop.

`roots` are JS values the job closure captured as raw handles (a callback it
will call, say); the engine keeps them marked for as long as the job lives.
Pass `Vec::new()` when the job captures none.

`keep_alive` controls liveness while the job is waiting (`Ok(None)`):
`PromiseKeepAlive::Always` keeps the loop alive; `PromiseKeepAlive::WhileObserved`
keeps it alive only while the Promise is observed (`await` / `.then()`).

The job reports its outcome either as `Option<JSValue>` or, when it must hand
back a rejection value it already holds, as an explicit `PromisePoll`:

- `Ok(Some(value))` — fulfill the Promise with `value` and finish the job.
- `Ok(None)` — no result yet; keep the job registered and poll again later.
- `Ok(PromisePoll::Reject(value))` — reject the Promise with `value`. The reject
  value travels as a value, not as a thrown exception, so it survives being
  produced on one tick and delivered on the next.
- `Err(code)` — fail the job; the Promise is rejected with the pending exception
  (the job should have set one on `ctx`).

That rejection is guaranteed for every constructor built on this plumbing
(`create_with_job`, `create_with_channel`, `create_with_receiver`,
`create_with_result_slot`): a still-pending Promise is settled by the shared
job wrapper, so a `?` on a failure path can never leave the caller waiting
forever. If the job already settled the Promise, the extra rejection is a
no-op.

For a job **not** built on that plumbing (`queue_job` / `queue_oneshot_job`
directly), the rule is on you: the event loop drops a job that returns `Err`
and never re-queues it. Settle whatever the job owns before returning, and do
not let `?` escape a job that has a Promise attached — a rejected settle is
still a settle, but an escaped `Err` strands it. Debug builds assert on this.

If the job is waiting for a _time_ (not an external event), report the next
deadline with `ScopedContext::set_poll_hint(at)` and make sure the host
installed a deadline waker; see [Event Loop, Park, and Deadlines](event-loop.md).
Also re-check your own deadline on every poll (wakes can be early/spurious).

### 3.2 Single-write slot (default)

`PromiseResultSlot` is the simple, general way to settle a Promise once. Use it
by default unless you have a specific reason to use a channel/receiver.

- `Promise::create_with_result_slot(ctx, keep_alive, roots, convert)` creates the slot (bound to the current runtime) together with the Promise, and returns `(promise, slot)`. `convert` runs on the JS thread and turns the value into a `JSResult`; `roots` are extra GC roots kept reachable while the job waits.
- `slot.commit(value)` submits the result (`Ok(())` on success, `Err(value)` if a value was already committed). This can be called from another thread.
- `slot.is_empty()` reports whether no value has been committed yet.
- `slot.try_take()` takes the committed value, for code that drives the slot itself.
- `slot.clone()` shares the same slot so multiple producers can hold it.

`keep_alive` controls whether the waiting Promise keeps the event loop alive when not observed (`await` / `.then()`): `PromiseKeepAlive::Always` or `PromiseKeepAlive::WhileObserved` (see [3.4](#34-keep-the-loop-alive-only-while-observed)).

Effects / rules:

- When a value is committed (including from another thread), the waiting event loop wakes up promptly.
- The slot accepts one value. A second commit returns `Err(value)`.
- If all committers drop without committing, the waiting job ends (no hang, no leak). In debug builds it prints a warning to stderr.

```rust
use zuqe::builtins::promise::PromiseKeepAlive;

let (promise, slot) = Promise::create_with_result_slot(
    ctx,
    PromiseKeepAlive::Always,
    Vec::new(),
    |cx, data: u32| Ok(zuqe::JSValue::from(data as i32)),
)?;

std::thread::spawn(move || {
    let _ = slot.commit(42u32);
});
// JS: const n = await promise;
```

### 3.3 When you already have a channel / receiver

Requires the `crossbeam_channel` feature. Without it, the channel-based Promise constructors and `WakeSender`/`WakeReceiver` are not available.

For code that must build in both modes, use
[`create_with_result_slot`](#32-single-write-slot-default).

Use channels when you already have a `WakeReceiver` / channel-shaped producer,
or when a channel sender API is the natural fit.

- `create_with_channel(ctx, keep_alive, convert)` creates `(promise, sender)`. Send the result through `sender`.
- `create_with_receiver(ctx, rx, keep_alive, convert)` does the same when you already have a receiver.
- `keep_alive` controls whether the waiting Promise keeps the event loop alive when not observed (`await` / `.then()`): `PromiseKeepAlive::Always` or `PromiseKeepAlive::WhileObserved` (see [3.4](#34-keep-the-loop-alive-only-while-observed)).
- `convert` runs once on the JS thread and turns the received Rust value into a `JSResult`; that result fulfills or rejects the Promise.
- Sending/dropping the wake-capable sender wakes a parked event loop so the Promise is observed promptly.
- If the channel disconnects before a value arrives, the Promise is rejected with an internal error.

Channel helpers:

- `ctx.make_channel(n)` creates a bounded wake-capable channel.
- `ctx.make_local_channel()` creates an unbounded wake-capable channel (`D` does not need to be `Send`).
- `WakeSender` / `WakeReceiver` are zuqe types at the crate root. Raw channel items (`Sender`, `Receiver`, `TryRecvError`, `TrySendError`, `SendError`, `bounded`, `unbounded`, `select!`) are available under `zuqe::channel`.

```rust
use zuqe::builtins::promise::PromiseKeepAlive;

let (promise, tx) = Promise::create_with_channel(
    ctx,
    PromiseKeepAlive::Always,
    |cx, res: Result<Vec<u8>, String>| match res {
        Ok(_bytes) => Ok(JSValue::from(cx.create_base_object()?)),
        Err(e) => {
            cx.throw_internal_error(&e);
            Err(-1)
        }
    },
)?;

std::thread::spawn(move || {
    let _ = tx.send(do_blocking_io());
});
// JS: const data = await host.readFile(...);
```

### 3.4 Keep the loop alive only while observed

`PromiseKeepAlive` controls liveness for the Promise constructors:

- `PromiseKeepAlive::Always` — keep the event loop alive while waiting, even if no one observes the Promise.
- `PromiseKeepAlive::WhileObserved` — keep the event loop alive only while the Promise is observed (`await` / `.then()`); if unobserved, allow idle exit.

Use `WhileObserved` for fire-and-forget work that must not block process exit, but should still complete when someone awaits it.

```rust
use zuqe::builtins::promise::PromiseKeepAlive;

let (promise, slot) = Promise::create_with_result_slot(
    ctx,
    PromiseKeepAlive::WhileObserved,
    Vec::new(),
    |cx, data: ()| Ok(zuqe::JSValue::UNDEFINED),
)?;
```

## 4. Bridge with Rust Future

### 4.1 Await a JS Promise from Rust: `into_future`

`Promise::into_future(ctx)` turns a JS Promise into a Rust future
(`Future<Output = Result<JSValue, JSValue>>`): `Ok(value)` on fulfill,
`Err(reason)` on rejection.

```rust
let val = scope.eval(
    code,
    &EvalName::Name("<test>".into()),
    EvalType::Global,
    EvalFlags::empty(),
)?;
if let Ok(p) = Promise::try_from(val) {
    let fut = p.into_future(scope)?;
    let result = fut.await?; // Result<JSValue, JSValue>
}
```

### 4.2 Expose callback-style completion as a Promise: `create_from_future`

`Promise::create_from_future(ctx, register)` takes a registration closure, not a
Rust `Future`. The closure receives a `notify` callback:

- `notify(Ok(value))` fulfills the Promise.
- `notify(Err(reason))` rejects the Promise.

The result settles on a later tick inside the normal Zuqe job/tick system.
`notify` is not `Send` — call it on the JS thread (or from same-thread polling
logic), not from another thread. For cross-thread results, use
`create_with_channel` or `create_with_result_slot` and build the `JSValue`
inside `convert`.

```rust
let promise = Promise::create_from_future(ctx, |notify| {
    notify(Ok(JSValue::from(42)));
})?;
```

## 5. Drive the event loop

- Default `async_support`: `ctx.eval_wait(...).await` runs the entry and drives
  the loop while observing the top-level Promise. At low level, drive with
  `tokio::join!(rt.run_async(), promise_future)`.
- Without `async_support`: `eval_wait` blocks until the loop is idle.
- `Runtime::run_async()` advances the event loop until no work remains.
- Do not pass `&mut Runtime` to `eval_wait`. The Context belongs to one Runtime
  and uses it internally.

## 6. JS-side Promise

The standard `Promise` constructor and methods are available: `Promise.resolve`,
`reject`, `all`, `allSettled`, `any`, `race`, `try`, `withResolvers`, and
instance `then` / `catch` / `finally`. Host code usually returns a Rust-created
Promise and JS consumes it with `await`.

## 7. Choosing an API

Promise settle is one-shot, so a single value/result path is enough. Both slot
and channel are **in-process cross-thread** handoff (not cross-process IPC);
the value type must be `Send` when passed across threads.

| Use case                                                                          | API                                                                |
| --------------------------------------------------------------------------------- | ------------------------------------------------------------------ |
| Poll host state on the JS thread                                                  | `create_with_job(ctx, keep_alive, job)`                            |
| One-shot result from another thread (default/simple choice)                       | `create_with_result_slot(ctx, keep_alive, roots, convert)`         |
| Producer is already a `WakeReceiver` / channel-shaped                             | `create_with_receiver` / `create_with_channel` (with `keep_alive`) |
| Unobserved Promise must not keep the process alive (only while `await`/`.then()`) | pass `PromiseKeepAlive::WhileObserved`                             |
| Existing callback-style integration (same-thread `notify`)                        | `create_from_future`                                               |

Rules of thumb:

- **Default: use a slot.** For a one-shot result, `PromiseResultSlot` is the simple, general choice (no `crossbeam_channel` feature, one or many cloned producers, wakes the waiting event loop on commit).
- **Choose liveness explicitly.** Pass `PromiseKeepAlive::Always` to keep the loop alive while waiting; pass `PromiseKeepAlive::WhileObserved` for fire-and-forget work that must not block process exit unless observed.
- **Use channel/receiver only when it fits the producer shape.** Normally this means you already have a `WakeReceiver` / channel-shaped producer to hand to the Promise, or you need a channel sender API.

For one-shot Promise settlement itself, a slot is sufficient; channel is mainly for receiver-shaped integration.

## 8. GC notes

Promises, resolving functions, and JS values captured by `convert` must stay
reachable:

- Use `#[derive(GcTrace)]` for `Promise`/`JSValue` fields in long-lived Rust structs.
- Keep values alive across JS calls per Rule 4 in [GC Safety Rules](gc-safety.md).
- When you write Promise or callback fields in a payload, use a guard slot and
  setter per Rule 5.

For host templates that actually store Promise fields, use the
`def_native_object!` patterns in [Native Classes](native-class.md). Do not
invent a parallel registration style.
