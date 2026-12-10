// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

use std::{cell::Cell, process::ExitCode};

use zuqe::{
    CallContext, EvalFlags, EvalName, EvalType, Exception, FieldDef, JS_PROP_ENUMERABLE, JSResult,
    JSValue, ScopedContext,
};

use crate::{
    class_file::{JSFile, js_file_puts},
    mod_os::OS_PENDING_SIGNALS,
};

fn js_std_open(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let filename = cc.arg(0).to_string(ctx)?;
    let mode = if cc.length() > 1 {
        cc.arg(1).to_string(ctx)?.encode_utf8(false).to_string()
    } else {
        "r".to_string()
    };

    let mut opts = std::fs::OpenOptions::new();

    match mode.as_str() {
        "r" | "rb" | "rrr" | "" => {
            opts.read(true);
        }
        "w" | "wb" => {
            opts.write(true).truncate(true).create(true);
        }
        "a" | "ab" => {
            opts.write(true).append(true).create(true);
        }
        "r+" | "r+b" | "rb+" => {
            opts.read(true).write(true).create(true);
        }
        "w+" | "w+b" | "wb+" => {
            opts.read(true).write(true).truncate(true).create(true);
        }
        "a+" | "a+b" | "ab+" => {
            opts.read(true).write(true).append(true).create(true);
        }
        "rw" => {
            opts.read(true).write(true).create(true);
        }
        _ => {
            return Err(ctx.throw_type_error("invalid file mode"));
        }
    }

    let mut err_obj = cc.arg(2);
    let mut errno = 0;

    let fh = match opts.open(filename.encode_utf8(false).as_ref()) {
        Ok(fh) => Some(fh),
        Err(e) => {
            println!("[ERR] {e}");
            errno = e.raw_os_error().unwrap();
            None
        }
    };

    if !err_obj.is_undefined() {
        err_obj.set_property_str(ctx, "errno", JSValue::from(errno))?;
    }

    if let Some(fh) = fh {
        JSFile::create_file_instance(ctx, fh).map(JSValue::from)
    } else {
        Ok(JSValue::NULL)
    }
}

fn js_evalScript(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let mut backtrace_barrier = false;
    let mut is_async = false;

    if cc.length() >= 2 {
        let options_obj = cc.arg(1);

        is_async = options_obj.get_property_str(ctx, "async")?.to_bool()?;
        backtrace_barrier = options_obj
            .get_property_str(ctx, "backtrace_barrier")?
            .to_bool()?;
    }

    let str = cc.arg(0).to_string(ctx)?;

    thread_local! {
        static EVAL_SCRIPT_RECURSE: Cell<u32> = const { Cell::new(0) };
    }

    let lev = EVAL_SCRIPT_RECURSE.with(|s| {
        let n = s.get();
        s.set(n + 1);
        n + 1
    });

    if lev == 1 {
        // install preempt hook (cooperative safepoint check, not OS interrupt)
        ctx.rt_mut().set_preempt(10000, |_| {
            let s = OS_PENDING_SIGNALS.get();
            (s >> libc::SIGINT) & 1 != 0 // preempt if SIGINT pending
        });
    }

    let mut flags = EvalFlags::empty();
    if backtrace_barrier {
        flags |= EvalFlags::BACKTRACE_BARRIER;
    }
    if is_async {
        flags |= EvalFlags::COMPILE_TO_ASYNC;
    }

    let ret = ctx.with_new_scope(|cx| {
        cx.eval(
            str.encode_utf8_bytes(true).as_ref(),
            &EvalName::Name("<evalScript>".into()),
            EvalType::Global,
            flags,
        )
    });

    let lev = EVAL_SCRIPT_RECURSE.with(|s| {
        let n = s.get();
        s.set(n - 1);
        n - 1
    });
    if lev == 0 {
        // remove the preempt hook
        ctx.rt_mut().unset_preempt();

        OS_PENDING_SIGNALS.with(|s| {
            let n = s.get() & !(1_u64 << libc::SIGINT);
            s.set(n);
        });

        if ret.is_err() {
            // convert the uncatchable "interrupted" error into a normal error
            // so that it can be caught by the REPL
            if let Exception::Error(v) = ctx.rt().exception() {
                Exception::set_uncatchable(v, false);
            }
        }
    }

    ret
}

fn js_gc(ctx: &mut ScopedContext, _: CallContext) -> JSResult {
    ctx.rt_mut().gc_request();
    Ok(JSValue::UNDEFINED)
}

/// Request a minor collection (a no-op without `gc_generations`).
fn js_gc_minor(ctx: &mut ScopedContext, _: CallContext) -> JSResult {
    ctx.rt_mut().gc_minor_request();
    Ok(JSValue::UNDEFINED)
}

/// Set the promotion generation count (0 = disable minors, 1 or 2 = survive
/// that many minors before promotion; a no-op without `gc_generations`).
fn js_gc_promote(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let x = cc.arg(0).to_number(ctx)?.to_i32();
    if !(0..=2).contains(&x) {
        return Err(ctx.throw_range_error("gcPromote expects 0, 1 or 2"));
    }
    ctx.rt_mut().gc_set_promote_after(x as u8);
    Ok(JSValue::UNDEFINED)
}

/// Live bytes accounted by the GC heap (diagnostics/regression tests).
fn js_gc_memory(ctx: &mut ScopedContext, _: CallContext) -> JSResult {
    Ok(JSValue::from(ctx.rt().gc_memory_used() as f64))
}

/// Snapshot of the GC counters (diagnostics/baseline scripts).
fn js_gc_stats(ctx: &mut ScopedContext, _: CallContext) -> JSResult {
    let (minor_count, major_count, minor_freed, major_freed, _time_ns) = {
        let rt = ctx.rt();
        (
            rt.gc_minor_count(),
            rt.gc_major_count(),
            rt.gc_minor_freed(),
            rt.gc_major_freed(),
            #[cfg(debug_assertions)]
            rt.gc_time_ns(),
            #[cfg(not(debug_assertions))]
            0,
        )
    };
    let mut o = ctx.create_base_object()?;
    o.set_property_str(ctx, "minorCount", JSValue::from(minor_count as f64))?;
    o.set_property_str(ctx, "majorCount", JSValue::from(major_count as f64))?;
    o.set_property_str(ctx, "minorFreed", JSValue::from(minor_freed as f64))?;
    o.set_property_str(ctx, "majorFreed", JSValue::from(major_freed as f64))?;
    o.set_property_str(
        ctx,
        "generations",
        JSValue::from(cfg!(feature = "gc_generations")),
    )?;
    #[cfg(debug_assertions)]
    o.set_property_str(ctx, "timeNs", JSValue::from(_time_ns as f64))?;

    Ok(o.into())
}

fn std_exit(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let n = cc.arg(0).to_number(ctx)?.to_i32();
    ctx.rt_mut().interrupt(ExitCode::from(n as u8));
    Ok(JSValue::UNDEFINED)
}

const MOD_STD_ENTRIES: &[FieldDef] = &[
    FieldDef::FUNC("open", 2, js_std_open, 0),
    FieldDef::FUNC("puts", 1, js_file_puts, 0), // stdout
    FieldDef::FUNC("evalScript", 1, js_evalScript, 0),
    FieldDef::FUNC("gc", 0, js_gc, 0),
    FieldDef::FUNC("gcMinor", 0, js_gc_minor, 0),
    FieldDef::FUNC("gcPromote", 1, js_gc_promote, 0),
    FieldDef::FUNC("gcMemory", 0, js_gc_memory, 0),
    FieldDef::FUNC("gcStats", 0, js_gc_stats, 0),
    FieldDef::FUNC("exit", 1, std_exit, 0),
    FieldDef::LAZY_VALUE(
        "in",
        |cx| {
            let obj = JSFile::create_stdin_instance(cx)?;
            Ok(JSValue::from(obj))
        },
        JS_PROP_ENUMERABLE,
    ),
    FieldDef::LAZY_VALUE(
        "out",
        |cx| {
            let obj = JSFile::create_stdout_instance(cx)?;
            Ok(JSValue::from(obj))
        },
        JS_PROP_ENUMERABLE,
    ),
    FieldDef::LAZY_VALUE(
        "err",
        |cx| {
            let obj = JSFile::create_stderr_instance(cx)?;
            Ok(JSValue::from(obj))
        },
        JS_PROP_ENUMERABLE,
    ),
];

pub fn init_mod_std(ctx: &mut ScopedContext) -> Result<(), i32> {
    ctx.create_module("std", MOD_STD_ENTRIES)?;
    Ok(())
}
