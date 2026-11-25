// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

use std::{
    cell::{Cell, RefCell},
    ptr::NonNull,
};

use gc_lite::{GcHead, GcTrace, GcTraceCtx};

use crate::{
    GcBind,
    array::Array,
    class::ClassID,
    context::ScopedContext,
    error::JSResult,
    function::{CallContext, FieldDef},
    object::Object,
    value::JSValue,
};

use super::{
    call_iterator_next, close_with_pending_exception, iterator_close, iterator_return,
    js_iterator_proto_Symbol_iterator, make_iterator_next_result,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum JSIteratorHelperKind {
    Drop,
    Filter,
    FlatMap,
    Map,
    Take,
    Chunks,
    Windows,
}

#[derive(Debug)]
pub struct IteratorHelperData {
    pub(crate) obj: Object,
    pub(crate) next: JSValue,
    pub(crate) func: JSValue,
    pub(crate) inner: Cell<JSValue>,
    pub(crate) inner_next: Cell<JSValue>,
    pub(crate) has_inner: Cell<bool>,
    pub(crate) count: Cell<i64>,
    pub(crate) kind: JSIteratorHelperKind,
    pub(crate) executing: Cell<bool>,
    pub(crate) done: Cell<bool>,
    pub(crate) source_closed: Cell<bool>,
    /// Buffer for chunks/windows helpers.
    pub(crate) buffer: RefCell<Vec<JSValue>>,
    /// Extra mode/state: for windows, 0 = only-full, 1 = allow-partial.
    pub(crate) mode: Cell<u8>,
}

impl GcTrace for IteratorHelperData {
    fn trace(&self, tr: &mut GcTraceCtx) {
        self.obj.trace(tr);
        self.next.trace(tr);
        self.func.trace(tr);
        if self.has_inner.get() {
            self.inner.get().trace(tr);
            self.inner_next.get().trace(tr);
        }
        for v in self.buffer.borrow().iter() {
            v.trace(tr);
        }
    }
}

impl IteratorHelperData {
    /// Store + barrier for the flatMap inner iterator. `Cell` keeps the
    /// shared-reference call graph working, so the write path is these two
    /// methods rather than a `&mut`. Clearing (`set(UNDEFINED)`) needs no
    /// barrier — the value simply leaves the traced slot.
    pub(crate) fn set_inner(&self, ctx: &ScopedContext, owner: NonNull<GcHead>, v: JSValue) {
        self.inner.set(v);
        v.bind_node(ctx, owner);
    }

    /// See [`set_inner`](Self::set_inner).
    pub(crate) fn set_inner_next(&self, ctx: &ScopedContext, owner: NonNull<GcHead>, v: JSValue) {
        self.inner_next.set(v);
        v.bind_node(ctx, owner);
    }
}

pub(crate) fn js_iterator_helper_class_init(
    ctx: &mut ScopedContext,
    class_id: ClassID,
) -> Result<(), i32> {
    let iter_proto = ctx.iterator_proto()?;
    ctx.init_class_proto_extends(class_id, Some(iter_proto), js_iterator_helper_proto_funcs)?;
    Ok(())
}

// =========================================================================
// Iterator helper next() / return()
// =========================================================================

fn js_iterator_helper_next(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let is_return = cc.magic() == 1;
    let this_val = cc.this();

    let this_obj = this_val
        .as_object()
        .ok_or_else(|| ctx.throw_type_error_not_an_object())?;

    // Check for IteratorZip payload first (zip results share IteratorHelper proto)
    if this_obj.payload_iterator_zip().is_some() {
        return if is_return {
            super::js_iterator_zip_return(ctx, cc)
        } else {
            super::js_iterator_zip_next(ctx, cc)
        };
    }

    // Iterator.concat results share the same prototype (ES §27.1.1)
    if this_obj.payload_iterator_concat().is_some() {
        return if is_return {
            super::js_iterator_concat_return(ctx, cc)
        } else {
            super::js_iterator_concat_next(ctx, cc)
        };
    }

    let ip = this_obj
        .payload_iterator_helper()
        .ok_or_else(|| ctx.throw_type_error("not an Iterator Helper"))?;

    if ip.executing.get() {
        return Err(ctx.throw_type_error("Iterator Helper is already executing"));
    }

    if ip.done.get() {
        if ip.kind == JSIteratorHelperKind::Take && !ip.source_closed.get() {
            // take limit reached but source not yet closed: close now
            // (this runs for both next() and return() calls)
            ip.source_closed.set(true);
            let close_result = iterator_return(ctx, ip.obj);
            close_result?;
        }
        return make_iterator_next_result(ctx, JSValue::UNDEFINED, true);
    }

    ip.executing.set(true);

    let result = (|| -> JSResult {
        if is_return {
            // GeneratorResumeAbrupt: the body's close step runs once, then the
            // generator is completed. Its result is a fresh done
            // IteratorResult; the argument of return() is not observable.
            if ip.kind == JSIteratorHelperKind::FlatMap && ip.has_inner.get() {
                // For flatMap, also close the inner iterator first
                if let Some(inner_obj) = ip.inner.get().as_object() {
                    let _ = iterator_return(ctx, inner_obj);
                }
            }
            ip.source_closed.set(true);
            ip.done.set(true);
            let close_result = iterator_close(ctx, ip.obj);
            close_result?;
            return make_iterator_next_result(ctx, JSValue::UNDEFINED, true);
        }

        match ip.kind {
            JSIteratorHelperKind::Drop => drop_next(ctx, ip),
            JSIteratorHelperKind::Filter => filter_next(ctx, ip),
            JSIteratorHelperKind::FlatMap => flatmap_next(ctx, this_obj, ip),
            JSIteratorHelperKind::Map => map_next(ctx, ip),
            JSIteratorHelperKind::Take => take_next(ctx, ip),
            JSIteratorHelperKind::Chunks => chunks_next(ctx, ip),
            JSIteratorHelperKind::Windows => windows_next(ctx, ip),
        }
    })();

    ip.executing.set(false);

    if result.is_err() {
        // The body completed abruptly, which completes the generator just like
        // a ReturnCompletion does: a later next() yields a done result without
        // stepping the underlying iterator again, and a later return() is not
        // forwarded to it. Which closes already happened is decided by each
        // path: an abrupt completion from stepping propagates through
        // IfAbruptCompletion without a close, while IfAbruptCloseIterator
        // closes the underlying iterator first.
        ip.done.set(true);
        ip.source_closed.set(true);
    }

    result
}

fn drop_next(ctx: &mut ScopedContext, ip: &IteratorHelperData) -> JSResult {
    let mut count = ip.count.get();
    while count > 0 {
        let (_, done) = call_iterator_next(ctx, ip.obj, ip.next)?;
        if done {
            ip.done.set(true);
            return make_iterator_next_result(ctx, JSValue::UNDEFINED, true);
        }
        count -= 1;
    }
    ip.count.set(count);

    let (value, done) = call_iterator_next(ctx, ip.obj, ip.next)?;
    ip.done.set(done);
    make_iterator_next_result(ctx, value, done)
}

fn filter_next(ctx: &mut ScopedContext, ip: &IteratorHelperData) -> JSResult {
    let mut index = ip.count.get();
    loop {
        let (value, done) = call_iterator_next(ctx, ip.obj, ip.next)?;
        if done {
            ip.done.set(true);
            return make_iterator_next_result(ctx, JSValue::UNDEFINED, true);
        }
        let result = ip
            .func
            .call(ctx, JSValue::UNDEFINED, &[value, JSValue::from(index)]);
        index += 1;
        match result {
            Ok(r) => {
                if r.to_bool().unwrap_or(false) {
                    ip.count.set(index);
                    return make_iterator_next_result(ctx, value, false);
                }
            }
            Err(_) => {
                // Predicate threw: close underlying, preserve original error
                close_with_pending_exception(ctx, ip.obj);
                ip.done.set(true);
                return Err(-1);
            }
        }
    }
}

fn flatmap_next(ctx: &mut ScopedContext, owner: Object, ip: &IteratorHelperData) -> JSResult {
    let mut index = ip.count.get();
    loop {
        if !ip.has_inner.get() {
            let (value, done) = call_iterator_next(ctx, ip.obj, ip.next)?;
            if done {
                ip.done.set(true);
                return make_iterator_next_result(ctx, JSValue::UNDEFINED, true);
            }
            let mapped = ip
                .func
                .call(ctx, JSValue::UNDEFINED, &[value, JSValue::from(index)]);
            index += 1;
            ip.count.set(index);
            let mapped = match mapped {
                Ok(v) => v,
                Err(_) => {
                    close_with_pending_exception(ctx, ip.obj);
                    ip.done.set(true);
                    return Err(-1);
                }
            };

            let inner_obj = mapped
                .as_object()
                .ok_or_else(|| ctx.throw_type_error("flatMap mapper must return an iterable"))?;

            // Get [Symbol.iterator]; fallback to direct .next if null/undefined
            let inner_method =
                inner_obj.get_property(ctx, crate::atom::Atom::CONST_Symbol_iterator)?;
            let (inner_iter_val, inner_next) = if inner_method.is_undefined_or_null() {
                // Fallback: treat object as iterator (has .next directly)
                (
                    mapped,
                    inner_obj.get_property(ctx, crate::atom::Atom::CONST_next)?,
                )
            } else {
                let inner_iter_val = inner_method.call(ctx, mapped, &[])?;
                let inner_iter = inner_iter_val.ensure_object(ctx)?;
                let inner_next = inner_iter.get_property(ctx, crate::atom::Atom::CONST_next)?;
                (inner_iter.into(), inner_next)
            };

            // The helper may already be old; the inner iterator and its next
            // method are young, so the setters record both edges.
            let owner = owner.gc_node_ptr();
            ip.set_inner(ctx, owner, inner_iter_val);
            ip.set_inner_next(ctx, owner, inner_next);
            ip.has_inner.set(true);
        }

        let inner_val = ip.inner.get();
        let inner_next = ip.inner_next.get();

        if let Some(inner_obj) = inner_val.as_object() {
            // IfAbruptCloseIterator: an abrupt completion from stepping the
            // inner iterator closes the *underlying* iterator, never the inner
            // one.
            let stepped = call_iterator_next(ctx, inner_obj, inner_next);
            let (iv, inner_done) = match stepped {
                Ok(v) => v,
                Err(_) => {
                    close_with_pending_exception(ctx, ip.obj);
                    return Err(-1);
                }
            };
            if !inner_done {
                return make_iterator_next_result(ctx, iv, false);
            }
        }

        ip.has_inner.set(false);
        ip.inner.set(JSValue::UNDEFINED);
        ip.inner_next.set(JSValue::UNDEFINED);
    }
}

fn map_next(ctx: &mut ScopedContext, ip: &IteratorHelperData) -> JSResult {
    let mut index = ip.count.get();
    let (value, done) = call_iterator_next(ctx, ip.obj, ip.next)?;
    if done {
        ip.done.set(true);
        return make_iterator_next_result(ctx, JSValue::UNDEFINED, true);
    }
    let result = ip
        .func
        .call(ctx, JSValue::UNDEFINED, &[value, JSValue::from(index)]);
    index += 1;
    ip.count.set(index);
    match result {
        Ok(r) => make_iterator_next_result(ctx, r, false),
        Err(_) => {
            close_with_pending_exception(ctx, ip.obj);
            ip.done.set(true);
            Err(-1)
        }
    }
}

fn take_next(ctx: &mut ScopedContext, ip: &IteratorHelperData) -> JSResult {
    if ip.source_closed.get() {
        return make_iterator_next_result(ctx, JSValue::UNDEFINED, true);
    }

    let count = ip.count.get();
    if count <= 0 {
        // Limit reached: close source, mark as closed so subsequent calls don't retry.
        let close_result = iterator_return(ctx, ip.obj);
        ip.source_closed.set(true);
        ip.done.set(true);
        close_result?;
        return make_iterator_next_result(ctx, JSValue::UNDEFINED, true);
    }
    ip.count.set(count - 1);

    let (value, done) = call_iterator_next(ctx, ip.obj, ip.next)?;
    if done {
        ip.done.set(true);
        ip.source_closed.set(true);
        return make_iterator_next_result(ctx, JSValue::UNDEFINED, true);
    }

    // Next call will close the source if this was the last item
    if ip.count.get() == 0 {
        ip.done.set(true);
    }
    make_iterator_next_result(ctx, value, false)
}

fn chunks_next(ctx: &mut ScopedContext, ip: &IteratorHelperData) -> JSResult {
    let chunk_size = ip.count.get() as usize;
    loop {
        // Need to fill buffer up to chunk_size
        while ip.buffer.borrow().len() < chunk_size {
            let (value, done) = call_iterator_next(ctx, ip.obj, ip.next)?;
            if done {
                ip.source_closed.set(true);
                ip.done.set(true);
                let mut buf = ip.buffer.borrow_mut();
                if buf.is_empty() {
                    return make_iterator_next_result(ctx, JSValue::UNDEFINED, true);
                }
                let out = std::mem::take(&mut *buf);
                drop(buf);
                let arr = Array::from_values(ctx, out)?;
                return make_iterator_next_result(ctx, arr.into(), false);
            }
            ip.buffer.borrow_mut().push(value);
        }

        // buffer has exactly chunk_size elements (or more? shouldn't happen)
        let mut buf = ip.buffer.borrow_mut();
        if buf.len() >= chunk_size {
            let chunk: Vec<JSValue> = buf.drain(0..chunk_size).collect();
            drop(buf);
            let arr = Array::from_values(ctx, chunk)?;
            return make_iterator_next_result(ctx, arr.into(), false);
        }
    }
}

fn windows_next(ctx: &mut ScopedContext, ip: &IteratorHelperData) -> JSResult {
    let window_size = ip.count.get() as usize;
    let allow_partial = ip.mode.get() == 1;

    // If buffer is empty, try to fill initial window
    if ip.buffer.borrow().is_empty() && !ip.source_closed.get() {
        while ip.buffer.borrow().len() < window_size {
            let (value, done) = call_iterator_next(ctx, ip.obj, ip.next)?;
            if done {
                ip.source_closed.set(true);
                ip.done.set(true);
                if allow_partial {
                    let mut buf = ip.buffer.borrow_mut();
                    if !buf.is_empty() && buf.len() < window_size {
                        let out = std::mem::take(&mut *buf);
                        drop(buf);
                        let arr = Array::from_values(ctx, out)?;
                        return make_iterator_next_result(ctx, arr.into(), false);
                    }
                }
                return make_iterator_next_result(ctx, JSValue::UNDEFINED, true);
            }
            ip.buffer.borrow_mut().push(value);
        }
        // initial full window ready
        let snapshot = ip.buffer.borrow().clone();
        let arr = Array::from_values(ctx, snapshot)?;
        // advance window: remove first element, will read next on subsequent call
        ip.buffer.borrow_mut().remove(0);
        return make_iterator_next_result(ctx, arr.into(), false);
    }

    // Subsequent windows: buffer currently has window_size-1 elements (after previous remove)
    if ip.source_closed.get() {
        ip.done.set(true);
        return make_iterator_next_result(ctx, JSValue::UNDEFINED, true);
    }

    // Read one more element to complete next window
    let (value, done) = call_iterator_next(ctx, ip.obj, ip.next)?;
    if done {
        ip.source_closed.set(true);
        ip.done.set(true);
        if allow_partial {
            let mut buf = ip.buffer.borrow_mut();
            if !buf.is_empty() && buf.len() < window_size {
                let out = std::mem::take(&mut *buf);
                drop(buf);
                let arr = Array::from_values(ctx, out)?;
                return make_iterator_next_result(ctx, arr.into(), false);
            }
        }
        // buffer has window_size-1 elements but not enough for full window and no partial allowed
        ip.buffer.borrow_mut().clear();
        return make_iterator_next_result(ctx, JSValue::UNDEFINED, true);
    }

    ip.buffer.borrow_mut().push(value);
    debug_assert!(ip.buffer.borrow().len() == window_size);
    let snapshot = ip.buffer.borrow().clone();
    let arr = Array::from_values(ctx, snapshot)?;
    ip.buffer.borrow_mut().remove(0);
    make_iterator_next_result(ctx, arr.into(), false)
}

// =========================================================================
// Field defs
// =========================================================================

pub(crate) const js_iterator_helper_proto_funcs: &[FieldDef] = &[
    FieldDef::FUNC("next", 0, js_iterator_helper_next, 0),
    FieldDef::FUNC("return", 0, js_iterator_helper_next, 1),
    FieldDef::FUNC("[Symbol.iterator]", 0, js_iterator_proto_Symbol_iterator, 0),
    FieldDef::STR(
        "[Symbol.toStringTag]",
        "Iterator Helper",
        crate::object::JS_PROP_CONFIGURABLE,
    ),
];
