// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

#![allow(non_upper_case_globals)]
#![allow(non_camel_case_types)]
#![allow(non_snake_case)]
#![allow(clippy::missing_safety_doc)]
#![warn(clippy::missing_const_for_fn)]

mod array;
mod atom;
#[cfg(feature = "big_int")]
mod bigint;
mod bytecode;
mod class;
mod config;
mod context;
mod error;
mod eval;
mod function;
mod gc;
#[cfg(feature = "jit")]
pub mod jit;
mod microtask;
mod module;
mod number;
mod object;
mod parse;
#[cfg(feature = "persistent")]
pub mod persistent;
mod runtime;
pub mod string;
mod utils;
mod value;
mod vm_stack;
#[cfg(feature = "zapi")]
pub mod zapi;

pub use {
    array::Array,
    atom::Atom,
    class::{ClassCtorDef, ClassDef, ClassID, HOST_CLASS_DEFS, HostClassDef, NativeObject},
    context::{Context, ContextImpl, ScopeResult, ScopedContext},
    error::{ErrCode, ErrorKind, Exception, ExceptionText, ExitStatus, JSResult},
    eval::{EvalFlags, EvalName, EvalType},
    function::{BoundFunction, Bytecode, CallContext, Callback, FieldDef, IteratorState},
    gc::{GcBind, WriteBarrier, WriteBarrierMap, WriteBarrierVec},
    microtask::*,
    module::{ModuleDef, ModuleNameFilter, path_to_url, url_to_abspath},
    number::IntOrFloat,
    object::{
        JS_GPN_ENUM_ONLY, JS_GPN_STR_OR_INT_MASK, JS_GPN_SYMBOL_MASK, JS_PROP_C_W_E,
        JS_PROP_CONFIGURABLE, JS_PROP_ENUMERABLE, JS_PROP_GETSET, JS_PROP_WRITABLE, Object,
        drop_payload_fn, user_payload_trace,
    },
    runtime::{
        DeadlineWaker, PreemptFn, Runtime, RuntimeImpl, RuntimeUserState, TickStatus, WakeHandle,
    },
    value::JSValue,
};

/// The L2b static GC field audit (see `src/gc/audit.rs`).
pub use gc::audit as gc_audit;

/// Native string handles and streaming views.
///
/// A [`StringRef`] may be flat or a rope. Read it with the `iter_*` views or a
/// rope-aware reader; contiguous access is `StringRef::as_flat()` (checked) or
/// `StringRef::flatten(ctx)` first. See `skills/references/strings.md`.
pub use string::{
    CharCode, FlattenChars, FlattenSlices, FlattenUnits, StringBuf, StringCharIter, StringData,
    StringImpl, StringRef, StringSlice, WindowChars,
};

#[cfg(feature = "jit")]
pub use jit::{Jit, JitConfig, JitConfigBuilder, JitError, JitMetrics, JitTierPolicy};

#[cfg(not(feature = "async_support"))]
pub use runtime::park_all;

#[cfg(feature = "async_support")]
pub use runtime::{JoinEachFuture, RunFuture};

pub(crate) use value::JSValueTag;

mod stdcls {
    include!(concat!(env!("OUT_DIR"), "/std_class_def.rs"));
}
pub use stdcls::*;

pub mod builtins;
pub use builtins::iterator::JSIteratorKindEnum;

//
// channel helpers
//
// The `crossbeam_channel` feature is the single channel implementation. With it
// off, the engine is built without any channel API at all (minimal engine);
// there is deliberately no `std::sync::mpsc` fallback backend, so the channel
// semantics never fork between builds.
//
// The whole `crossbeam_channel` crate is re-exported as `zuqe::channel`, so a
// host can use every channel primitive — the `Sender`/`Receiver` types, their
// error types, `bounded`/`unbounded`, `select!`, `never()`/`after()`, ... —
// without taking its own `crossbeam` dependency and without risking a version
// skew against the one the engine links.
//
// There is deliberately no second, crate-root spelling of these names: channel
// items live under `zuqe::channel` only, so `zuqe::Sender` cannot drift from
// `zuqe::channel::Sender`. `WakeSender`/`WakeReceiver` stay at the root because
// they are zuqe's own types, not re-exports.
#[cfg(feature = "crossbeam_channel")]
pub use crossbeam_channel as channel;

// Internal shorthand for the raw channel items (not re-exported at the root:
// `zuqe::channel::*` is the only public path).
#[cfg(feature = "crossbeam_channel")]
use channel::{Receiver, SendError, Sender, TryRecvError, TrySendError};

/// The receiving half of a channel created via
/// [`ScopedContext::make_channel`] or [`ScopedContext::make_local_channel`].
/// This is a newtype over [`Receiver<D>`] that serves as proof the
/// corresponding sender is a [`WakeSender`] — APIs that need guaranteed wake
/// semantics accept `WakeReceiver` instead of the raw `Receiver`.
#[cfg(feature = "crossbeam_channel")]
pub struct WakeReceiver<D>(Receiver<D>);

#[cfg(feature = "crossbeam_channel")]
impl<D> Clone for WakeReceiver<D> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

#[cfg(feature = "crossbeam_channel")]
impl<D> WakeReceiver<D> {
    #[inline(always)]
    pub(crate) const fn from(rx: Receiver<D>) -> Self {
        Self(rx)
    }

    #[inline(always)]
    pub fn try_recv(&self) -> Result<D, TryRecvError> {
        self.0.try_recv()
    }

    #[inline(always)]
    pub const fn inner(&self) -> &Receiver<D> {
        &self.0
    }
}

/// A channel sender that wakes the parked event loop automatically:
///
/// * every successful [`WakeSender::send`] / [`WakeSender::try_send`] /
///   [`WakeSender::send_async`] wakes the loop that created this sender, so
///   the polling job observes the message on its next round;
/// * dropping the sender (task end / all senders gone → `Disconnected`)
///   wakes the loop too, so the poller can settle deterministically.
///
/// This is the infrastructure-level guarantee behind the "every `Again`
/// waiting point must have a wake source" contract: producers cannot forget
/// to wake, because the sender does it for them. Obtain one via
/// [`crate::ScopedContext::make_channel`] or
/// [`crate::ScopedContext::make_local_channel`].
#[cfg(feature = "crossbeam_channel")]
pub struct WakeSender<D> {
    tx: Sender<D>,
    wake: WakeHandle,
}

#[cfg(feature = "crossbeam_channel")]
impl<D> Clone for WakeSender<D> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            wake: self.wake.clone(),
        }
    }
}

#[cfg(feature = "crossbeam_channel")]
impl<D> WakeSender<D> {
    /// Attach a wake handle to an existing raw sender.
    pub(crate) const fn from(tx: Sender<D>, wake: WakeHandle) -> Self {
        Self { tx, wake }
    }

    /// The underlying raw sender, for paths that must not wake (e.g. a
    /// POSIX signal handler — use `wake_from_signal` there instead).
    pub const fn raw(&self) -> &Sender<D> {
        &self.tx
    }

    pub fn send(&self, value: D) -> Result<(), SendError<D>> {
        let r = self.tx.send(value);
        if r.is_ok() {
            self.wake.wake();
        }
        r
    }

    pub fn try_send(&self, value: D) -> Result<(), TrySendError<D>> {
        let r = self.tx.try_send(value);
        if r.is_ok() {
            self.wake.wake();
        }
        r
    }
}

#[cfg(all(feature = "crossbeam_channel", feature = "async_support"))]
impl<D: Send> WakeSender<D> {
    /// Async send for capacity-limited channels: retries the send from a
    /// task, waking the parked event loop both on success and when channel
    /// capacity frees (the consumer runs on the JS thread).
    pub fn send_async(&self, value: D) -> WakeSendFut<D> {
        WakeSendFut {
            sender: self.clone(),
            value: Some(value),
        }
    }
}

#[cfg(feature = "crossbeam_channel")]
impl<D> Drop for WakeSender<D> {
    fn drop(&mut self) {
        // Sender gone: a `Disconnected` can only be discovered by the next
        // poll — wake the parked loop so it happens now. Cheap no-op when
        // the loop is running or already gone.
        self.wake.wake();
    }
}

/// Future returned by [`WakeSender::send_async`].
#[cfg(all(feature = "crossbeam_channel", feature = "async_support"))]
pub struct WakeSendFut<D> {
    sender: WakeSender<D>,
    value: Option<D>,
}

#[cfg(all(feature = "crossbeam_channel", feature = "async_support"))]
impl<D: Send + Unpin> std::future::Future for WakeSendFut<D> {
    type Output = Result<(), D>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = self.get_mut();
        let value = this.value.take().expect("WakeSendFut polled after Ready");

        match this.sender.try_send(value) {
            // try_send already woke the loop on success.
            Ok(()) => std::task::Poll::Ready(Ok(())),
            Err(channel::TrySendError::Full(v)) => {
                this.value.replace(v);
                // Capacity frees when the JS consumer receives — nudge the
                // event loop, and re-poll this task right after.
                this.sender.wake.wake();
                cx.waker().wake_by_ref();
                std::task::Poll::Pending
            }
            Err(channel::TrySendError::Disconnected(v)) => std::task::Poll::Ready(Err(v)),
        }
    }
}

#[cfg(all(feature = "crossbeam_channel", feature = "async_support"))]
mod async_sender {
    use std::{
        pin::Pin,
        task::{Context as TaskContext, Poll},
    };

    use super::*;

    pub struct PollSender<D>(Sender<D>);

    impl<D> PollSender<D> {
        pub const fn new(sender: Sender<D>) -> Self {
            Self(sender)
        }

        pub fn send_async(&self, value: D) -> SendAsyncFut<D> {
            SendAsyncFut::new(self.0.clone(), value)
        }
    }

    impl<D> From<channel::Sender<D>> for PollSender<D> {
        fn from(sender: channel::Sender<D>) -> Self {
            Self(sender)
        }
    }

    pub struct SendAsyncFut<D> {
        sender: channel::Sender<D>,
        value: Option<D>,
    }

    impl<D> SendAsyncFut<D> {
        pub const fn new(sender: channel::Sender<D>, value: D) -> Self {
            Self {
                sender,
                value: Some(value),
            }
        }
    }

    impl<D: Unpin> Future for SendAsyncFut<D> {
        type Output = Result<(), D>;

        fn poll(self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<Self::Output> {
            let this = self.get_mut();
            let value = this.value.take().expect("PollSender polled after Ready");

            match this.sender.try_send(value) {
                Ok(_) => Poll::Ready(Ok(())),
                Err(channel::TrySendError::Full(v)) => {
                    this.value = Some(v);
                    Poll::Pending
                }
                Err(channel::TrySendError::Disconnected(v)) => Poll::Ready(Err(v)),
            }
        }
    }
}

#[cfg(all(feature = "crossbeam_channel", feature = "async_support"))]
pub use async_sender::*;

pub use paste;
// re-export gc-lite
pub use gc_lite;
// re-export linkme so downstream crates can use `def_native_object!`
// without depending on linkme directly
pub use linkme;
