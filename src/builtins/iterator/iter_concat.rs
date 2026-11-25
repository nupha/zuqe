// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

use std::{cell::Cell, ptr::NonNull};

use gc_lite::{GcHead, GcTrace, GcTraceCtx};

use crate::{
    GcBind,
    class::ClassID,
    context::ScopedContext,
    error::JSResult,
    function::CallContext,
    object::Object,
    value::JSValue,
};

use super::{call_iterator_next, iterator_close, make_iterator_next_result};

/// Payload for `Iterator.concat` — lazily concatenates iterables.
#[derive(Debug)]
pub struct IteratorConcatData {
    pub(crate) values: Vec<(JSValue, JSValue)>,
    pub(crate) index: Cell<usize>,
    pub(crate) iter: Cell<Option<Object>>,
    pub(crate) next: Cell<JSValue>,
    pub(crate) running: Cell<bool>,
    /// The closure generator has completed: it either ran to the end or
    /// completed abruptly. Every later next()/return() yields a done result.
    pub(crate) completed: Cell<bool>,
}

impl GcTrace for IteratorConcatData {
    fn trace(&self, tr: &mut GcTraceCtx) {
        for (obj, method) in &self.values {
            obj.trace(tr);
            method.trace(tr);
        }
        if let Some(o) = self.iter.get() {
            o.trace(tr);
            self.next.get().trace(tr);
        }
    }
}

impl IteratorConcatData {
    /// Store + barrier for the active iterator. `Cell` keeps the
    /// shared-reference call graph working, so the write path is these two
    /// methods rather than a `&mut`. Clearing (`set(None)` / `set(UNDEFINED)`)
    /// needs no barrier — the value simply leaves the traced slot.
    pub(crate) fn set_iter(&self, ctx: &ScopedContext, owner: NonNull<GcHead>, v: Option<Object>) {
        self.iter.set(v);
        v.bind_node(ctx, owner);
    }

    /// See [`set_iter`](Self::set_iter).
    pub(crate) fn set_next(&self, ctx: &ScopedContext, owner: NonNull<GcHead>, v: JSValue) {
        self.next.set(v);
        v.bind_node(ctx, owner);
    }
}

pub(crate) fn js_iterator_concat_class_init(
    ctx: &mut ScopedContext,
    class_id: ClassID,
) -> Result<(), i32> {
    // Concat results are built with %IteratorHelperPrototype% (ES §27.1.1):
    // they share next/return and the @@toStringTag with the helper results, so
    // the helper accessors dispatch on the payload.
    let helper_proto = ctx
        .class_proto(crate::JS_CLASS_ITERATOR_HELPER)
        .ok_or_else(|| ctx.throw_internal_error("IteratorHelper proto not initialized"))?;
    ctx.set_class_proto(class_id, helper_proto);
    Ok(())
}

pub(crate) fn js_iterator_concat_next(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let this = cc.this();
    let this_obj = this
        .as_object()
        .ok_or_else(|| ctx.throw_type_error_not_an_object())?;

    let owner = this_obj.gc_node_ptr();
    let cd = this_obj
        .payload_iterator_concat()
        .ok_or_else(|| ctx.throw_type_error("not an Iterator Concat"))?;

    if cd.running.get() {
        return Err(ctx.throw_type_error("Iterator Concat is already executing"));
    }

    if cd.completed.get() {
        return make_iterator_next_result(ctx, JSValue::UNDEFINED, true);
    }

    cd.running.set(true);

    let result = concat_next_impl(ctx, owner, cd);

    cd.running.set(false);

    if result.is_err() {
        // The closure completed abruptly, which completes it: a later next()
        // yields a done result without stepping the iterator again, the
        // iterables that follow are never opened, and a later return() is not
        // forwarded either.
        cd.completed.set(true);
    }

    result
}

fn concat_next_impl(
    ctx: &mut ScopedContext,
    owner: NonNull<GcHead>,
    cd: &IteratorConcatData,
) -> JSResult {
    let values = &cd.values;
    let mut idx = cd.index.get();

    let result = loop {
        if idx >= values.len() {
            // The closure ran to its end: ReturnCompletion(undefined).
            cd.completed.set(true);
            break make_iterator_next_result(ctx, JSValue::UNDEFINED, true);
        }

        let (ref obj, ref method) = values[idx];

        // Create a new iterator from the current object if none active
        let cur_iter = cd.iter.get();
        if cur_iter.is_none() {
            let iter_val = method.call(ctx, *obj, &[])?;
            let iter_obj = iter_val.ensure_object(ctx)?;
            let next_method = iter_obj.get_property(ctx, crate::atom::Atom::CONST_next)?;
            // The concat helper may already be old while the iterator and its
            // next method it just created are young: the setters record both.
            cd.set_iter(ctx, owner, Some(iter_obj));
            cd.set_next(ctx, owner, next_method);
        }

        let cur_iter_obj = cd.iter.get().unwrap();
        let next_method = cd.next.get();

        // `? IteratorStepValue(...)`: an abrupt completion from stepping is
        // propagated as is, without closing the iterator.
        let (value, done) = call_iterator_next(ctx, cur_iter_obj, next_method)?;

        if !done {
            // Suspended at the Yield: the closure is still running, so it is
            // not completed.
            break make_iterator_next_result(ctx, value, false);
        }

        // Exhausted this iterator, advance to next
        cd.index.set(idx + 1);
        idx = cd.index.get();
        cd.iter.set(None);
        cd.next.set(JSValue::UNDEFINED);
    };

    result
}

pub(crate) fn js_iterator_concat_return(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let this = cc.this();
    let this_obj = this
        .as_object()
        .ok_or_else(|| ctx.throw_type_error_not_an_object())?;

    let cd = this_obj
        .payload_iterator_concat()
        .ok_or_else(|| ctx.throw_type_error("not an Iterator Concat"))?;

    if cd.running.get() {
        return Err(ctx.throw_type_error("Iterator Concat is already executing"));
    }

    if cd.completed.get() {
        return make_iterator_next_result(ctx, JSValue::UNDEFINED, true);
    }

    cd.running.set(true);

    let result = (|| -> JSResult {
        // GeneratorResumeAbrupt with a return completion: the pending Yield
        // completes abruptly, so `Return ? IteratorClose(iteratorRecord,
        // completion)` runs. An iterator that was never stepped has no pending
        // Yield and is not closed.
        if let Some(cur_iter) = cd.iter.get() {
            cd.iter.set(None);
            cd.next.set(JSValue::UNDEFINED);
            cd.index.set(cd.values.len());
            cd.completed.set(true);
            // The closure is completed whether or not the close succeeded.
            iterator_close(ctx, cur_iter)?;
        } else {
            cd.index.set(cd.values.len());
            cd.completed.set(true);
        }

        make_iterator_next_result(ctx, JSValue::UNDEFINED, true)
    })();

    cd.running.set(false);
    result
}
