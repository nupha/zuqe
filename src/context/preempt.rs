// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

use std::process::ExitCode;

use crate::{
    context::ScopedContext,
    runtime::{PreemptFn, RuntimeImpl},
};

/// Exit code for a preempt-driven interrupt. The numeric value matches the
/// conventional shell SIGINT exit code (130); it is only a sentinel, not a
/// semantic check.
const PREEMPT_INTERRUPT_CODE: u8 = 130;

impl RuntimeImpl {
    /// Configure cooperative preempt checks at VM safepoints/backedges.
    ///
    /// - `fuel == 0`: disable preemption checks.
    /// - `fuel > 0`: decrement fuel at safepoints; when exhausted, call
    ///   `handler` at a safepoint. `handler` returns `true` to preempt the
    ///   current run, `false` to continue (fuel is refilled).
    ///
    /// This is cooperative safepoint preemption for bytecode execution. It is
    /// NOT an OS/hardware interrupt handler and NOT runtime termination
    /// (`RuntimeImpl::interrupt` / `take_interrupt`).
    pub fn set_preempt<F: PreemptFn + 'static>(&mut self, fuel: u32, f: F) {
        if fuel == 0 {
            self.unset_preempt();
            return;
        }
        self.preempt_fuel = fuel;
        self.preempt_handler = Some(Box::new(f) as Box<dyn PreemptFn>);
    }

    pub fn unset_preempt(&mut self) {
        self.preempt_handler = None;
        self.preempt_fuel = 0;
    }
}

impl<'c> ScopedContext<'c> {
    /// Poll preempt handler and return true if preemption was triggered.
    /// Bytecode execution should stop when this returns true.
    /// This is a control-flow signal, NOT a JS exception.
    ///
    /// Called at safepoints (back edges, loop helpers, function entry). The
    /// fast path is a single counter decrement: the handler is invoked once per
    /// `preempt_fuel` polls, so a tight loop pays a load + store per check.
    #[inline(always)]
    pub(crate) fn poll_preempt(&mut self) -> bool {
        // No handler installed: the counter is not maintained, so this is one pointer load.
        if self.rt().preempt_handler.is_none() {
            return false;
        }

        let counter = self.preempt_counter.get().saturating_sub(1);
        if counter > 0 {
            self.preempt_counter.set(counter);
            return false;
        }

        // Re-arm before the callback: a callback that does not preempt must
        // not fire on every subsequent poll.
        self.preempt_counter.set(self.rt().preempt_fuel);
        self.poll_preempt_cb()
    }

    /// Call preempt handler. Returns `true` if preemption was requested.
    #[cold]
    #[inline(never)]
    fn poll_preempt_cb(&mut self) -> bool {
        let cb = unsafe { self.rt().preempt_handler.as_ref().unwrap_unchecked() };
        if cb(self.rt()) {
            self.rt_mut()
                .interrupt(ExitCode::from(PREEMPT_INTERRUPT_CODE));
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc};

    use crate::{
        Context, Runtime, ScopedContext,
        eval::{EvalFlags, EvalName, EvalType},
    };

    const PREEMPT_FUEL_DEFAULT: u32 = 10_000;

    fn eval(ctx: &mut Context, src: &str) -> crate::JSResult {
        ctx.eval(
            src.as_bytes(),
            &EvalName::Name("preempt-poll.js".into()),
            EvalType::Global,
            EvalFlags::empty(),
        )
    }

    /// VM-P5: only loop back edges poll. A forward `if`/`else` chain is bounded
    /// within the frame and must not consume the preempt fuel window.
    ///
    /// Every `eval` goes through `do_call_internal`, which polls once on entry
    /// and therefore fires the pre-armed window. What follows is purely the
    /// script's own polling: nothing for forward branches, one per loop
    /// iteration for a back edge.
    #[test]
    fn forward_branches_do_not_poll_but_back_edges_do() {
        let mut rt = Runtime::create().unwrap();
        let mut ctx = rt
            .create_context(ScopedContext::ECMA_CONTEXT_SETUP)
            .unwrap();

        let polls = Rc::new(Cell::new(0u32));
        let seen = polls.clone();
        ctx.rt_mut().set_preempt(PREEMPT_FUEL_DEFAULT, move |_| {
            seen.set(seen.get() + 1);
            false
        });

        // Arm the window: the entry poll fires the handler and re-arms it.
        ctx.preempt_counter.set(1);
        eval(
            &mut ctx,
            "var a = 0; \
             if (true) { a = 1; } else { a = 2; } \
             if (a === 1) { a = 3; } else { a = 4; }",
        )
        .unwrap();
        assert_eq!(polls.get(), 1, "the eval entry must poll exactly once");
        assert_eq!(
            ctx.preempt_counter.get(),
            PREEMPT_FUEL_DEFAULT,
            "forward branches must not consume the preempt fuel window"
        );

        ctx.preempt_counter.set(1);
        eval(&mut ctx, "var s = 0; for (var i = 0; i < 4; i++) s += i;").unwrap();
        assert_eq!(
            polls.get(),
            2,
            "the second eval entry must poll exactly once"
        );
        assert_eq!(
            ctx.preempt_counter.get(),
            PREEMPT_FUEL_DEFAULT - 4,
            "a 4-iteration loop must poll once per back edge"
        );
    }

    /// A handler that requests preemption must stop a running loop; the
    /// callback is delivered from the back edge.
    #[test]
    fn handler_preempts_a_running_loop() {
        let mut rt = Runtime::create().unwrap();
        let mut ctx = rt
            .create_context(ScopedContext::ECMA_CONTEXT_SETUP)
            .unwrap();
        ctx.rt_mut().set_preempt(1, |_| true);

        let res = eval(&mut ctx, "var i = 0; while (i < 1000000) { i++; }");
        assert!(
            ctx.rt_mut().take_interrupt().is_some(),
            "a loop without preemption never stopped"
        );
        assert!(res.is_err(), "a preempted eval must fail");
    }

    #[test]
    fn fuel_zero_disables_preemption() {
        let mut rt = Runtime::create().unwrap();
        let mut ctx = rt
            .create_context(ScopedContext::ECMA_CONTEXT_SETUP)
            .unwrap();
        let polls = Rc::new(Cell::new(0u32));
        let seen = polls.clone();
        ctx.rt_mut().set_preempt(0, move |_| {
            seen.set(seen.get() + 1);
            true
        });
        eval(&mut ctx, "var s = 0; for (var i = 0; i < 10; i++) s += i;").unwrap();
        assert_eq!(polls.get(), 0);
        assert!(ctx.rt_mut().take_interrupt().is_none());
    }
}
