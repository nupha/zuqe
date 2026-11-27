// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

use crate::{
    JS_CLASS_ARRAY_BUFFER, JS_CLASS_DATAVIEW, JS_CLASS_SHARED_ARRAY_BUFFER, JS_CLASS_UINT8C_ARRAY,
    builtins::common::{SPECIES_FIELD, arg_rel_index},
    class::ClassID,
    context::ScopedContext,
    error::{JS_ThrowTypeErrorDetachedArrayBuffer, JSResult},
    function::{CallContext, FieldDef},
    object::{JS_PROP_CONFIGURABLE, JS_SpeciesConstructor},
    utils::unlikely,
    value::JSValue,
};

use super::ArrayBuffer;

/// Get the `ArrayBuffer` payload for `this` with the given `class_id`.
/// Throws TypeError if `this` is not an object of the expected class.
fn get_array_buffer(
    this: JSValue,
    ctx: &mut ScopedContext,
    class_id: ClassID,
) -> Result<ArrayBuffer, i32> {
    this.as_object()
        .filter(|o| o.class_id() == class_id)
        .map(|o| ArrayBuffer(o.gc_ref()))
        .ok_or_else(|| ctx.throw_type_error_invalid_class(class_id))
}

fn js_array_buffer_get_byteLength(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let class_id = cc.magic() as ClassID;
    let ab = get_array_buffer(cc.this(), ctx, class_id)?;
    Ok(JSValue::from(ab.payload().byte_length() as i64))
}

fn js_array_buffer_get_resizable(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let ab = get_array_buffer(cc.this(), ctx, JS_CLASS_ARRAY_BUFFER)?;
    Ok(JSValue::from(ab.payload().is_resizable()))
}

fn js_array_buffer_get_maxByteLength(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let ab = get_array_buffer(cc.this(), ctx, JS_CLASS_ARRAY_BUFFER)?;
    let p = ab.payload();
    // For non-resizable buffers, [[ArrayBufferMaxByteLength]] is the current byte length.
    let len = if p.is_resizable() {
        p.max_byte_length()
    } else {
        p.byte_length()
    };
    Ok(JSValue::from(len as i64))
}

fn js_array_buffer_get_immutable(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let this = cc.this();
    let Some(obj) = this.as_object() else {
        return Err(ctx.throw_type_error("not an object"));
    };
    match obj.class_id() {
        JS_CLASS_ARRAY_BUFFER => Ok(JSValue::from(
            ArrayBuffer(obj.gc_ref()).payload().is_immutable(),
        )),
        JS_CLASS_SHARED_ARRAY_BUFFER => {
            Err(ctx.throw_type_error("SharedArrayBuffer does not have immutable"))
        }
        _ => Err(ctx.throw_type_error_invalid_class(JS_CLASS_ARRAY_BUFFER)),
    }
}

fn js_array_buffer_resize(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let class_id = cc.magic() as ClassID;
    let mut ab = get_array_buffer(cc.this(), ctx, class_id)?;
    if ab.payload().is_immutable() {
        return Err(ctx.throw_type_error("ArrayBuffer is immutable"));
    }
    let new_length = cc.arg(0).to_index(ctx)? as usize;
    ab.resize(ctx, new_length)?;
    Ok(JSValue::UNDEFINED)
}

fn js_array_buffer_detached(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let ab = get_array_buffer(cc.this(), ctx, JS_CLASS_ARRAY_BUFFER)?;
    Ok(JSValue::from(ab.payload().is_detached()))
}

fn js_array_buffer_slice(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let class_id = cc.magic() as ClassID;
    let this = cc.this();

    let ab = get_array_buffer(this, ctx, class_id)?;
    ab.payload().ensure_attached(ctx)?;

    let len = ab.payload().byte_length() as i64;
    let start: i64 = arg_rel_index(ctx, &cc, 0, len, 0)?;
    let end = arg_rel_index(ctx, &cc, 1, len, len)?;

    let new_len = std::cmp::max(end - start, 0);
    let ctor = JS_SpeciesConstructor(ctx, this, JSValue::UNDEFINED)?;

    let new_obj = if ctor.is_undefined() {
        ArrayBuffer::with_capacity_ex(
            ctx,
            JSValue::UNDEFINED,
            class_id == JS_CLASS_SHARED_ARRAY_BUFFER,
            new_len as usize,
            std::ptr::null_mut(),
        )
        .map(|x| x.into())
    } else {
        ctor.call_ctor(ctx, &[JSValue::from(new_len)])
    }?;

    let mut new_ab = get_array_buffer(new_obj, ctx, class_id)?;

    if unlikely(new_obj.is_same(this)) {
        Err(ctx.throw_type_error("cannot use identical ArrayBuffer"))
    } else if unlikely(new_ab.payload().is_detached()) {
        Err(JS_ThrowTypeErrorDetachedArrayBuffer(ctx))
    } else if unlikely(new_ab.payload().is_immutable()) {
        Err(ctx.throw_type_error("ArrayBuffer is immutable"))
    } else if unlikely(new_ab.payload().byte_length() < new_len as usize) {
        Err(ctx.throw_type_error("new ArrayBuffer is too small"))
    } else {
        // must test again because of side effects
        ab.payload().ensure_attached(ctx)?;

        let src_data = ab
            .payload()
            .with_bytes(|src| src[start as usize..(start + new_len) as usize].to_vec());
        new_ab.payload_mut().with_bytes_mut(|dst| {
            dst[..src_data.len()].copy_from_slice(&src_data);
        });

        Ok(new_obj)
    }
}

fn js_array_buffer_transfer(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let this = cc.this();
    let Some(obj) = this.as_object() else {
        return Err(ctx.throw_type_error_invalid_class(JS_CLASS_ARRAY_BUFFER));
    };
    if obj.class_id() == JS_CLASS_SHARED_ARRAY_BUFFER {
        return Err(ctx.throw_type_error("SharedArrayBuffer cannot be transferred"));
    }
    let mut ab = get_array_buffer(this, ctx, JS_CLASS_ARRAY_BUFFER)?;

    let old_len = ab.payload().byte_length();
    let src_resizable = ab.payload().is_resizable();
    let src_max_len = ab.payload().max_byte_length();
    let to_fixed = cc.magic() != 0;

    // ArrayBufferCopyAndDetach reads newLength before checking detached/immutable.
    let new_len = if cc.length() < 1 || cc.arg(0).is_undefined() {
        old_len
    } else {
        cc.arg(0).to_index(ctx)? as usize
    };

    if ab.payload().is_detached() {
        return Err(JS_ThrowTypeErrorDetachedArrayBuffer(ctx));
    }
    if ab.payload().is_immutable() {
        return Err(ctx.throw_type_error("ArrayBuffer is immutable"));
    }

    let copy_len = std::cmp::min(old_len, new_len);

    // Fast path: transferring a plain fixed-length buffer to the same length is
    // a move. The spec copies then detaches the source, so with the source
    // detached the copy is unobservable and sharing the allocation is exact.
    if new_len == old_len && !src_resizable {
        if let Some(bytes) = ab.detatch_take_owned(ctx) {
            let new_ab =
                ArrayBuffer::from_bytes(ctx, JSValue::UNDEFINED, bytes, std::ptr::null_mut())?;
            return Ok(JSValue::from(new_ab));
        }
    }

    let src = if copy_len > 0 {
        ab.payload().bytes()[..copy_len].to_vec()
    } else {
        Vec::new()
    };

    let mut new_ab = if !to_fixed && src_resizable {
        ArrayBuffer::with_capacity_resizable(ctx, JSValue::UNDEFINED, new_len, src_max_len)?
    } else {
        ArrayBuffer::create(ctx, false, new_len)?
    };

    if copy_len > 0 {
        new_ab.payload_mut().with_bytes_mut(|dst| {
            dst[..copy_len].copy_from_slice(&src);
        });
    }

    ab.detatch(ctx);

    Ok(JSValue::from(new_ab))
}

fn js_array_buffer_transfer_to_immutable(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let this = cc.this();
    let Some(obj) = this.as_object() else {
        return Err(ctx.throw_type_error("not an object"));
    };
    if obj.class_id() == JS_CLASS_SHARED_ARRAY_BUFFER {
        return Err(ctx.throw_type_error("SharedArrayBuffer cannot be transferred"));
    }
    let mut ab = get_array_buffer(this, ctx, JS_CLASS_ARRAY_BUFFER)?;

    let old_len = ab.payload().byte_length();
    // Read newLength before verifying detachability/immutability.
    let new_len = if cc.length() < 1 || cc.arg(0).is_undefined() {
        old_len
    } else {
        cc.arg(0).to_index(ctx)? as usize
    };

    if ab.payload().is_detached() {
        return Err(JS_ThrowTypeErrorDetachedArrayBuffer(ctx));
    }
    if ab.payload().is_immutable() {
        return Err(ctx.throw_type_error("ArrayBuffer is immutable"));
    }

    let copy_len = std::cmp::min(old_len, new_len);
    let src = if copy_len > 0 {
        ab.payload().bytes()[..copy_len].to_vec()
    } else {
        Vec::new()
    };

    let mut bytes = vec![0u8; new_len].into_boxed_slice();
    if copy_len > 0 {
        bytes[..copy_len].copy_from_slice(&src);
    }
    let new_ab = ArrayBuffer::from_immutable_bytes(ctx, JSValue::UNDEFINED, bytes)?;

    ab.detatch(ctx);

    Ok(JSValue::from(new_ab))
}

fn js_array_buffer_slice_to_immutable(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let this = cc.this();
    let Some(obj) = this.as_object() else {
        return Err(ctx.throw_type_error("not an object"));
    };
    if obj.class_id() == JS_CLASS_SHARED_ARRAY_BUFFER {
        return Err(ctx.throw_type_error("SharedArrayBuffer cannot be sliced to immutable"));
    }
    let ab = get_array_buffer(this, ctx, JS_CLASS_ARRAY_BUFFER)?;
    if ab.payload().is_detached() {
        return Err(JS_ThrowTypeErrorDetachedArrayBuffer(ctx));
    }

    let len = ab.payload().byte_length() as i64;
    let start: i64 = arg_rel_index(ctx, &cc, 0, len, 0)?;
    let end = arg_rel_index(ctx, &cc, 1, len, len)?;
    let first = start as usize;
    let final_ = end as usize;
    let new_len = std::cmp::max(end - start, 0) as usize;

    // Re-check detach after argument coercion side effects.
    if ab.payload().is_detached() {
        return Err(JS_ThrowTypeErrorDetachedArrayBuffer(ctx));
    }

    let current_len = ab.payload().byte_length();
    if current_len < final_ {
        return Err(ctx.throw_range_error("invalid array buffer length"));
    }

    let src = ab
        .payload()
        .with_bytes(|b| b[first..first + new_len].to_vec());
    let bytes = src.into_boxed_slice();
    let new_ab = ArrayBuffer::from_immutable_bytes(ctx, JSValue::UNDEFINED, bytes)?;
    Ok(JSValue::from(new_ab))
}

pub const js_array_buffer_proto_funcs: &[FieldDef] = &[
    FieldDef::GETSET(
        "byteLength",
        Some(js_array_buffer_get_byteLength),
        None,
        JS_CLASS_ARRAY_BUFFER as i16,
    ),
    FieldDef::GETSET("detached", Some(js_array_buffer_detached), None, 0),
    FieldDef::GETSET("immutable", Some(js_array_buffer_get_immutable), None, 0),
    FieldDef::GETSET(
        "resizable",
        Some(js_array_buffer_get_resizable),
        None,
        JS_CLASS_ARRAY_BUFFER as i16,
    ),
    FieldDef::GETSET(
        "maxByteLength",
        Some(js_array_buffer_get_maxByteLength),
        None,
        JS_CLASS_ARRAY_BUFFER as i16,
    ),
    FieldDef::FUNC(
        "slice",
        2,
        js_array_buffer_slice,
        JS_CLASS_ARRAY_BUFFER as i16,
    ),
    FieldDef::FUNC("sliceToImmutable", 2, js_array_buffer_slice_to_immutable, 0),
    FieldDef::FUNC("transfer", 0, js_array_buffer_transfer, 0),
    FieldDef::FUNC("transferToFixedLength", 0, js_array_buffer_transfer, 1),
    FieldDef::FUNC(
        "transferToImmutable",
        0,
        js_array_buffer_transfer_to_immutable,
        0,
    ),
    FieldDef::FUNC(
        "resize",
        1,
        js_array_buffer_resize,
        JS_CLASS_ARRAY_BUFFER as i16,
    ),
    FieldDef::STR("[Symbol.toStringTag]", "ArrayBuffer", JS_PROP_CONFIGURABLE),
];

pub const js_shared_array_buffer_proto_funcs: &[FieldDef] = &[
    FieldDef::GETSET(
        "byteLength",
        Some(js_array_buffer_get_byteLength),
        None,
        JS_CLASS_SHARED_ARRAY_BUFFER as i16,
    ),
    FieldDef::GETSET(
        "growable",
        Some(js_shared_array_buffer_get_growable),
        None,
        JS_CLASS_SHARED_ARRAY_BUFFER as i16,
    ),
    FieldDef::GETSET(
        "maxByteLength",
        Some(js_shared_array_buffer_get_maxByteLength),
        None,
        JS_CLASS_SHARED_ARRAY_BUFFER as i16,
    ),
    FieldDef::FUNC(
        "grow",
        1,
        js_shared_array_buffer_grow,
        JS_CLASS_SHARED_ARRAY_BUFFER as i16,
    ),
    FieldDef::FUNC(
        "slice",
        2,
        js_array_buffer_slice,
        JS_CLASS_SHARED_ARRAY_BUFFER as i16,
    ),
    FieldDef::STR(
        "[Symbol.toStringTag]",
        "SharedArrayBuffer",
        JS_PROP_CONFIGURABLE,
    ),
];

//
// static methods
//

fn js_array_buffer_isView(_: &mut ScopedContext, cc: CallContext) -> JSResult {
    let b = cc
        .arg(0)
        .as_object()
        .is_some_and(|p| (JS_CLASS_UINT8C_ARRAY..=JS_CLASS_DATAVIEW).contains(&p.class_id()));
    Ok(JSValue::from(b))
}

pub const js_array_buffer_funcs: &[FieldDef] = &[
    FieldDef::FUNC("isView", 1, js_array_buffer_isView, 0),
    SPECIES_FIELD,
];

fn js_shared_array_buffer_get_growable(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let ab = get_array_buffer(cc.this(), ctx, JS_CLASS_SHARED_ARRAY_BUFFER)?;
    Ok(JSValue::from(ab.payload().is_resizable()))
}

fn js_shared_array_buffer_get_maxByteLength(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let ab = get_array_buffer(cc.this(), ctx, JS_CLASS_SHARED_ARRAY_BUFFER)?;
    let p = ab.payload();
    let len = if p.is_resizable() {
        p.max_byte_length()
    } else {
        p.byte_length()
    };
    Ok(JSValue::from(len as i64))
}

fn js_shared_array_buffer_grow(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let mut ab = get_array_buffer(cc.this(), ctx, JS_CLASS_SHARED_ARRAY_BUFFER)?;
    let new_length = cc.arg(0).to_index(ctx)? as usize;
    ab.grow(ctx, new_length)?;
    Ok(JSValue::UNDEFINED)
}

pub const js_shared_array_buffer_funcs: &[FieldDef] = &[SPECIES_FIELD];
