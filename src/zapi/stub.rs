// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2026 John Ray <996351336@qq.com>

use std::{
    borrow::Cow,
    ffi::c_void,
    marker::PhantomData,
    sync::{
        Arc, LazyLock, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};

use gc_lite::{GcTrace, GcTraceCtx};
use zuqe_zapi::ffi::{
    ZQ_ABI_VERSION, ZQ_API_VERSION, ZQ_BUF_ARRAY_BUFFER, ZQ_BUF_DATAVIEW, ZQ_BUF_NONE,
    ZQ_BUF_SHARED_ARRAY_BUFFER, ZQ_BUF_TYPED_ARRAY_BIGINT64, ZQ_BUF_TYPED_ARRAY_BIGUINT64,
    ZQ_BUF_TYPED_ARRAY_FLOAT16, ZQ_BUF_TYPED_ARRAY_FLOAT32, ZQ_BUF_TYPED_ARRAY_FLOAT64,
    ZQ_BUF_TYPED_ARRAY_INT8, ZQ_BUF_TYPED_ARRAY_INT16, ZQ_BUF_TYPED_ARRAY_INT32,
    ZQ_BUF_TYPED_ARRAY_UINT8, ZQ_BUF_TYPED_ARRAY_UINT8C, ZQ_BUF_TYPED_ARRAY_UINT16,
    ZQ_BUF_TYPED_ARRAY_UINT32, ZQ_CONST_VALUE_SLOT_COUNT, ZQ_CONST_VALUE_SLOT_EXCEPTION,
    ZQ_CONST_VALUE_SLOT_FALSE, ZQ_CONST_VALUE_SLOT_INFINITY, ZQ_CONST_VALUE_SLOT_MINUS_INFINITY,
    ZQ_CONST_VALUE_SLOT_NAN, ZQ_CONST_VALUE_SLOT_NULL, ZQ_CONST_VALUE_SLOT_TRUE,
    ZQ_CONST_VALUE_SLOT_UNDEFINED, ZQ_CONST_VALUE_SLOT_ZERO, ZQ_FIELD_BOOL, ZQ_FIELD_FLOAT,
    ZQ_FIELD_FUNC, ZQ_FIELD_GETSET, ZQ_FIELD_INT, ZQ_FIELD_STR, ZQ_FIELD_UNDEFINED, ZQ_MEMBER_BOOL,
    ZQ_MEMBER_FLOAT, ZQ_MEMBER_GETSET, ZQ_MEMBER_INT, ZQ_MEMBER_METHOD, ZQ_MEMBER_STR,
    ZQ_MEMBER_UNDEFINED, ZQ_PROMISE_KEEPALIVE_WHILE_OBSERVED, ZQ_PROP_CONFIGURABLE,
    ZQ_PROP_ENUMERABLE, ZQ_PROP_KIND_ACCESSOR, ZQ_PROP_KIND_DATA, ZQ_PROP_WRITABLE,
    ZQ_VALUE_TYPE_BIGINT, ZQ_VALUE_TYPE_BOOL, ZQ_VALUE_TYPE_EXCEPTION, ZQ_VALUE_TYPE_FUNCTION,
    ZQ_VALUE_TYPE_NULL, ZQ_VALUE_TYPE_NUMBER, ZQ_VALUE_TYPE_OBJECT, ZQ_VALUE_TYPE_STRING,
    ZQ_VALUE_TYPE_SYMBOL, ZQ_VALUE_TYPE_UNDEFINED, ZqApi, ZqBodyFn, ZqCallInfoS, ZqClassDef,
    ZqDropFn, ZqFieldDef, ZqGcTraceCtxS, ZqGcTraceFn, ZqJobRunFn, ZqMemberDef, ZqPromiseConvertFn,
    ZqPromisePollFn, ZqPropertyDescriptorS, ZqRawCtx, ZqRawValue, ZqResultSlotS, ZqRuntime,
    ZqWakeHandleS,
};

/// The oldest extension ABI this host still loads.
///
/// A compatibility policy of *this* engine, not part of the wire contract: an
/// extension states which ABI it was built against, and the host decides how far
/// back it is willing to read.
///
/// `ZqApi` is append-only, so an extension built against an older ABI reads a
/// prefix of the table this host fills and keeps working unchanged. That holds
/// only while the shared structs stay append-only too: ABI 4 removed
/// `ZqClassDef.has_instance`, so an older `ZqClassDef` cannot be read at the
/// same offsets and the window starts at 4.
///
/// This value cannot go below [`zuqe_zapi::ffi::ZQ_ABI_MIN`]: below that the
/// bindings crate no longer describes the layouts, so the host would be claiming
/// to decode memory it has no definition for. The `const` assertions below
/// enforce it at compile time.
pub const ZQ_ABI_MIN: u16 = 4;

/// The oldest extension API tier this host still implements.
///
/// Same reasoning as [`ZQ_ABI_MIN`]. API moves when the extension surface gains
/// something, so raising it here is what stops a newer extension from being
/// loaded against a host that would quietly not implement what it needs.
pub const ZQ_API_MIN: u16 = 1;

// A host may not advertise support for an ABI/API older than the bindings crate
// can describe — it would be decoding layouts it has no definition for.
const _: () = assert!(
    ZQ_ABI_MIN >= zuqe_zapi::ffi::ZQ_ABI_MIN,
    "zuqe ZQ_ABI_MIN is below the oldest ABI zuqe_zapi describes"
);
const _: () = assert!(
    ZQ_API_MIN >= zuqe_zapi::ffi::ZQ_API_MIN,
    "zuqe ZQ_API_MIN is below the oldest API tier zuqe_zapi describes"
);
const _: () = assert!(ZQ_ABI_MIN <= ZQ_ABI_VERSION, "empty zapi ABI window");
const _: () = assert!(ZQ_API_MIN <= ZQ_API_VERSION, "empty zapi API window");

use crate::{
    Array, Atom, ErrorKind, JS_CLASS_BIG_INT64_ARRAY, JS_CLASS_BIG_UINT64_ARRAY,
    JS_CLASS_FLOAT16_ARRAY, JS_CLASS_FLOAT32_ARRAY, JS_CLASS_FLOAT64_ARRAY, JS_CLASS_INT8_ARRAY,
    JS_CLASS_INT16_ARRAY, JS_CLASS_INT32_ARRAY, JS_CLASS_SHARED_ARRAY_BUFFER, JS_CLASS_UINT8_ARRAY,
    JS_CLASS_UINT8C_ARRAY, JS_CLASS_UINT16_ARRAY, JS_CLASS_UINT32_ARRAY, JSValue, JSValueTag,
    ScopedContext,
    atom::AtomKind,
    builtins::promise::PromisePoll,
    class::{ClassDef, ClassID, static_class_count},
    object::{
        ArrayBuffer, DataView, JS_GPN_STR_OR_INT_MASK, JS_GPN_SYMBOL_MASK, JS_PROP_CONFIGURABLE,
        JS_PROP_ENUMERABLE, JS_PROP_GETSET, JS_PROP_THROW, JS_PROP_WRITABLE, PayloadPtr, Promise,
        ThrowPolicy, TypedArray,
    },
};

use super::{
    ZapiGcTracer,
    host::{push_class_fields, register_zapi_body, register_zapi_func_magic},
};

/// Translate FFI `ZQ_PROP_*` flags into engine `JS_PROP_*` flags bit-by-bit.
pub(super) const fn zq_to_js_prop_flags(flags: u32) -> u32 {
    let mut p = 0;
    if flags & ZQ_PROP_CONFIGURABLE != 0 {
        p |= JS_PROP_CONFIGURABLE;
    }
    if flags & ZQ_PROP_WRITABLE != 0 {
        p |= JS_PROP_WRITABLE;
    }
    if flags & ZQ_PROP_ENUMERABLE != 0 {
        p |= JS_PROP_ENUMERABLE;
    }
    p
}

/// Translate engine `JS_PROP_*` attribute bits back into `ZQ_PROP_*`.
const fn js_to_zq_prop_flags(flags: u32) -> u32 {
    let mut p = 0;
    if flags & JS_PROP_CONFIGURABLE != 0 {
        p |= ZQ_PROP_CONFIGURABLE;
    }
    if flags & JS_PROP_WRITABLE != 0 {
        p |= ZQ_PROP_WRITABLE;
    }
    if flags & JS_PROP_ENUMERABLE != 0 {
        p |= ZQ_PROP_ENUMERABLE;
    }
    p
}

/// The exception sentinel handle from the API table.
fn zq_exception() -> ZqRawValue {
    ZQ_API_TABLE.const_values[ZQ_CONST_VALUE_SLOT_EXCEPTION]
}

/// Layout-compatible opaque struct for the FFI environment handle.
unsafe fn ctx_from_env<'a>(env: ZqRawCtx) -> &'a mut ScopedContext<'a> {
    unsafe { &mut *(env as *mut ScopedContext) }
}

unsafe extern "C" fn zapi_new_number(n: f64) -> ZqRawValue {
    JSValue::from(n).0
}

unsafe extern "C" fn zapi_new_string(env: ZqRawCtx, ptr: *const u8, len: usize) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    match ctx.create_string_from_utf8(bytes.to_vec()) {
        Ok(s) => JSValue::make_string(s).0,
        Err(_) => ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION],
    }
}

unsafe extern "C" fn zapi_read_string_utf8(
    env: ZqRawCtx,
    s: ZqRawValue,
    buf: *mut u8,
    buf_len: usize,
    offset: usize,
) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    let Some(sr) = JSValue(s, std::marker::PhantomData).as_string(true) else {
        let _ = ctx.throw_type_error("not a string");
        return -1;
    };

    let total = sr.utf8_len();
    let start = offset.min(total);
    let remaining = total - start;

    // Measure mode: a null `buf` writes nothing and returns the bytes needed
    // from `offset`, so the caller can size its buffer. The length is computed
    // directly, without encoding or allocating.
    if buf.is_null() {
        return remaining as i32;
    }
    let bytes = sr.encode_utf8_bytes(false);
    let n = remaining.min(buf_len);
    if n > 0 {
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr().add(start), buf, n) };
    }
    n as i32
}

unsafe extern "C" fn zapi_new_object(env: ZqRawCtx) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    match ctx.create_base_object() {
        Ok(o) => JSValue::from(o).0,
        Err(_) => ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION],
    }
}

unsafe extern "C" fn zapi_new_array(
    env: ZqRawCtx,
    len: usize,
    elements: *const ZqRawValue,
) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    Array::from_slice(
        ctx,
        if len > 0 {
            unsafe { std::slice::from_raw_parts(elements.cast::<JSValue>(), len) }
        } else {
            &[]
        },
    )
    .map_or(
        ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION],
        |a| JSValue::from(a).0,
    )
}

unsafe extern "C" fn zapi_get_property(
    env: ZqRawCtx,
    target: ZqRawValue,
    key: ZqRawValue,
) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    JSValue(target, std::marker::PhantomData)
        .get_property_value(ctx, JSValue(key, std::marker::PhantomData))
        .map_or(
            ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION],
            |v| v.0,
        )
}

/// returns 1=set, 0=not set, -1=error
unsafe extern "C" fn zapi_set_property(
    env: ZqRawCtx,
    target: ZqRawValue,
    key: ZqRawValue,
    val: ZqRawValue,
) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    JSValue(target, std::marker::PhantomData)
        .set_property_value(
            ctx,
            JSValue(key, std::marker::PhantomData),
            JSValue(val, std::marker::PhantomData),
            ThrowPolicy::Always,
            false,
        )
        .map_or(-1, |b| b as i32)
}

/// 0=false, 1=true, -1=error
unsafe extern "C" fn zapi_has_property(env: ZqRawCtx, obj: ZqRawValue, key: ZqRawValue) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    let Some(o) = JSValue(obj, std::marker::PhantomData).as_object() else {
        return 0;
    };
    let atom = match JSValue(key, std::marker::PhantomData).to_atom(ctx) {
        Ok(a) => a,
        Err(_) => return -1,
    };
    match o.has_property(ctx, atom) {
        Ok(b) => b as i32,
        Err(_) => -1,
    }
}

/// 1=deleted, 0=can't delete, -1=error
unsafe extern "C" fn zapi_delete_property(
    env: ZqRawCtx,
    target: ZqRawValue,
    key: ZqRawValue,
) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    let Ok(atom) = JSValue(key, std::marker::PhantomData).to_atom(ctx) else {
        return -1;
    };
    JSValue(target, std::marker::PhantomData)
        .delete_property(ctx, atom)
        .map_or(-1, |b| b as i32)
}

// ── str-keyed property access ──
//
// These mirror the value-keyed functions above, but take the key as UTF-8
// bytes and resolve it to an interned atom **without allocating a JS string**.
// `prop_str_to_atom` → `Atom::from_str` now takes the allocation-free
// `Atom::lookup_str` fast path for already-interned keys, so repeated access
// with a literal key performs no allocation.

/// Resolve a UTF-8 `(ptr, len)` key to an interned atom, throwing a
/// `TypeError` on invalid input.
fn str_key_atom(ctx: &mut ScopedContext, key: *const u8, key_len: usize) -> Result<Atom, i32> {
    if key_len == 0 {
        return Ok(Atom::CONST_empty_string);
    } else if key.is_null() {
        return Err(ctx.throw_type_error("property key is null"));
    }

    let bytes = unsafe { std::slice::from_raw_parts(key, key_len) };
    let Ok(s) = std::str::from_utf8(bytes) else {
        return Err(ctx.throw_type_error("property key is not valid UTF-8"));
    };
    crate::function::prop_str_to_atom(ctx, s)
}

unsafe extern "C" fn zapi_get_property_str(
    env: ZqRawCtx,
    target: ZqRawValue,
    key: *const u8,
    key_len: usize,
) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    let Ok(atom) = str_key_atom(ctx, key, key_len) else {
        return ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION];
    };

    JSValue(target, std::marker::PhantomData)
        .get_property(ctx, atom)
        .map_or(
            ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION],
            |v| v.0,
        )
}

/// returns 1=set, 0=not set, -1=error
unsafe extern "C" fn zapi_set_property_str(
    env: ZqRawCtx,
    obj: ZqRawValue,
    key: *const u8,
    key_len: usize,
    val: ZqRawValue,
) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    let Ok(atom) = str_key_atom(ctx, key, key_len) else {
        return -1;
    };

    JSValue(obj, std::marker::PhantomData)
        .set_property(ctx, atom, JSValue(val, std::marker::PhantomData))
        .map_or(-1, |b| b as i32)
}

/// 0=false, 1=true, -1=error
unsafe extern "C" fn zapi_has_property_str(
    env: ZqRawCtx,
    obj: ZqRawValue,
    key: *const u8,
    key_len: usize,
) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    let Ok(atom) = str_key_atom(ctx, key, key_len) else {
        return -1;
    };

    JSValue(obj, std::marker::PhantomData)
        .has_property(ctx, atom)
        .map_or(-1, |b| b as i32)
}

/// 1=deleted, 0=can't delete, -1=error
unsafe extern "C" fn zapi_delete_property_str(
    env: ZqRawCtx,
    obj: ZqRawValue,
    key: *const u8,
    key_len: usize,
) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    let Ok(atom) = str_key_atom(ctx, key, key_len) else {
        return -1;
    };

    JSValue(obj, std::marker::PhantomData)
        .delete_property(ctx, atom)
        .map_or(-1, |b| b as i32)
}

unsafe extern "C" fn zapi_get_global_str(
    env: ZqRawCtx,
    name: *const u8,
    name_len: usize,
) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    let Ok(atom) = str_key_atom(ctx, name, name_len) else {
        return ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION];
    };

    ctx.global_obj().get_property(ctx, atom).map_or(
        ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION],
        |v| v.0,
    )
}

/// minus=error, otherwise the length
unsafe extern "C" fn zapi_get_length(env: ZqRawCtx, arr: ZqRawValue) -> i64 {
    let ctx = unsafe { ctx_from_env(env) };
    let v = JSValue(arr, std::marker::PhantomData);
    v.get_length_prop(ctx).unwrap_or(-1)
}

/// Set a property on the global object by UTF-8 name.
/// 1=set, 0=not set, -1=error
unsafe extern "C" fn zapi_set_global_str(
    env: ZqRawCtx,
    name: *const u8,
    name_len: usize,
    val: ZqRawValue,
) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    let Ok(atom) = str_key_atom(ctx, name, name_len) else {
        return -1;
    };

    ctx.global_obj()
        .set_property(ctx, atom, JSValue(val, std::marker::PhantomData))
        .map_or(-1, |b| b as i32)
}

unsafe extern "C" fn zapi_call_function(env: ZqRawCtx, info: *mut ZqCallInfoS) -> ZqRawValue {
    let ctx = unsafe { &mut *(env as *mut ScopedContext) };
    let info = unsafe { &*info };

    let target = crate::JSValue(info.target, std::marker::PhantomData);
    let this = crate::JSValue(info.this, std::marker::PhantomData);
    let args: Vec<crate::JSValue> = if info.argc > 0 {
        unsafe { std::slice::from_raw_parts(info.argv, info.argc) }
            .iter()
            .map(|&r| crate::JSValue(r, std::marker::PhantomData))
            .collect()
    } else {
        Vec::new()
    };

    match target.call(ctx, this, &args) {
        Ok(v) => v.0,
        // quickjs convention: signal the error with the exception sentinel.
        Err(_) => ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION],
    }
}

/// Build a `JSValue` vec from a raw `argv`/`argc` slice and call `f` with
/// `this`. Returns the result or the exception sentinel.
unsafe fn invoke_with_argv(
    ctx: &mut ScopedContext,
    f: JSValue,
    this: JSValue,
    argc: usize,
    argv: *mut ZqRawValue,
) -> ZqRawValue {
    let args: Vec<JSValue> = if argc > 0 {
        unsafe { std::slice::from_raw_parts(argv as *const ZqRawValue, argc) }
            .iter()
            .map(|&r| JSValue(r, std::marker::PhantomData))
            .collect()
    } else {
        Vec::new()
    };

    match f.call(ctx, this, &args) {
        Ok(v) => v.0,
        Err(_) => ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION],
    }
}

unsafe extern "C" fn zapi_invoke(
    env: ZqRawCtx,
    target: ZqRawValue,
    method: ZqRawValue,
    argc: usize,
    argv: *mut ZqRawValue,
) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    let target = JSValue(target, std::marker::PhantomData);
    let method = JSValue(method, std::marker::PhantomData);
    let Ok(f) = target.get_property_value(ctx, method) else {
        return ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION];
    };
    unsafe { invoke_with_argv(ctx, f, target, argc, argv) }
}

unsafe extern "C" fn zapi_invoke_str(
    env: ZqRawCtx,
    target: ZqRawValue,
    method: *const u8,
    method_len: usize,
    argc: usize,
    argv: *mut ZqRawValue,
) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    let Ok(atom) = str_key_atom(ctx, method, method_len) else {
        return ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION];
    };
    let target = JSValue(target, std::marker::PhantomData);
    let Ok(f) = target.get_property(ctx, atom) else {
        return ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION];
    };
    unsafe { invoke_with_argv(ctx, f, target, argc, argv) }
}

fn zapi_gc_trace_bridge(
    payload_opaque: *mut c_void,
    gcx: &mut gc_lite::GcTraceCtx,
    class_id: usize,
) {
    let rt = unsafe { &*(gcx.opaque() as *const crate::RuntimeImpl) };
    // Resolve this class's own ZqClassDef via its ClassID (one entry per class).
    let Some(def_ptr) = rt.zapi_def(class_id as ClassID) else {
        return;
    };
    if def_ptr.is_null() {
        return;
    }
    let def = unsafe { &*def_ptr };
    if let Some(gc_trace) = def.gc_trace {
        let trace_ctx: &mut ZqGcTraceCtxS =
            unsafe { std::mem::transmute::<&mut gc_lite::GcTraceCtx, _>(gcx) };
        unsafe { gc_trace(trace_ctx, payload_opaque) };
    }
}

/// Reconstruct a `ZqFieldDef` slice from its `(*const T, usize)` ABI form.
const fn field_slice(ptr: *const ZqFieldDef, len: usize) -> &'static [ZqFieldDef] {
    if ptr.is_null() {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(ptr, len) }
    }
}

impl crate::RuntimeImpl {
    /// Register a zapi-provided class, minting the class-name atom. Ids grow
    /// from the static class count. The extension's ABI def is stored alongside
    /// the engine-native def for later callback dispatch.
    pub(crate) fn register_class_def(
        &mut self,
        mut class_def: ClassDef,
        zq_def: *const ZqClassDef,
    ) -> Result<ClassID, i32> {
        class_def.name_atom = {
            let a = Atom::root_str(self, class_def.name)?;
            debug_assert!(!a.is_small_int());
            debug_assert!(
                a.is_const() || self.atom_desc_string(a.id()).unwrap().gc_head().is_root(),
                "class name atom should be root gc node"
            );
            a
        };

        let id = static_class_count() + self.zapi_class_defs.len();
        if id >= u16::MAX as usize {
            self.cur_exception = crate::Exception::TooManyClasses;
            return Err(-1);
        }

        self.zapi_class_defs.push(crate::zapi::ZapiClassDef {
            def: class_def,
            zq_def,
        });

        Ok(id as ClassID)
    }

    /// Register a zapi module's runtime-finalize hook for this runtime,
    /// deduped by pointer (a module may be evaluated in several contexts of the
    /// same runtime). Called at module evaluation; invoked once at runtime
    /// teardown.
    pub(crate) fn zapi_register_module_finalizer(
        &mut self,
        f: unsafe extern "C" fn(*mut ZqRuntime),
    ) {
        if !self.zapi_module_finalizers.contains(&f) {
            self.zapi_module_finalizers.push(f);
        }
    }

    /// The extension ABI def registered for a zapi class id, if any.
    fn zapi_def(&self, class_id: ClassID) -> Option<*const ZqClassDef> {
        let base = static_class_count();
        class_id
            .checked_sub(base as ClassID)
            .and_then(|i| self.zapi_class_defs.get(i as usize))
            .map(|c| c.zq_def)
    }

    /// Reverse lookup: the class id registered for an extension ABI def.
    fn zapi_class_id_of(&self, zq_def: *const ZqClassDef) -> Option<ClassID> {
        let base = static_class_count() as ClassID;
        self.zapi_class_defs
            .iter()
            .position(|c| c.zq_def == zq_def)
            .map(|i| base + i as ClassID)
    }
}

/// Constructor trampoline for a class registered by a zapi extension.
///
/// A `#[zq_class]` constructor is a JS-class-style constructor: it expects a
/// fresh instance as `this` and normally returns it. The engine, however,
/// treats every native constructor as a builtin one — it hands the constructor
/// `new_target` as `this` and expects the callback to allocate the instance
/// itself. So the class object is not an instance: allocate one here, from
/// `new_target.prototype`, before invoking the extension. That is what makes
/// `new NativeBase()` yield an instance and lets a script
/// `class Derived extends NativeBase` get a `Derived` instance.
///
/// The class id rides along as the registry's user magic. The instance is
/// created without a native payload: a payload-carrying constructor still
/// creates its own instance through `new_instance` and returns it, and a
/// constructor that returns an object overrides the allocated one per
/// `[[Construct]]`. A body that returns a primitive keeps the instance.
fn zapi_class_ctor_fn(
    ctx: &mut ScopedContext,
    cc: crate::function::CallContext,
) -> crate::JSResult {
    let serial = cc.magic();
    let (body, class_id) = match ctx
        .rt()
        .zapi_body_registry
        .lock()
        .unwrap()
        .get(&serial)
        .copied()
    {
        Some(entry) => entry,
        None => return Err(-1),
    };

    // A native constructor receives `new_target` as `this`; deriving the
    // instance prototype from it gives a subclass its own prototype.
    let new_target = cc.this();
    let instance = match ctx.ordinary_create_from_constructor_payload(
        new_target,
        PayloadPtr::opaque(class_id as ClassID, std::ptr::null_mut()),
    ) {
        Ok(obj) => obj,
        Err(_) => return Err(-1),
    };

    let args: Vec<ZqRawValue> = cc.arguments().iter().map(|v| v.0).collect();
    let mut call_info = ZqCallInfoS {
        target: 0,
        this: JSValue::from(instance).0,
        argv: args.as_ptr(),
        argc: args.len(),
        magic: 0,
        flags: zuqe_zapi::ffi::ZQ_CALL_FLAG_CONSTRUCTOR,
    };

    let env = ctx as *mut ScopedContext as ZqRawCtx;
    let result = unsafe { body(env, &mut call_info as *mut _) };
    if result == ZQ_API_TABLE.const_values[ZQ_CONST_VALUE_SLOT_EXCEPTION] {
        return Err(-1);
    }

    // `[[Construct]]` returns an object a constructor returns, otherwise `this`.
    let value = JSValue(result, PhantomData);
    if value.is_object() {
        Ok(value)
    } else {
        Ok(JSValue::from(instance))
    }
}

/// `ClassDef.call` bridge: run a zapi class's `instance_call` body.
///
/// The engine reaches this path when an instance is invoked as a function
/// (`obj(...)`); instances are not constructors, so `flags` is normally clear.
fn zapi_instance_call_fn(
    ctx: &mut ScopedContext,
    func_obj: JSValue,
    this_val: JSValue,
    args: &[JSValue],
    flags: i32,
) -> crate::JSResult {
    let Some(obj) = func_obj.as_object() else {
        return Err(ctx.throw_type_error("call target is not an object"));
    };
    let class_id = obj.class_id();
    let Some(def_ptr) = ctx.rt().zapi_def(class_id) else {
        return Err(ctx.throw_type_error("not a zapi class"));
    };
    if def_ptr.is_null() {
        return Err(ctx.throw_type_error("not a zapi class"));
    }
    let Some(body) = unsafe { &*def_ptr }.instance_call else {
        return Err(ctx.throw_type_error("instance is not callable"));
    };

    let args_raw: Vec<ZqRawValue> = args.iter().map(|v| v.0).collect();
    let mut info = ZqCallInfoS {
        target: func_obj.0,
        this: this_val.0,
        argv: args_raw.as_ptr(),
        argc: args_raw.len(),
        magic: 0,
        flags,
    };
    let env = ctx as *mut ScopedContext as ZqRawCtx;
    let result = unsafe { body(env, &mut info) };
    if result == ZQ_API_TABLE.const_values[ZQ_CONST_VALUE_SLOT_EXCEPTION] {
        Err(-1)
    } else {
        Ok(JSValue(result, PhantomData))
    }
}

/// The ClassID of the class `parent` names, or `None` for a root class.
///
/// `parent` is a `*const ZqClassDef` pointing at another class's static def in
/// the same dylib. A module may register them in any order — the child may come
/// first, or the parent may only appear from the extension's own init hook —
/// so this reports "not yet" rather than failing, and `link_pending_parents`
/// re-runs once the parent is there.
///
/// A pointer from another dylib, or one the module never registers, stays
/// `None` for good: that class simply has no parent.
fn parent_class_id(ctx: &ScopedContext, parent: *const ZqClassDef) -> Option<ClassID> {
    if parent.is_null() {
        return None;
    }
    let base = static_class_count();
    ctx.rt()
        .zapi_class_defs
        .iter()
        .position(|entry| entry.zq_def == parent)
        .map(|index| (base + index) as ClassID)
}

/// Chain every registered class onto its `extends =` parent that is not already
/// chained, through the one `link_class_extends`.
///
/// A class builds as a root when its parent is not registered yet, so a parent
/// arriving later leaves an unlinked child behind. `zapi_register_class` calls
/// this after each registration; `use_class` inside makes sure the parent is
/// built before anything chains onto it. A class whose parent never arrives
/// stays the root class it was built as.
fn link_pending_parents(ctx: &mut ScopedContext) -> Result<(), i32> {
    let base = static_class_count();
    for index in 0..ctx.rt().zapi_class_defs.len() {
        let id = (base + index) as ClassID;
        let Some(def_ptr) = ctx.rt().zapi_def(id) else {
            continue;
        };
        if def_ptr.is_null() {
            continue;
        }
        let parent = unsafe { &*def_ptr }.parent_class;
        let Some(parent_id) = parent_class_id(ctx, parent) else {
            continue;
        };
        if parent_id == id {
            continue;
        }

        ctx.use_class(parent_id)?;
        let (child_proto, child_ctor) = (ctx.class_proto(id), ctx.class_constructor(id));
        let (parent_proto, parent_ctor) =
            (ctx.class_proto(parent_id), ctx.class_constructor(parent_id));
        let (Some(child_proto), Some(parent_proto)) = (child_proto, parent_proto) else {
            continue;
        };
        ctx.link_class_extends(child_proto, child_ctor, Some(parent_proto), parent_ctor)?;
    }
    Ok(())
}

unsafe extern "C" fn zapi_register_class(env: ZqRawCtx, class_def: *const ZqClassDef) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    let def = unsafe { &*class_def };
    let name_bytes = unsafe { std::ffi::CStr::from_ptr(def.name) };
    let Ok(name) = name_bytes.to_str() else {
        return -1;
    };
    // The name is a literal in the extension's read-only data; the dylib stays
    // mapped for the whole process, so it is already valid for `'static` — no
    // per-runtime copy/leak.
    let leaked: &'static str = unsafe { crate::zapi::ext_str_static(name) };

    fn zapi_class_init(ctx: &mut ScopedContext, class_id: ClassID) -> Result<(), i32> {
        // The prototype and the constructor are built as a root class here — a
        // prototype chained to `Object.prototype`, a constructor on
        // `Function.prototype`. `extends = Base` does not take effect until
        // `link_pending_parents` applies it through the one
        // `link_class_extends`, the same call a builtin and a script's
        // `class ... extends` inherit through; a class whose parent is not
        // registered yet is simply a root class until then.
        let Some(class_def) = ctx.rt().zapi_def(class_id) else {
            return Ok(());
        };
        if class_def.is_null() {
            return Ok(());
        }
        let def = unsafe { &*class_def };
        let object_proto = ctx.class_proto(crate::JS_CLASS_OBJECT);
        let o = ctx.create_instance_with_proto(object_proto, PayloadPtr::none(class_id))?;
        ctx.class_slots[class_id as usize].proto = Some(o);

        // Build the constructor (ClassCtorDef equivalent): a constructor-flagged
        // native function wired to the zapi `call` body, plus static methods.
        let Some(body) = def.call else {
            return Ok(());
        };

        // Register the extension body with the class id as its user magic; the
        // constructor trampoline reads it back to allocate the instance.
        let magic = register_zapi_body(ctx, body, class_id as i32);
        // Instance entries (installed on the prototype) and static entries
        // (installed on the constructor), mirroring zuqe's native classes:
        // proto_entries + ClassCtorDef.entries.
        let mut proto_entries: Vec<crate::FieldDef> = Vec::new();
        let mut static_entries: Vec<crate::FieldDef> = Vec::new();
        push_class_fields(
            ctx,
            &mut proto_entries,
            field_slice(def.proto_entries, def.proto_entries_len),
        )?;
        push_class_fields(
            ctx,
            &mut static_entries,
            field_slice(def.static_entries, def.static_entries_len),
        )?;

        // Every member name the class declares, on either side, has to be
        // distinct before anything is installed: `#[zq_method]` entries and the
        // `prototype_members` table arrive as one slice, and a repeat anywhere
        // would trip the lazy-property assert inside `install_fields`.
        if reject_member_collisions(
            ctx,
            class_id,
            field_slice(def.proto_entries, def.proto_entries_len),
            field_slice(def.static_entries, def.static_entries_len),
        )
        .is_err()
        {
            return Err(-1);
        }

        // Install instance methods/accessors on the prototype.
        let mut proto = ctx.class_proto(class_id).ok_or(-1)?;
        proto.install_fields(ctx, &proto_entries)?;

        ctx.init_class_constructor(
            class_id,
            zapi_class_ctor_fn,
            def.call_arity as i32,
            magic as i16,
            proto,
            &static_entries,
        )?;
        // The constructor lives in `class_slots[class_id].ctor` (GC-traced).
        // `load_extension` publishes it to the module namespace; it is not
        // installed on `globalThis`.
        Ok(())
    }

    let mut cd = crate::class::ClassDef::new_with(leaked, zapi_class_init);

    if def.gc_trace.is_some() {
        cd = cd.on_gc_trace(zapi_gc_trace_bridge);
    }
    if def.finalize.is_some() {
        // Per-class dispatch: the host forwards this object's ClassID, which
        // resolves to its own ZqClassDef (one entry per class).
        cd = cd.on_finalize(|rt, payload_opaque, class_id, _| {
            let Some(def_ptr) = rt.zapi_def(class_id as ClassID) else {
                return;
            };
            if def_ptr.is_null() {
                return;
            }
            let def = unsafe { &*def_ptr };
            if std::env::var_os("ZUQE_ZAPI_DEBUG").is_some() {
                let name = unsafe { std::ffi::CStr::from_ptr(def.name) }
                    .to_string_lossy()
                    .into_owned();
                eprintln!("[zapi] finalize class={name}");
            }
            if let Some(fin) = def.finalize {
                unsafe { fin(std::ptr::null_mut(), payload_opaque) };
            }
        });
    }
    if def.instance_call.is_some() {
        // The engine's `ClassDef.call` is the instance [[Call]] hook; `func_obj`
        // carries the class id the trampoline dispatches on.
        cd = cd.on_call(zapi_instance_call_fn);
    }

    let class_id = match ctx.rt_mut().register_class_def(cd, class_def) {
        Ok(id) => id,
        Err(_) => {
            return -1;
        }
    };

    if ctx.use_class(class_id).is_err() {
        return -1;
    }

    // This registration may be the parent a previously registered class was
    // waiting for.
    if link_pending_parents(ctx).is_err() {
        return -1;
    }

    class_id as i32
}

/// The prototype object of a class `register_class` gave this id to. Lets an
/// extension add members whose names only exist at runtime without allocating a
/// probe instance to ask `Object.getPrototypeOf`.
unsafe extern "C" fn zapi_class_prototype(env: ZqRawCtx, class_id: i32) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    match ctx.class_proto(class_id as ClassID) {
        Some(proto) => JSValue::from(proto).0,
        None => ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION],
    }
}

/// `ZqMemberDef` -> `ZqFieldDef`, so a prototype install reuses the exact
/// path module exports and `#[zq_method]` entries already take.
///
/// Unknown kinds are passed through unchanged so `push_class_fields` reports
/// them the way it reports every other unsupported field kind.
fn member_to_field(m: &ZqMemberDef) -> ZqFieldDef {
    let kind = match m.kind {
        ZQ_MEMBER_METHOD => ZQ_FIELD_FUNC,
        ZQ_MEMBER_GETSET => ZQ_FIELD_GETSET,
        ZQ_MEMBER_STR => ZQ_FIELD_STR,
        ZQ_MEMBER_INT => ZQ_FIELD_INT,
        ZQ_MEMBER_FLOAT => ZQ_FIELD_FLOAT,
        ZQ_MEMBER_BOOL => ZQ_FIELD_BOOL,
        ZQ_MEMBER_UNDEFINED => ZQ_FIELD_UNDEFINED,
        other => other,
    };
    ZqFieldDef {
        name: m.name,
        kind,
        arity: m.arity,
        magic: m.magic,
        prop_flags: m.flags,
        body: m.body,
        get: m.get,
        set: m.set,
        class_def: std::ptr::null(),
        value_fn: None,
        str_val: m.str_val,
        i64_val: m.i64_val,
        f64_val: m.f64_val,
        u8_val: m.u8_val,
    }
}

/// Names a class prototype owns before any member is installed: `bind_ctor_proto`
/// puts `constructor` there right after, and redefining it would be silently
/// dropped by the engine's ordinary redefine path.
const PROTO_RESERVED: &[&str] = &["constructor"];

/// Names a class constructor owns before any static member is installed: every
/// native function has `length` and `name`, and `bind_ctor_proto` adds
/// `prototype` immediately afterwards.
const CTOR_RESERVED: &[&str] = &["length", "name", "prototype"];

/// Refuse a member install that would use a name twice.
///
/// `install_fields` cannot redefine. Its lazy-property branch asserts the object
/// does not already have the name, so a collision aborts the process in a debug
/// build and mis-bookkeeps the shape slot in a release one. The engine's
/// ordinary redefine path does have the right rule — a non-configurable property
/// is refused, a configurable one replaced — but the lazy branch never reaches
/// it. So the collision is caught here instead, where it can be a `TypeError`
/// that names the member and the class.
///
/// A name may appear once and only once: not twice in one batch, not on the
/// prototype and the constructor at the same time, and not on a name either
/// object already owns.
fn reject_member_collisions(
    ctx: &mut ScopedContext,
    class_id: ClassID,
    proto_fields: &[ZqFieldDef],
    static_fields: &[ZqFieldDef],
) -> Result<(), i32> {
    let mut seen: Vec<Atom> = Vec::new();

    let claim = |ctx: &mut ScopedContext,
                 seen: &mut Vec<Atom>,
                 fields: &[ZqFieldDef],
                 reserved: &[&str],
                 what: &str|
     -> Result<(), i32> {
        for f in fields {
            let Some(name) = f.name_str() else {
                continue;
            };
            if reserved.contains(&name) {
                let _ = ctx.throw_type_error(&format!(
                    "'{name}' is reserved on the {what} of class id {class_id}"
                ));
                return Err(-1);
            }
            let atom = crate::function::prop_str_to_atom(ctx, name)?;
            if seen.contains(&atom) {
                let _ = ctx.throw_type_error(&format!(
                    "member '{name}' is declared twice on class id {class_id}"
                ));
                return Err(-1);
            }
            seen.push(atom);
        }
        Ok(())
    };

    claim(ctx, &mut seen, proto_fields, PROTO_RESERVED, "prototype")?;
    // One shared list: a static name must not repeat a prototype name either.
    claim(ctx, &mut seen, static_fields, CTOR_RESERVED, "constructor")
}

/// Refuse a runtime member install whose names the prototype already owns.
///
/// Same reason as [`reject_member_collisions`]; here the prototype already
/// carries whatever `#[zq_method]` and the host installed.
fn reject_install_collisions(
    ctx: &mut ScopedContext,
    class_id: ClassID,
    fields: &[ZqFieldDef],
    existing: &[Atom],
) -> Result<(), i32> {
    let mut seen: Vec<Atom> = Vec::new();
    for f in fields {
        let Some(name) = f.name_str() else {
            continue;
        };
        let atom = crate::function::prop_str_to_atom(ctx, name)?;
        if existing.contains(&atom) || seen.contains(&atom) {
            let _ = ctx.throw_type_error(&format!(
                "prototype member '{name}' on class id {class_id} already exists"
            ));
            return Err(-1);
        }
        seen.push(atom);
    }
    Ok(())
}

/// Install members on a class prototype.
///
/// Every name must be new: a collision is a `TypeError`, not an overwrite. Not
/// atomic — entries before a failing one stay installed and the call reports
/// the error.
unsafe extern "C" fn zapi_class_install_prototype_members(
    env: ZqRawCtx,
    class_id: i32,
    members: *const ZqMemberDef,
    len: usize,
) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    let slice = unsafe { std::slice::from_raw_parts(members, len) };

    // The caller's buffers (name, `str_val`) are owned by the extension and die
    // when this call returns. A name is interned during install, but a string
    // constant becomes a lazy property whose `&'static str` is materialized on
    // first JS access - so its bytes must outlive the call.
    //
    // The copies are kept in `str_owners`: dropped if any check below fails (no
    // leak on the error paths), handed to the runtime - which frees them with
    // the heap - only once the members are actually installed.
    let mut str_owners: Vec<std::ffi::CString> = Vec::new();
    let mut converted: Vec<ZqFieldDef> = Vec::with_capacity(slice.len());
    for m in slice {
        let mut f = member_to_field(m);
        if f.kind == ZQ_FIELD_STR && !f.str_val.is_null() {
            let bytes = unsafe { std::ffi::CStr::from_ptr(f.str_val) }.to_bytes();
            // Cannot fail: the bytes came from a C string, so they hold no NUL.
            let Ok(owned) = std::ffi::CString::new(bytes) else {
                let _ = ctx.throw_internal_error("zapi member string contains a NUL");
                return -1;
            };
            f.str_val = owned.as_ptr();
            str_owners.push(owned);
        }
        converted.push(f);
    }

    let Some(mut proto) = ctx.class_proto(class_id as ClassID) else {
        let _ = ctx.throw_internal_error(&format!("class {class_id} is not registered"));
        return -1;
    };
    let existing = match proto.get_own_property_names(ctx, JS_GPN_STR_OR_INT_MASK) {
        Ok(keys) => keys.iter().map(|k| k.atom).collect::<Vec<_>>(),
        Err(_) => {
            return -1;
        }
    };

    if reject_install_collisions(ctx, class_id as ClassID, &converted, &existing).is_err() {
        return -1;
    }

    let mut fields: Vec<crate::FieldDef> = Vec::new();
    if push_class_fields(ctx, &mut fields, &converted).is_err() {
        return -1;
    }
    match proto.install_fields(ctx, &fields) {
        Ok(()) => {
            // The installed lazy properties now point at these buffers, so the
            // runtime takes ownership and frees them when it drops.
            ctx.rt_mut().zapi_class_strs.extend(str_owners);
            0
        }
        Err(_) => -1,
    }
}

unsafe extern "C" fn zapi_new_instance(
    env: ZqRawCtx,
    class_def: *const ZqClassDef,
    payload: *mut c_void,
) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    let class_id = ctx.rt().zapi_class_id_of(class_def);
    let Some(cid) = class_id else {
        return ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION];
    };
    match ctx.ordinary_create_from_constructor_payload(
        JSValue::UNDEFINED,
        PayloadPtr::opaque(cid, payload),
    ) {
        Ok(obj) => {
            // No ABI write barrier exists: remember the instance so a minor can
            // re-trace its payload (see `RuntimeImpl::zapi_instances`).
            #[cfg(feature = "gc_generations")]
            ctx.rt_mut().zapi_instances.push(obj.downgrade());
            JSValue::from(obj).0
        }
        Err(_) => ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION],
    }
}

unsafe extern "C" fn zapi_get_object_payload(obj: ZqRawValue) -> *mut c_void {
    let val = JSValue(obj, std::marker::PhantomData);
    // Unified payload storage: a class instance's opaque pointer IS the payload
    // pointer, so read it directly. Macro-only (`__private`) API; no class check
    // — the generated accessors know the payload type.
    val.as_object()
        .map_or(std::ptr::null_mut(), |o| o.payload_raw())
}

unsafe extern "C" fn zapi_take_object_payload(obj: ZqRawValue) -> *mut c_void {
    let val = JSValue(obj, std::marker::PhantomData);
    // Detach the payload: ownership of the returned pointer transfers to the
    // caller; the engine will no longer free or trace it. Macro-only
    // (`__private`) API; no class check — the generated accessors know the type.
    match val.as_object() {
        Some(mut o) => o.replace_payload(std::ptr::null_mut()),
        None => std::ptr::null_mut(),
    }
}

unsafe extern "C" fn zapi_gc_mark(gcx: *mut ZqGcTraceCtxS, val: ZqRawValue) -> i32 {
    let gcx: &mut gc_lite::GcTraceCtx =
        unsafe { std::mem::transmute::<&mut ZqGcTraceCtxS, _>(&mut *gcx) };
    let jsval = JSValue(val, std::marker::PhantomData);
    gc_lite::GcTrace::trace(&jsval, gcx);
    0
}

/// Runtime-side adapter: `(gcx, opaque)` → extension `(tc, opaque)`.
fn zapi_gc_trace_adapter(gcx: &mut gc_lite::GcTraceCtx, reg: *mut c_void) {
    let reg = unsafe { &*(reg as *const ZapiGcTracer) };
    let tc: &mut ZqGcTraceCtxS = unsafe { std::mem::transmute(gcx) };
    unsafe { (reg.trace_fn)(tc, reg.opaque) };
}

unsafe extern "C" fn zapi_gc_set_trace_func(
    env: ZqRawCtx,
    trace_fn: Option<ZqGcTraceFn>,
    opaque: *mut c_void,
) -> i32 {
    let Some(cb) = trace_fn else {
        return -1;
    };

    let tracer = Box::new(ZapiGcTracer {
        trace_fn: cb,
        opaque,
    });
    unsafe {
        let rt = (**env.cast::<ScopedContext>()).rt_mut();
        // Box first, then store the pointer: `rt` owns the allocation for its
        // lifetime, so the address is stable across `zapi_gc_trace_regs` growth.
        let ptr = (&*tracer) as *const ZapiGcTracer as *mut c_void;
        rt.zapi_gc_tracers.push(tracer);
        rt.gc_add_trace_callback(zapi_gc_trace_adapter, ptr);
    }

    0
}

/// Take the pending exception and return its raw handle
/// (value_undefined if none). Mirrors ScopedContext::take_exception.
unsafe extern "C" fn zapi_take_exception(env: ZqRawCtx) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    let exc = ctx.take_exception();
    let raw = match exc {
        crate::error::Exception::Error(val) => val.0,
        _ => ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_UNDEFINED],
    };
    debug_assert_ne!(
        raw,
        ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION],
        "take_exception must never return the exception sentinel"
    );
    raw
}

/// Peek the pending exception without consuming it (value_undefined if none).
unsafe extern "C" fn zapi_exception(env: ZqRawCtx) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    let raw = match ctx.rt().exception() {
        crate::error::Exception::Error(val) => val.0,
        _ => ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_UNDEFINED],
    };
    debug_assert_ne!(
        raw,
        ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION],
        "exception() must never return the exception sentinel"
    );
    raw
}

/// Concrete wake handle handed to extensions as an opaque `*mut ZqWakeHandleS`.
/// `WakeHandle` is `Send + Sync` (Arc<ParkState>), so `wake` is safe from any
/// worker thread; it wakes a parked JS event loop immediately.
#[repr(transparent)]
pub struct ZqWakeHandle {
    wake: crate::runtime::WakeHandle,
}

// ── result slot FFI (single source of truth = engine PromiseResultSlot) ──

/// Type-erased payload committed through the FFI slot.
struct ZapiSlotPayload {
    ptr: *mut c_void,
    drop: Option<ZqDropFn>,
}

unsafe impl Send for ZapiSlotPayload {}

impl Drop for ZapiSlotPayload {
    fn drop(&mut self) {
        if let Some(f) = self.drop.take()
            && !self.ptr.is_null()
        {
            unsafe { f(self.ptr) };
            self.ptr = std::ptr::null_mut();
        }
    }
}

impl ZapiSlotPayload {
    /// Hand the raw pointer to the convert callback, which takes ownership.
    /// Disarms the drop hook so it does not free the value a second time.
    fn take_ptr(&mut self) -> *mut c_void {
        self.drop = None;
        let p = self.ptr;
        self.ptr = std::ptr::null_mut();
        p
    }
}

/// Opaque handle wrapping the engine's `PromiseResultSlot<ZapiSlotPayload>`.
#[repr(transparent)]
struct ZapiResultSlotHandle {
    slot: crate::builtins::promise::PromiseResultSlot<ZapiSlotPayload>,
}

const fn zapi_keep_alive(v: i32) -> crate::builtins::promise::PromiseKeepAlive {
    match v {
        ZQ_PROMISE_KEEPALIVE_WHILE_OBSERVED => {
            crate::builtins::promise::PromiseKeepAlive::WhileObserved
        }
        _ => crate::builtins::promise::PromiseKeepAlive::Always,
    }
}

/// New producer handle (incremented refcount).
unsafe extern "C" fn zapi_result_slot_clone(slot: *mut ZqResultSlotS) -> *mut ZqResultSlotS {
    if slot.is_null() {
        return std::ptr::null_mut();
    }
    let h = unsafe { &*(slot as *const ZapiResultSlotHandle) };
    let cloned = Box::new(ZapiResultSlotHandle {
        slot: h.slot.clone(),
    });
    Box::into_raw(cloned) as *mut ZqResultSlotS
}

unsafe extern "C" fn zapi_result_slot_commit(
    slot: *mut ZqResultSlotS,
    payload: *mut c_void,
    drop_payload: Option<ZqDropFn>,
) -> i32 {
    if slot.is_null() {
        // Ownership stays with the caller on failure (see the ABI doc).
        return -1;
    }
    let h = unsafe { &*(slot as *const ZapiResultSlotHandle) };
    match h.slot.commit(ZapiSlotPayload {
        ptr: payload,
        drop: drop_payload,
    }) {
        Ok(()) => 0,
        Err(mut p) => {
            // Already committed: disarm the drop hook so the payload stays the
            // caller's to free, matching the `-1` ownership contract.
            let _ = p.take_ptr();
            -1
        }
    }
}

unsafe extern "C" fn zapi_result_slot_drop(slot: *mut ZqResultSlotS) {
    if !slot.is_null() {
        drop(unsafe { Box::from_raw(slot as *mut ZapiResultSlotHandle) });
    }
}

struct ZapiConvertData {
    convert: ZqPromiseConvertFn,
    drop_convert_data: ZqDropFn,
    data: *mut c_void,
}

impl Drop for ZapiConvertData {
    fn drop(&mut self) {
        unsafe { (self.drop_convert_data)(self.data) };
    }
}

/// Create the Promise and the result slot it settles in one step.
///
/// The slot is bound to this loop and shared by the engine's job (consumer
/// half) and the handle written to `out_slot` (producer half). On failure the
/// out slot stays null and everything, including `convert_data`, is released.
unsafe extern "C" fn zapi_create_promise_with_result_slot(
    env: ZqRawCtx,
    keep_alive: i32,
    convert: ZqPromiseConvertFn,
    drop_convert_data: ZqDropFn,
    convert_data: *mut c_void,
    roots: *const ZqRawValue,
    roots_len: usize,
    out_slot: *mut *mut ZqResultSlotS,
) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    if out_slot.is_null() {
        let _ = ctx.throw_internal_error("result slot out pointer is null");
        unsafe { drop_convert_data(convert_data) };
        return ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION];
    }
    // The caller only ever owns a handle from a successful call.
    unsafe { *out_slot = std::ptr::null_mut() };

    let slot = crate::builtins::promise::PromiseResultSlot::new(ctx);
    let conv = ZapiConvertData {
        convert,
        drop_convert_data,
        data: convert_data,
    };
    // JS values `convert` will use on a later tick: the engine keeps them
    // reachable for as long as the job lives.
    let roots: Vec<JSValue> = if roots.is_null() || roots_len == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(roots, roots_len) }
            .iter()
            .map(|r| JSValue(*r, std::marker::PhantomData))
            .collect()
    };

    match Promise::create_with_result_slot_inner(
        ctx,
        slot.clone(),
        zapi_keep_alive(keep_alive),
        roots,
        move |cx, mut payload: ZapiSlotPayload| {
            let env = cx as *mut ScopedContext as ZqRawCtx;
            // The convert callback takes ownership of the boxed payload and
            // frees it, so the slot's drop hook must not also run.
            let payload_ptr = payload.take_ptr();
            let conv = conv;
            let raw = unsafe { (conv.convert)(env, conv.data, payload_ptr) };
            if raw == ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION] {
                // `convert` reported failure; the engine rejects the Promise
                // with the pending exception.
                return Err(-1);
            }
            Ok(JSValue(raw, std::marker::PhantomData))
        },
    ) {
        Ok(p) => {
            let handle = Box::new(ZapiResultSlotHandle { slot });
            unsafe { *out_slot = Box::into_raw(handle) as *mut ZqResultSlotS };
            JSValue::from(p).0
        }
        Err(_) => {
            drop(slot);
            ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION]
        }
    }
}

/// Extension-side poll state for an engine-managed Promise job.
struct ZapiJobPoll {
    poll: unsafe extern "C" fn(env: ZqRawCtx, poll_data: *mut c_void, out: *mut ZqRawValue) -> i32,
    drop_poll_data: ZqDropFn,
    data: *mut c_void,
}

impl ZapiJobPoll {
    /// Run the extension's poll callback. Calling a method (rather than reading
    /// the `poll` / `data` fields directly) makes the job closure capture the
    /// whole guard: disjoint closure capture would otherwise take only those
    /// two scalars, dropping the guard — and running `drop_poll_data` — when
    /// the creating function returns, while the queued job still polls the
    /// freed data.
    fn poll_once(&self, env: ZqRawCtx, out: &mut ZqRawValue) -> i32 {
        unsafe { (self.poll)(env, self.data, out) }
    }
}

impl Drop for ZapiJobPoll {
    fn drop(&mut self) {
        unsafe { (self.drop_poll_data)(self.data) };
    }
}

/// Create a Promise driven by an engine-managed polling job.
///
/// The engine owns the whole unit, so every exit settles the Promise: a poll
/// that reports failure (or an out-of-range code) rejects rather than being
/// dropped unsettled. That is what frees an extension from ever touching a
/// capability, a resolving function, or the job queue.
unsafe extern "C" fn zapi_create_promise_with_job(
    env: ZqRawCtx,
    keep_alive: i32,
    poll: ZqPromisePollFn,
    drop_poll_data: ZqDropFn,
    poll_data: *mut c_void,
    roots: *const ZqRawValue,
    roots_len: usize,
) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    let state = ZapiJobPoll {
        poll,
        drop_poll_data,
        data: poll_data,
    };
    let roots: Vec<JSValue> = if roots.is_null() || roots_len == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(roots, roots_len) }
            .iter()
            .map(|r| JSValue(*r, std::marker::PhantomData))
            .collect()
    };

    match Promise::create_with_job(ctx, zapi_keep_alive(keep_alive), roots, move |cx| {
        let env = cx as *mut ScopedContext as ZqRawCtx;
        let mut out = 0u64;
        // Dropped with the job, so `drop_poll_data` runs exactly once.
        let code = state.poll_once(env, &mut out);
        let value = || JSValue(out, std::marker::PhantomData);
        match code {
            zuqe_zapi::ffi::ZQ_JOB_RESOLVE => Ok(PromisePoll::Fulfil(value())),
            zuqe_zapi::ffi::ZQ_JOB_PENDING => Ok(PromisePoll::Pending),
            // The reject value is handed over directly: it may have been
            // produced on an earlier tick, and routing it through a thrown
            // exception would lose it to a collection in between.
            zuqe_zapi::ffi::ZQ_JOB_REJECT => Ok(PromisePoll::Reject(value())),
            // An unknown code falls back to the pending exception, so the
            // Promise still settles rather than being stranded.
            _ => Err(-1),
        }
    }) {
        Ok(p) => JSValue::from(p).0,
        Err(_) => ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION],
    }
}

/// Create a waker bound to the env's runtime event loop (JS thread).
unsafe extern "C" fn zapi_new_waker(env: ZqRawCtx) -> *mut ZqWakeHandleS {
    let ctx = unsafe { ctx_from_env(env) };
    let h = Box::new(ZqWakeHandle {
        wake: ctx.rt().wake_handle(),
    });
    Box::into_raw(h) as *mut ZqWakeHandleS
}

/// Wake the parked event loop. Thread-safe; cheap when not parked.
unsafe extern "C" fn zapi_waker_wake(h: *mut ZqWakeHandleS) {
    if h.is_null() {
        return;
    }
    let wh = unsafe { &*(h as *const ZqWakeHandle) };
    wh.wake.wake();
}

/// Release a waker.
unsafe extern "C" fn zapi_drop_waker(h: *mut ZqWakeHandleS) {
    if !h.is_null() {
        drop(unsafe { Box::from_raw(h as *mut ZqWakeHandle) });
    }
}

/// Identity handle of `env`'s runtime: the same pointer the host passes to a
/// module's runtime-finalize hook. Identity only — not to be dereferenced.
unsafe extern "C" fn zapi_get_runtime(env: ZqRawCtx) -> *mut ZqRuntime {
    let ctx = unsafe { ctx_from_env(env) };
    ctx.rt() as *const crate::RuntimeImpl as *mut ZqRuntime
}

unsafe extern "C" fn zapi_set_poll_hint(env: ZqRawCtx, ms: u64) {
    let ctx = unsafe { ctx_from_env(env) };
    let at = std::time::Instant::now() + std::time::Duration::from_millis(ms);
    ctx.set_poll_hint(at);
}

/// Owns a zapi job's opaque `data` for as long as the job sits in the queue.
/// Whether the job runs to completion (Done/Err) or is discarded when the
/// runtime tears the queue down, the host drops this guard and `drop_fn`
/// releases `data` — the cancellation counterpart to a normal `run`.
struct ZapiJobData {
    data: *mut c_void,
    drop_fn: ZqDropFn,
}

impl Drop for ZapiJobData {
    fn drop(&mut self) {
        unsafe { (self.drop_fn)(self.data) };
    }
}

impl ZapiJobData {
    /// The extension-owned opaque pointer. Calling this (rather than reading
    /// `.data` directly) forces the runnable closure to capture the whole guard,
    /// not just the `Copy` pointer — otherwise the guard would drop early.
    #[inline(always)]
    const fn data(&self) -> *mut c_void {
        self.data
    }
}

/// each tick runs `run(data)` on the JS thread until it reports Done/Err.
unsafe extern "C" fn zapi_add_job(
    env: ZqRawCtx,
    run: ZqJobRunFn,
    drop_fn: ZqDropFn,
    data: *mut c_void,
    roots: *const ZqRawValue,
    roots_len: usize,
) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    // The runnable owns `data`: when the host drops the job (Done/Err or queue
    // teardown) `ZapiJobData::drop` frees it. `run`/`trace` only borrow it.
    let owned = ZapiJobData { data, drop_fn };
    // Copied out of the caller's array: the PQ owns them from here on, so the
    // job's handles stay reachable without the extension tracing anything.
    let roots: Vec<JSValue> = if roots.is_null() || roots_len == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(roots, roots_len) }
            .iter()
            .map(|r| JSValue(*r, std::marker::PhantomData))
            .collect()
    };

    ctx.queue_job(
        move |cx| {
            let env = cx as *mut ScopedContext as ZqRawCtx;
            // Pure adaptation: the contract is the extension's to honour, and
            // the engine isolates a failed job on its own (drops it and clears
            // the pending exception, ES §9.5). Nothing to judge here.
            match unsafe { run(owned.data(), env) } {
                0 => Ok(crate::microtask::JobState::Done),
                1 => Ok(crate::microtask::JobState::Block),
                2 => Ok(crate::microtask::JobState::Continue),
                _ => Err(-1),
            }
        },
        roots,
    );
    0
}

/// Create a callable JS function backed by a Rust callback.
/// Since opaque data is always null, `run_fn` is equivalent to `ZapiBodyFn`
/// and is registered in the existing body registry via `register_zapi_func_magic`.
/// No separate callable registry is needed — the trampoline dispatches from
/// the body registry by token, same as normal zapi functions.
unsafe extern "C" fn zapi_new_builtin_function(
    env: ZqRawCtx,
    run_fn: ZqBodyFn,
    name: ZqRawValue,
    magic: i32,
) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };

    // Register the body and reuse the returned token as the function's magic so
    // the trampoline resolves the right body (a separate serial would miss it).
    let (cb, token) = register_zapi_func_magic(ctx, run_fn, magic);

    let name_val = JSValue(name, std::marker::PhantomData);
    let func_name = name_val
        .to_string(ctx)
        .map(|s| s.encode_utf8(false).to_string())
        .unwrap_or_default();

    match ctx.create_native_function(cb, &func_name, 0, token as _) {
        Ok(f) => {
            let js_val: JSValue = f.into();
            js_val.0
        }
        Err(_) => ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION],
    }
}

/// Wrapper struct that implements `AsyncIteratorFetcher` for zapi FFI.
struct ZapiFetcher {
    fetch_fn: zuqe_zapi::ffi::ZqAsyncIterFetchFn,
    opaque: *mut c_void,
    trace_fn: Option<zuqe_zapi::ffi::ZqGcTraceFn>,
    drop_fn: ZqDropFn,
    /// Custom `return(value)` handling; `None` behaves like the plain API.
    return_fn: Option<zuqe_zapi::ffi::ZqAsyncIterReturnFn>,
    /// Set by `return()`. `try_fetch` must not reach into `opaque` after that:
    /// a `next()` promise in flight holds its own `Rc` clone, so the host data
    /// can outlive the iterator's retirement by a tick.
    closed: AtomicBool,
}

unsafe impl Send for ZapiFetcher {}

impl GcTrace for ZapiFetcher {
    fn trace(&self, tr: &mut GcTraceCtx) {
        if !self.opaque.is_null()
            && let Some(f) = self.trace_fn
        {
            unsafe {
                let c =
                    std::mem::transmute::<&mut GcTraceCtx, *mut zuqe_zapi::ffi::ZqGcTraceCtxS>(tr);
                f(c, self.opaque)
            }
        }
    }
}

impl Drop for ZapiFetcher {
    /// Releases the host iterator exactly once, when the last `Rc` goes away —
    /// either the payload (GC or `return()`) or an in-flight `next()` promise.
    fn drop(&mut self) {
        if !self.opaque.is_null() {
            unsafe { (self.drop_fn)(self.opaque) };
            self.opaque = std::ptr::null_mut();
        }
    }
}

impl crate::builtins::iterator::AsyncIteratorFetcher for ZapiFetcher {
    fn try_fetch(
        &self,
        ctx: &mut ScopedContext,
    ) -> Result<crate::builtins::iterator::IterFetchStatus, i32> {
        if self.closed.load(Ordering::Acquire) {
            return Ok(crate::builtins::iterator::IterFetchStatus::Done);
        }

        let env = ctx as *mut ScopedContext as ZqRawCtx;
        let mut val = 0u64;
        let code = unsafe { (self.fetch_fn)(env, self.opaque, &mut val) };

        match code {
            0 => Ok(crate::builtins::iterator::IterFetchStatus::Value(JSValue(
                val,
                std::marker::PhantomData,
            ))),
            1 => Ok(crate::builtins::iterator::IterFetchStatus::Done),
            2 => Ok(crate::builtins::iterator::IterFetchStatus::Wait),
            _ => Err(-1),
        }
    }

    /// Retires the iterator without touching the host data: `Drop` owns that.
    /// Calling this twice (or after GC took the payload) is harmless.
    fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    fn on_return(
        &self,
        ctx: &mut ScopedContext,
        value: JSValue,
    ) -> Result<Option<crate::builtins::promise::Promise>, i32> {
        let Some(f) = self.return_fn else {
            return Ok(None);
        };
        if self.closed.load(Ordering::Acquire) {
            return Ok(None);
        }

        let env = ctx as *mut ScopedContext as ZqRawCtx;
        let mut raw = ZQ_API_TABLE.const_values[ZQ_CONST_VALUE_SLOT_UNDEFINED];
        let code = unsafe { f(env, self.opaque, value.0, &mut raw) };

        match code {
            0 => Ok(None),
            1 => crate::builtins::promise::Promise::try_from(JSValue(raw, PhantomData))
                .map(Some)
                .map_err(|_| ctx.throw_type_error("return() hook must produce a Promise")),
            _ => Err(-1),
        }
    }
}

unsafe extern "C" fn zapi_new_async_iterator(
    env: ZqRawCtx,
    fetch_fn: zuqe_zapi::ffi::ZqAsyncIterFetchFn,
    trace_fn: Option<ZqGcTraceFn>,
    drop_fn: ZqDropFn,
    return_fn: Option<zuqe_zapi::ffi::ZqAsyncIterReturnFn>,
    opaque: *mut c_void,
) -> ZqRawValue {
    unsafe { new_async_iterator(env, fetch_fn, trace_fn, drop_fn, return_fn, opaque) }
}

unsafe fn new_async_iterator(
    env: ZqRawCtx,
    fetch_fn: zuqe_zapi::ffi::ZqAsyncIterFetchFn,
    trace_fn: Option<ZqGcTraceFn>,
    drop_fn: ZqDropFn,
    return_fn: Option<zuqe_zapi::ffi::ZqAsyncIterReturnFn>,
    opaque: *mut c_void,
) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };

    let fetcher = ZapiFetcher {
        fetch_fn,
        opaque,
        trace_fn,
        drop_fn,
        return_fn,
        closed: AtomicBool::new(false),
    };

    // ZapiFetcher implements GcTrace (see impl above), so AsyncIterPayload
    // will trace opaque data via the fetcher's trace method during GC.
    match crate::builtins::iterator::AsyncIterableIterator::create(ctx, fetcher) {
        Ok(iter) => {
            let js_val: JSValue = iter.0.into();
            js_val.0
        }
        Err(_) => ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION],
    }
}

/// Map a raw `i32` error type tag to the engine's `ErrorKind`.
const fn err_type_to_kind(ty: i32) -> Option<ErrorKind> {
    Some(match ty {
        0 => ErrorKind::Eval,
        1 => ErrorKind::Range,
        2 => ErrorKind::Reference,
        3 => ErrorKind::Syntax,
        4 => ErrorKind::Type,
        5 => ErrorKind::Uri,
        6 => ErrorKind::Internal,
        7 => ErrorKind::Aggregate,
        _ => return None,
    })
}

/// Raise an arbitrary value as the pending exception. Returns `value_exception`
/// (the extension should propagate it).
unsafe extern "C" fn zapi_throw(env: ZqRawCtx, val: ZqRawValue) {
    let ctx = unsafe { ctx_from_env(env) };
    let _ = ctx.throw_value(JSValue(val, std::marker::PhantomData));
}

unsafe extern "C" fn zapi_get_type_of(val: ZqRawValue) -> i32 {
    let v = JSValue(val, std::marker::PhantomData);
    match v.tag() {
        JSValueTag::Undefined | JSValueTag::Uninitialized => ZQ_VALUE_TYPE_UNDEFINED,
        JSValueTag::Null => ZQ_VALUE_TYPE_NULL,
        JSValueTag::Bool => ZQ_VALUE_TYPE_BOOL,
        JSValueTag::Int | JSValueTag::Float64 => ZQ_VALUE_TYPE_NUMBER,
        JSValueTag::String | JSValueTag::StringRope => ZQ_VALUE_TYPE_STRING,
        JSValueTag::Symbol => ZQ_VALUE_TYPE_SYMBOL,
        JSValueTag::BigInt => ZQ_VALUE_TYPE_BIGINT,
        JSValueTag::Object | JSValueTag::FunctionBytecode | JSValueTag::Module => {
            if v.is_callable() {
                ZQ_VALUE_TYPE_FUNCTION
            } else {
                ZQ_VALUE_TYPE_OBJECT
            }
        }
        JSValueTag::CatchOffset => ZQ_VALUE_TYPE_OBJECT,
        JSValueTag::Exception => ZQ_VALUE_TYPE_EXCEPTION,
    }
}

unsafe extern "C" fn zapi_value_to_float64(env: ZqRawCtx, val: ZqRawValue, ret: *mut f64) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    JSValue(val, std::marker::PhantomData)
        .to_number(ctx)
        .map_or(-1, |n| unsafe {
            *ret = n.to_f64();
            0 // success
        })
}

unsafe extern "C" fn zapi_value_to_int64(env: ZqRawCtx, val: ZqRawValue, ret: *mut i64) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    // ToNumeric: Number saturates, BigInt converts exactly (RangeError on
    // overflow). This is the single BigInt→i64 path, so no separate FFI.
    let num = JSValue(val, std::marker::PhantomData).to_numeric(ctx);
    match num {
        Ok(crate::number::NumValue::Float(n)) => {
            unsafe { *ret = n.to_i64_saturating() };
            0
        }
        #[cfg(feature = "big_int")]
        Ok(crate::number::NumValue::BigInt(b)) => match crate::bigint::to_i64_exact(&b) {
            Some(v) => {
                unsafe { *ret = v };
                0
            }
            None => {
                let _ = ctx.throw_range_error("BigInt does not fit in i64");
                -1
            }
        },
        Err(_) => -1,
    }
}

unsafe extern "C" fn zapi_value_to_bool(_: ZqRawCtx, val: ZqRawValue) -> i32 {
    JSValue(val, std::marker::PhantomData)
        .to_bool()
        .map_or(-1, |b| b as i32)
}

unsafe extern "C" fn zapi_value_to_string(env: ZqRawCtx, val: ZqRawValue) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    JSValue(val, std::marker::PhantomData)
        .to_string(ctx)
        .map_or(
            ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION],
            |v| JSValue::make_string(v).0,
        )
}

// ── numeric conversion (ToInt32) ──

unsafe extern "C" fn zapi_value_to_int32(env: ZqRawCtx, val: ZqRawValue, ret: *mut i32) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    JSValue(val, PhantomData)
        .to_number(ctx)
        .map_or(-1, |n| unsafe {
            *ret = n.to_i32();
            0
        })
}

unsafe extern "C" fn zapi_value_strict_equal(a: ZqRawValue, b: ZqRawValue) -> i32 {
    JSValue(a, PhantomData).strict_eq(JSValue(b, PhantomData)) as i32
}

// ── instanceof ──

unsafe extern "C" fn zapi_is_instance_of_class(
    env: ZqRawCtx,
    val: ZqRawValue,
    class_def: *const ZqClassDef,
) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    let class_id = ctx.rt().zapi_class_id_of(class_def);
    let Some(cid) = class_id else {
        return -1;
    };
    let Some(ctor) = ctx.class_slots[cid as usize].ctor else {
        return 0;
    };
    JSValue(val, PhantomData)
        .instance_of(ctx, ctor.into())
        .map_or(-1, |b| b as i32)
}

// ── error object creation ──

unsafe extern "C" fn zapi_new_error(
    env: ZqRawCtx,
    err_type: i32,
    message: *const u8,
    message_len: usize,
) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    let Some(kind) = err_type_to_kind(err_type) else {
        let _ = ctx.throw_internal_error("unknown error type");
        return ZQ_API_TABLE.const_values[ZQ_CONST_VALUE_SLOT_EXCEPTION];
    };
    let msg: Cow<str> = if message.is_null() || message_len == 0 {
        Cow::Borrowed("")
    } else {
        let bytes = unsafe { std::slice::from_raw_parts(message, message_len) };
        String::from_utf8_lossy(bytes)
    };
    // Capture a backtrace like `new NativeError(msg)`, so errors created here
    // (and raised via `throw_value`) carry a `.stack`.
    ctx.create_error_object(kind, &msg, true).map_or(
        ZQ_API_TABLE.const_values[ZQ_CONST_VALUE_SLOT_EXCEPTION],
        |o| JSValue::from(o).0,
    )
}

// ── BigInt ──

#[cfg(feature = "big_int")]
unsafe extern "C" fn zapi_new_bigint_i64(env: ZqRawCtx, v: i64) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    match crate::bigint::from_i64(ctx, v) {
        Ok(bi) => JSValue::make_bigint(bi).0,
        Err(_) => ZQ_API_TABLE.const_values[ZQ_CONST_VALUE_SLOT_EXCEPTION],
    }
}

#[cfg(not(feature = "big_int"))]
unsafe extern "C" fn zapi_new_bigint_i64(env: ZqRawCtx, _v: i64) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    let _ = ctx.throw_type_error("BigInt is not supported");
    ZQ_API_TABLE.const_values[ZQ_CONST_VALUE_SLOT_EXCEPTION]
}

#[cfg(feature = "big_int")]
unsafe extern "C" fn zapi_new_bigint_u64(env: ZqRawCtx, v: u64) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    match crate::bigint::from_u64(ctx, v) {
        Ok(bi) => JSValue::make_bigint(bi).0,
        Err(_) => ZQ_API_TABLE.const_values[ZQ_CONST_VALUE_SLOT_EXCEPTION],
    }
}

#[cfg(not(feature = "big_int"))]
unsafe extern "C" fn zapi_new_bigint_u64(env: ZqRawCtx, _v: u64) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    let _ = ctx.throw_type_error("BigInt is not supported");
    ZQ_API_TABLE.const_values[ZQ_CONST_VALUE_SLOT_EXCEPTION]
}

// ── binary buffers ──

/// Map a typed array engine class id to a `ZQ_BUF_TYPED_ARRAY_*` discriminant.
const fn typed_array_class_id_to_buf_kind(class_id: ClassID) -> Option<i32> {
    Some(match class_id {
        JS_CLASS_INT8_ARRAY => ZQ_BUF_TYPED_ARRAY_INT8,
        JS_CLASS_UINT8_ARRAY => ZQ_BUF_TYPED_ARRAY_UINT8,
        JS_CLASS_UINT8C_ARRAY => ZQ_BUF_TYPED_ARRAY_UINT8C,
        JS_CLASS_INT16_ARRAY => ZQ_BUF_TYPED_ARRAY_INT16,
        JS_CLASS_UINT16_ARRAY => ZQ_BUF_TYPED_ARRAY_UINT16,
        JS_CLASS_INT32_ARRAY => ZQ_BUF_TYPED_ARRAY_INT32,
        JS_CLASS_UINT32_ARRAY => ZQ_BUF_TYPED_ARRAY_UINT32,
        JS_CLASS_FLOAT16_ARRAY => ZQ_BUF_TYPED_ARRAY_FLOAT16,
        JS_CLASS_FLOAT32_ARRAY => ZQ_BUF_TYPED_ARRAY_FLOAT32,
        JS_CLASS_FLOAT64_ARRAY => ZQ_BUF_TYPED_ARRAY_FLOAT64,
        JS_CLASS_BIG_INT64_ARRAY => ZQ_BUF_TYPED_ARRAY_BIGINT64,
        JS_CLASS_BIG_UINT64_ARRAY => ZQ_BUF_TYPED_ARRAY_BIGUINT64,
        _ => return None,
    })
}

/// Map a `ZQ_BUF_TYPED_ARRAY_*` discriminant back to an engine class id.
const fn buf_kind_to_typed_array_class_id(kind: i32) -> Option<ClassID> {
    Some(match kind {
        ZQ_BUF_TYPED_ARRAY_INT8 => JS_CLASS_INT8_ARRAY,
        ZQ_BUF_TYPED_ARRAY_UINT8 => JS_CLASS_UINT8_ARRAY,
        ZQ_BUF_TYPED_ARRAY_UINT8C => JS_CLASS_UINT8C_ARRAY,
        ZQ_BUF_TYPED_ARRAY_INT16 => JS_CLASS_INT16_ARRAY,
        ZQ_BUF_TYPED_ARRAY_UINT16 => JS_CLASS_UINT16_ARRAY,
        ZQ_BUF_TYPED_ARRAY_INT32 => JS_CLASS_INT32_ARRAY,
        ZQ_BUF_TYPED_ARRAY_UINT32 => JS_CLASS_UINT32_ARRAY,
        ZQ_BUF_TYPED_ARRAY_FLOAT16 => JS_CLASS_FLOAT16_ARRAY,
        ZQ_BUF_TYPED_ARRAY_FLOAT32 => JS_CLASS_FLOAT32_ARRAY,
        ZQ_BUF_TYPED_ARRAY_FLOAT64 => JS_CLASS_FLOAT64_ARRAY,
        ZQ_BUF_TYPED_ARRAY_BIGINT64 => JS_CLASS_BIG_INT64_ARRAY,
        ZQ_BUF_TYPED_ARRAY_BIGUINT64 => JS_CLASS_BIG_UINT64_ARRAY,
        _ => return None,
    })
}

/// `ZQ_BUF_*` kind of a binary buffer; `ZQ_BUF_NONE` for anything else.
unsafe extern "C" fn zapi_get_buf_type(_env: ZqRawCtx, val: ZqRawValue) -> i32 {
    let v = JSValue(val, PhantomData);
    if let Some(ta) = v.as_object_TypedArray() {
        return typed_array_class_id_to_buf_kind(ta.class_id()).unwrap_or(ZQ_BUF_NONE);
    }
    if let Some(ab) = v.as_object_ArrayBuffer() {
        // `as_object_ArrayBuffer` matches both shared and non-shared buffers.
        return if ab.class_id() == JS_CLASS_SHARED_ARRAY_BUFFER {
            ZQ_BUF_SHARED_ARRAY_BUFFER
        } else {
            ZQ_BUF_ARRAY_BUFFER
        };
    }
    if v.as_object_DataView().is_some() {
        return ZQ_BUF_DATAVIEW;
    }
    ZQ_BUF_NONE
}

/// Measure-then-copy read of a binary buffer's raw bytes. See
/// `ZqApi::buf_read_bytes`.
unsafe extern "C" fn zapi_buf_read_bytes(
    env: ZqRawCtx,
    val: ZqRawValue,
    dst: *mut u8,
    dst_len: usize,
    offset: usize,
) -> i64 {
    let ctx = unsafe { ctx_from_env(env) };
    let v = JSValue(val, PhantomData);

    // Current readable byte length; 0 for a detached / out-of-bounds view.
    let total = if let Some(ta) = v.as_object_TypedArray() {
        ta.byte_length()
    } else if let Some(ab) = v.as_object_ArrayBuffer() {
        ab.payload().byte_length()
    } else if let Some(dv) = v.as_object_DataView() {
        let p = dv.payload();
        if p.is_detached() || p.is_out_of_bounds() {
            0
        } else {
            p.view_byte_length()
        }
    } else {
        let _ = ctx.throw_type_error("value is not a binary buffer");
        return -1;
    };

    if dst.is_null() {
        return total as i64;
    }
    let n = total.saturating_sub(offset).min(dst_len);
    if n == 0 {
        return 0;
    }

    // Copy through `with_bytes`: it handles detached / out-of-bounds views and
    // clamps to a resized buffer, so the read is always in bounds.
    let mut copied = 0usize;
    let mut copy = |bytes: &[u8]| {
        if offset < bytes.len() {
            let end = (offset + n).min(bytes.len());
            let src = &bytes[offset..end];
            unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), dst, src.len()) };
            copied = src.len();
        }
    };
    if let Some(ta) = v.as_object_TypedArray() {
        ta.with_bytes(&mut copy);
    } else if let Some(ab) = v.as_object_ArrayBuffer() {
        ab.payload().with_bytes(&mut copy);
    } else if let Some(dv) = v.as_object_DataView() {
        // `total != 0` rules out the detached / out-of-bounds case above.
        dv.payload().with_bytes(&mut copy);
    }
    copied as i64
}

/// Create a binary buffer by copying `len` bytes from `ptr`.
unsafe extern "C" fn zapi_new_buf_from_bytes(
    env: ZqRawCtx,
    kind: i32,
    ptr: *const u8,
    len: usize,
) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    let bytes = if len == 0 {
        Vec::new()
    } else if ptr.is_null() {
        let _ = ctx.throw_type_error("null buffer source pointer");
        return zq_exception();
    } else {
        unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec()
    };

    let built = match kind {
        ZQ_BUF_ARRAY_BUFFER => ArrayBuffer::from_bytes(
            ctx,
            JSValue::UNDEFINED,
            bytes.into_boxed_slice(),
            std::ptr::null_mut(),
        )
        .map(JSValue::from),
        ZQ_BUF_SHARED_ARRAY_BUFFER => {
            ArrayBuffer::from_shared(ctx, Arc::new(RwLock::new(bytes.into_boxed_slice())))
                .map(JSValue::from)
        }
        ZQ_BUF_DATAVIEW => {
            let len = bytes.len();
            match ArrayBuffer::from_bytes(
                ctx,
                JSValue::UNDEFINED,
                bytes.into_boxed_slice(),
                std::ptr::null_mut(),
            ) {
                Ok(ab) => {
                    DataView::create(ctx, JSValue::UNDEFINED, ab, 0, len, false).map(JSValue::from)
                }
                Err(e) => Err(e),
            }
        }
        _ => match buf_kind_to_typed_array_class_id(kind) {
            Some(class_id) => {
                TypedArray::create_from_bytes(ctx, bytes, class_id).map(JSValue::from)
            }
            None => {
                let _ = ctx.throw_type_error("invalid binary buffer kind");
                return zq_exception();
            }
        },
    };
    match built {
        Ok(v) => v.0,
        Err(_) => zq_exception(),
    }
}

unsafe extern "C" fn zapi_call_constructor(env: ZqRawCtx, info: *mut ZqCallInfoS) -> ZqRawValue {
    let ctx = unsafe { &mut *(env as *mut ScopedContext) };
    let info = unsafe { &*info };

    let target = JSValue(info.target, std::marker::PhantomData);
    let args: Vec<JSValue> = if info.argc > 0 {
        unsafe { std::slice::from_raw_parts(info.argv, info.argc) }
            .iter()
            .map(|&r| JSValue(r, std::marker::PhantomData))
            .collect()
    } else {
        Vec::new()
    };

    target.call_ctor(ctx, &args).map_or(
        ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION],
        |v| v.0,
    )
}

// ── property definition (descriptor) ──

unsafe extern "C" fn zapi_define_property_str(
    env: ZqRawCtx,
    target: ZqRawValue,
    key: *const u8,
    key_len: usize,
    val: ZqRawValue,
    flags: u32,
) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    let Ok(atom) = str_key_atom(ctx, key, key_len) else {
        return -1;
    };
    define_property_impl(ctx, target, atom, val, flags)
}

unsafe extern "C" fn zapi_define_property(
    env: ZqRawCtx,
    target: ZqRawValue,
    key: ZqRawValue,
    val: ZqRawValue,
    flags: u32,
) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    let Ok(atom) = JSValue(key, PhantomData).to_atom(ctx) else {
        return -1;
    };
    define_property_impl(ctx, target, atom, val, flags)
}

fn define_property_impl(
    ctx: &mut ScopedContext,
    target: ZqRawValue,
    atom: Atom,
    val: ZqRawValue,
    flags: u32,
) -> i32 {
    let Some(mut obj) = JSValue(target, PhantomData).as_object() else {
        let _ = ctx.throw_type_error("not an object");
        return -1;
    };
    obj.define_property_value(
        ctx,
        atom,
        JSValue(val, PhantomData),
        zq_to_js_prop_flags(flags) | JS_PROP_THROW,
    )
    .map_or(-1, |b| b as i32)
}

unsafe extern "C" fn zapi_define_accessor_str(
    env: ZqRawCtx,
    target: ZqRawValue,
    key: *const u8,
    key_len: usize,
    get: ZqRawValue,
    set: ZqRawValue,
    flags: u32,
) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    let Ok(atom) = str_key_atom(ctx, key, key_len) else {
        return -1;
    };
    define_accessor_impl(ctx, target, atom, get, set, flags)
}

unsafe extern "C" fn zapi_define_accessor(
    env: ZqRawCtx,
    target: ZqRawValue,
    key: ZqRawValue,
    get: ZqRawValue,
    set: ZqRawValue,
    flags: u32,
) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    let Ok(atom) = JSValue(key, PhantomData).to_atom(ctx) else {
        return -1;
    };
    define_accessor_impl(ctx, target, atom, get, set, flags)
}

fn define_accessor_impl(
    ctx: &mut ScopedContext,
    target: ZqRawValue,
    atom: Atom,
    get: ZqRawValue,
    set: ZqRawValue,
    flags: u32,
) -> i32 {
    let Some(mut obj) = JSValue(target, PhantomData).as_object() else {
        let _ = ctx.throw_type_error("not an object");
        return -1;
    };
    obj.define_property_getset(
        ctx,
        atom,
        JSValue(get, PhantomData),
        JSValue(set, PhantomData),
        zq_to_js_prop_flags(flags) | JS_PROP_THROW,
    )
    .map_or(-1, |b| b as i32)
}

// ── own property introspection ──

fn fill_own_property_descriptor(
    ctx: &mut ScopedContext,
    target: ZqRawValue,
    atom: Atom,
    out: *mut ZqPropertyDescriptorS,
) -> i32 {
    let Some(mut obj) = JSValue(target, PhantomData).as_object() else {
        let _ = ctx.throw_type_error("not an object");
        return -1;
    };
    match obj.get_own_property(ctx, atom) {
        Ok(Some(desc)) => {
            let accessor = desc.flags & JS_PROP_GETSET != 0;
            unsafe {
                *out = ZqPropertyDescriptorS {
                    kind: if accessor {
                        ZQ_PROP_KIND_ACCESSOR
                    } else {
                        ZQ_PROP_KIND_DATA
                    },
                    flags: js_to_zq_prop_flags(desc.flags),
                    value: if accessor { 0 } else { desc.value.0 },
                    get: if accessor { desc.getter.0 } else { 0 },
                    set: if accessor { desc.setter.0 } else { 0 },
                };
            }
            1
        }
        Ok(None) => 0,
        Err(_) => -1,
    }
}

unsafe extern "C" fn zapi_get_own_property_descriptor_str(
    env: ZqRawCtx,
    target: ZqRawValue,
    key: *const u8,
    key_len: usize,
    out: *mut ZqPropertyDescriptorS,
) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    let Ok(atom) = str_key_atom(ctx, key, key_len) else {
        return -1;
    };
    fill_own_property_descriptor(ctx, target, atom, out)
}

unsafe extern "C" fn zapi_get_own_property_descriptor(
    env: ZqRawCtx,
    target: ZqRawValue,
    key: ZqRawValue,
    out: *mut ZqPropertyDescriptorS,
) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    let Ok(atom) = JSValue(key, PhantomData).to_atom(ctx) else {
        return -1;
    };
    fill_own_property_descriptor(ctx, target, atom, out)
}

unsafe extern "C" fn zapi_get_own_property_names(
    env: ZqRawCtx,
    target: ZqRawValue,
    include_symbols: i32,
) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    let Some(mut obj) = JSValue(target, PhantomData).as_object() else {
        let _ = ctx.throw_type_error("not an object");
        return zq_exception();
    };
    let mut flags = JS_GPN_STR_OR_INT_MASK;
    if include_symbols != 0 {
        flags |= JS_GPN_SYMBOL_MASK;
    }

    // `get_own_property_names` returns OwnPropertyKeys order (integer keys
    // ascending, then strings, then symbols); the `_foreach` variant would
    // yield shape/definition order instead.
    let keys = match obj.get_own_property_names(ctx, flags) {
        Ok(k) => k,
        Err(_) => return zq_exception(),
    };
    let mut vals: Vec<JSValue> = Vec::with_capacity(keys.len());
    for pk in keys.iter() {
        match pk.atom.to_value(ctx) {
            Ok(v) => vals.push(v),
            Err(_) => return zq_exception(),
        }
    }
    Array::from_slice(ctx, &vals).map_or(zq_exception(), |a| JSValue::from(a).0)
}

// ── value queries ──

unsafe extern "C" fn zapi_is_array(env: ZqRawCtx, val: ZqRawValue) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    match JSValue(val, PhantomData).as_object() {
        Some(o) => o.is_array(ctx).map_or(-1, |b| b as i32),
        None => 0,
    }
}

unsafe extern "C" fn zapi_is_callable(val: ZqRawValue) -> i32 {
    JSValue(val, PhantomData).is_callable() as i32
}

unsafe extern "C" fn zapi_is_constructor(val: ZqRawValue) -> i32 {
    JSValue(val, PhantomData)
        .as_object()
        .is_some_and(|o| o.is_constructor()) as i32
}

unsafe extern "C" fn zapi_is_instance_of(
    env: ZqRawCtx,
    val: ZqRawValue,
    target: ZqRawValue,
) -> i32 {
    let ctx = unsafe { ctx_from_env(env) };
    JSValue(val, PhantomData)
        .instance_of(ctx, JSValue(target, PhantomData))
        .map_or(-1, |b| b as i32)
}

// ── value constructors (symbol / object with proto) ──

unsafe extern "C" fn zapi_new_symbol(env: ZqRawCtx, ptr: *const u8, len: usize) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    let Ok(s) = std::str::from_utf8(bytes) else {
        let _ = ctx.throw_type_error("symbol description is not valid UTF-8");
        return zq_exception();
    };
    let Ok(desc) = ctx.create_string_interned(s) else {
        return zq_exception();
    };
    match ctx.create_symbol(Some(desc), AtomKind::Symbol) {
        Ok(sym) => sym.0,
        Err(_) => zq_exception(),
    }
}

unsafe extern "C" fn zapi_new_object_with_proto(env: ZqRawCtx, proto: ZqRawValue) -> ZqRawValue {
    let ctx = unsafe { ctx_from_env(env) };
    let pv = JSValue(proto, PhantomData);
    let proto = if pv.is_undefined_or_null() {
        None
    } else if let Some(o) = pv.as_object() {
        Some(o)
    } else {
        let _ = ctx.throw_type_error("prototype must be an object or null");
        return zq_exception();
    };
    match ctx.create_base_object_with_proto(proto) {
        Ok(o) => JSValue::from(o).0,
        Err(_) => zq_exception(),
    }
}

/// 全局共享的 ZqApi 表 — 纯函数指针，无运行时状态，多 Runtime 安全复用。
pub(crate) static ZQ_API_TABLE: LazyLock<Box<ZqApi>> = LazyLock::new(new_zapi);

/// 构造 host 侧的 `ZqApi` 表，填充全部函数指针，返回堆分配的 Box。
pub(crate) fn new_zapi() -> Box<ZqApi> {
    Box::new(ZqApi {
        // ── constant value handles ──
        const_values: {
            let mut v = [0u64; ZQ_CONST_VALUE_SLOT_COUNT];
            v[ZQ_CONST_VALUE_SLOT_UNDEFINED] = crate::JSValue::UNDEFINED.0;
            v[ZQ_CONST_VALUE_SLOT_NULL] = crate::JSValue::NULL.0;
            v[ZQ_CONST_VALUE_SLOT_TRUE] = crate::JSValue::TRUE.0;
            v[ZQ_CONST_VALUE_SLOT_FALSE] = crate::JSValue::FALSE.0;
            v[ZQ_CONST_VALUE_SLOT_NAN] = crate::JSValue::NAN.0;
            v[ZQ_CONST_VALUE_SLOT_ZERO] = crate::JSValue::ZERO.0;
            v[ZQ_CONST_VALUE_SLOT_INFINITY] = JSValue::make_float(f64::INFINITY).0;
            v[ZQ_CONST_VALUE_SLOT_MINUS_INFINITY] = JSValue::make_float(f64::NEG_INFINITY).0;
            v[ZQ_CONST_VALUE_SLOT_EXCEPTION] = crate::JSValue::EXCEPTION.0;
            v
        },

        // ── runtime identity ──
        get_runtime: zapi_get_runtime,

        // ── value query / conversion ──
        get_type_of: zapi_get_type_of,
        is_array: zapi_is_array,
        is_callable: zapi_is_callable,
        is_constructor: zapi_is_constructor,
        is_strictly_equal: zapi_value_strict_equal,
        instanceof: zapi_is_instance_of,
        to_boolean: zapi_value_to_bool,
        to_int32: zapi_value_to_int32,
        to_int64: zapi_value_to_int64,
        to_number: zapi_value_to_float64,
        to_string: zapi_value_to_string,

        // ── value constructors ──
        new_number: zapi_new_number,
        new_string: zapi_new_string,
        new_symbol: zapi_new_symbol,
        new_bigint_i64: zapi_new_bigint_i64,
        new_bigint_u64: zapi_new_bigint_u64,
        new_object: zapi_new_object,
        new_object_with_proto: zapi_new_object_with_proto,
        new_array: zapi_new_array,
        new_builtin_function: zapi_new_builtin_function,
        new_error: zapi_new_error,

        // ── exception ──
        throw: zapi_throw,
        take_exception: zapi_take_exception,
        exception: zapi_exception,

        // ── global object ──
        get_global_str: zapi_get_global_str,
        set_global_str: zapi_set_global_str,

        // ── property access (raw value key: String | Symbol) ──
        get_property: zapi_get_property,
        set_property: zapi_set_property,
        has_property: zapi_has_property,
        delete_property: zapi_delete_property,

        // ── property access (UTF-8 key, interned) ──
        get_property_str: zapi_get_property_str,
        set_property_str: zapi_set_property_str,
        has_property_str: zapi_has_property_str,
        delete_property_str: zapi_delete_property_str,

        // ── property definition (descriptor) ──
        define_property: zapi_define_property,
        define_property_str: zapi_define_property_str,
        define_accessor: zapi_define_accessor,
        define_accessor_str: zapi_define_accessor_str,

        // ── own property introspection ──
        get_own_property_descriptor: zapi_get_own_property_descriptor,
        get_own_property_descriptor_str: zapi_get_own_property_descriptor_str,
        get_own_property_names: zapi_get_own_property_names,
        get_length: zapi_get_length,

        // ── function call ──
        call: zapi_call_function,
        construct: zapi_call_constructor,

        // ── call conveniences ──
        invoke: zapi_invoke,
        invoke_str: zapi_invoke_str,

        // ── string / binary buffer data ──
        read_string_utf8: zapi_read_string_utf8,

        // ── binary buffers ──
        new_buf_from_bytes: zapi_new_buf_from_bytes,
        get_buf_type: zapi_get_buf_type,
        read_buf_bytes: zapi_buf_read_bytes,

        // ── native class ──
        register_class: zapi_register_class,
        class_prototype: zapi_class_prototype,
        class_install_prototype_members: zapi_class_install_prototype_members,
        new_instance: zapi_new_instance,
        instanceof_class: zapi_is_instance_of_class,
        get_object_payload: zapi_get_object_payload,
        take_object_payload: zapi_take_object_payload,

        // ── GC ──
        gc_mark: zapi_gc_mark,
        gc_set_trace_func: zapi_gc_set_trace_func,

        // ── event loop: job queue ──
        add_job: zapi_add_job,
        set_poll_hint: zapi_set_poll_hint,

        // ── event loop: wake ──
        new_waker: zapi_new_waker,
        wake: zapi_waker_wake,
        drop_waker: zapi_drop_waker,

        // ── event loop: result slot ──
        result_slot_clone: zapi_result_slot_clone,
        result_slot_commit: zapi_result_slot_commit,
        result_slot_drop: zapi_result_slot_drop,

        // ── event loop: promises ──
        create_promise_with_job: zapi_create_promise_with_job,
        create_promise_with_result_slot: zapi_create_promise_with_result_slot,

        // ── event loop: async iterator ──
        new_async_iterator: zapi_new_async_iterator,
    })
}

/// Tests for zapi dynamic class registration (`register_class_def`), the path
/// used by zapi extension classes. Host native classes (the
/// `def_native_object!` linkme path) are covered in `src/class/native.rs`.
#[cfg(test)]
mod class_registration_tests {
    use std::ffi::{c_char, c_void};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

    use gc_lite::GcTrace;
    use zuqe_zapi::ffi::{ZqCallInfoS, ZqClassDef, ZqRawCtx, ZqRawValue};

    use crate::{ClassDef, JSValue, Runtime, RuntimeImpl, ScopedContext};

    /// Serializes registration so debug output from concurrent tests stays
    /// readable.
    static REG_LOCK: Mutex<()> = Mutex::new(());

    /// Payload carrying a magic value: `on_finalize` must observe it while the
    /// allocation is still valid.
    #[derive(GcTrace)]
    struct DispPayload {
        magic: u32,
    }

    /// Monotonic sequence: bumped once when the free channel runs.
    static FREE_SEQ: AtomicUsize = AtomicUsize::new(0);
    /// Sequence value observed by `on_finalize` — `0` proves finalize ran
    /// strictly before the free channel.
    static DISPOSE_SEQ: AtomicUsize = AtomicUsize::new(usize::MAX);
    /// Magic read through the payload pointer inside `on_finalize`.
    static DISPOSE_MAGIC: AtomicU32 = AtomicU32::new(0);

    /// Free channel for the test class (custom, to make the ordering
    /// observable; the macro normally wires `drop_payload_fn::<P>` here).
    unsafe fn test_free(ptr: *mut c_void) {
        FREE_SEQ.fetch_add(1, Ordering::SeqCst);
        if !ptr.is_null() {
            drop(unsafe { Box::from_raw(ptr as *mut DispPayload) });
        }
    }

    fn test_dispose(_rt: &mut RuntimeImpl, ptr: *mut c_void, _cid: usize, _id: usize) {
        DISPOSE_SEQ.store(FREE_SEQ.load(Ordering::SeqCst), Ordering::SeqCst);
        if !ptr.is_null() {
            // Reading through the pointer is only sound because dispose runs
            // BEFORE the free channel — exactly the contract under test.
            let p = unsafe { &*(ptr as *const DispPayload) };
            DISPOSE_MAGIC.store(p.magic, Ordering::SeqCst);
        }
    }

    /// A string constant installed at runtime is copied into the runtime, not
    /// leaked: the lazy property materializes it on first access, and the copy
    /// dies with the runtime.
    #[test]
    fn runtime_str_constant_is_owned_by_the_runtime() -> Result<(), i32> {
        let _lock = REG_LOCK.lock().unwrap();
        let mut rt = Runtime::create()?;
        let class_id =
            rt.register_class_def(ClassDef::new("StrOwned", &[], None), std::ptr::null())?;
        let mut ctx = rt.create_context(|cx| {
            ScopedContext::ECMA_CONTEXT_SETUP(cx)?;
            cx.use_class(class_id)?;
            Ok(())
        })?;

        let members = [super::ZqMemberDef::const_str(c"TAG", c"owned-tag")];
        let rc = ctx.with_root_scope(|mut scope| {
            let env = &mut scope as *mut ScopedContext as super::ZqRawCtx;
            unsafe {
                super::zapi_class_install_prototype_members(
                    env,
                    class_id as i32,
                    members.as_ptr(),
                    members.len(),
                )
            }
        });
        assert_eq!(rc, 0, "install must succeed");
        assert_eq!(ctx.rt().zapi_class_strs.len(), 1, "one copy taken");

        // The lazy property reads the copy, not the caller's C string.
        let text = ctx.with_root_scope(|mut scope| {
            let proto = scope.class_proto(class_id).ok_or(-1)?;
            let v = proto.get_property_str(&mut scope, "TAG").map_err(|_| -1)?;
            let s = v.to_string(&mut scope).map_err(|_| -1)?;
            Ok::<_, i32>(s.encode_utf8(false).to_string())
        })?;
        assert_eq!(text, "owned-tag");
        Ok(())
    }

    /// A failed install must take nothing with it: the copies made for the
    /// members are dropped instead of leaked.
    #[test]
    fn failed_runtime_install_leaks_no_string_copy() -> Result<(), i32> {
        let _lock = REG_LOCK.lock().unwrap();
        let mut rt = Runtime::create()?;
        let class_id =
            rt.register_class_def(ClassDef::new("StrNoLeak", &[], None), std::ptr::null())?;
        let mut ctx = rt.create_context(|cx| {
            ScopedContext::ECMA_CONTEXT_SETUP(cx)?;
            cx.use_class(class_id)?;
            Ok(())
        })?;

        let members = [super::ZqMemberDef::const_str(c"TAG", c"never-installed")];
        // `class_id + 1_000` is not registered: the install fails after the copy.
        let rc = ctx.with_root_scope(|mut scope| {
            let env = &mut scope as *mut ScopedContext as super::ZqRawCtx;
            unsafe {
                super::zapi_class_install_prototype_members(
                    env,
                    class_id as i32 + 1_000,
                    members.as_ptr(),
                    members.len(),
                )
            }
        });
        assert_eq!(rc, -1, "install on an unknown class must fail");
        assert!(
            ctx.rt().zapi_class_strs.is_empty(),
            "no copy may survive a failed install"
        );
        Ok(())
    }

    /// `on_finalize` must fire before the payload is freed, with a still-valid
    /// payload pointer; `payload_drop` releases it afterwards.
    #[test]
    fn on_finalize_fires_before_payload_free() -> Result<(), i32> {
        let _lock = REG_LOCK.lock().unwrap();
        let mut rt = Runtime::create()?;
        let class_id = rt.register_class_def(
            ClassDef::new("DispTest", &[], None)
                .on_finalize(test_dispose)
                .payload_drop(test_free),
            std::ptr::null(),
        )?;

        let mut ctx = rt.create_context(|cx| {
            ScopedContext::ECMA_CONTEXT_SETUP(cx)?;
            cx.use_class(class_id)?;
            Ok(())
        })?;

        // Create the instance in a child scope and let it die with the scope:
        // objects created in a live scope are scope-locals and survive
        // collection until the scope pops (the context's root scope outlives
        // the test).
        ctx.with_new_scope(|cx| {
            let _obj = cx.create_class_instance(
                JSValue::UNDEFINED,
                class_id,
                DispPayload { magic: 0xCAFE },
            )?;
            Ok::<(), i32>(())
        })?;

        rt.gc_collect();

        assert_eq!(DISPOSE_MAGIC.load(Ordering::SeqCst), 0xCAFE);
        assert_eq!(DISPOSE_SEQ.load(Ordering::SeqCst), 0);
        assert!(FREE_SEQ.load(Ordering::SeqCst) >= 1);
        Ok(())
    }

    /// `zapi_take_object_payload` detaches the payload: ownership of the
    /// returned pointer transfers to the caller, the instance keeps null
    /// afterwards (so finalize must not double-free it), and a second take
    /// returns null.
    #[test]
    fn take_object_payload_detaches() -> Result<(), i32> {
        let _lock = REG_LOCK.lock().unwrap();
        let mut rt = Runtime::create()?;
        let class_id = rt.register_class_def(
            ClassDef::new("TakeTest", &[], None)
                .on_finalize(test_dispose)
                .payload_drop(test_free),
            std::ptr::null(),
        )?;

        let mut ctx = rt.create_context(|cx| {
            ScopedContext::ECMA_CONTEXT_SETUP(cx)?;
            cx.use_class(class_id)?;
            Ok(())
        })?;

        let taken = ctx.with_new_scope(|cx| {
            let obj = cx.create_class_instance(
                JSValue::UNDEFINED,
                class_id,
                DispPayload { magic: 0xBEEF },
            )?;
            let raw = JSValue::from(obj).0;

            // First take returns the payload; the instance payload is now null.
            let p = unsafe { super::zapi_take_object_payload(raw) };
            assert!(!p.is_null());
            assert_eq!(unsafe { (*(p as *const DispPayload)).magic }, 0xBEEF);
            assert!(unsafe { super::zapi_get_object_payload(raw) }.is_null());
            // Second take sees null.
            assert!(unsafe { super::zapi_take_object_payload(raw) }.is_null());
            Ok::<usize, i32>(p as usize)
        })?;

        // Caller owns the detached pointer: release it exactly once.
        unsafe { drop(Box::from_raw(taken as *mut DispPayload)) };

        // Collecting the null-payload instance must not double-free.
        rt.gc_collect();
        Ok(())
    }

    /// user class ids are sequential starting from the first dynamic id.
    #[test]
    fn user_class_ids_are_sequential() -> Result<(), i32> {
        let _lock = REG_LOCK.lock().unwrap();
        let mut rt = Runtime::create()?;
        let base = crate::class::class_count() as crate::ClassID;
        let id1 = rt.register_class_def(ClassDef::new("SeqA", &[], None), std::ptr::null())?;
        let id2 = rt.register_class_def(ClassDef::new("SeqB", &[], None), std::ptr::null())?;
        let id3 = rt.register_class_def(ClassDef::new("SeqC", &[], None), std::ptr::null())?;

        assert_eq!(id1, base);
        assert_eq!(id2, base + 1);
        assert_eq!(id3, base + 2);
        Ok(())
    }

    /// duplicate class name triggers a debug warning (visible in
    /// debug-assert stderr). We only verify the second registration
    /// succeeds — the debug warning is fire-and-forget.
    #[test]
    fn duplicate_class_name_allowed() -> Result<(), i32> {
        let _lock = REG_LOCK.lock().unwrap();
        let mut rt = Runtime::create()?;
        let _id1 = rt.register_class_def(ClassDef::new("DupTest", &[], None), std::ptr::null())?;
        let id2 = rt.register_class_def(ClassDef::new("DupTest", &[], None), std::ptr::null())?;
        // Both registrations succeed (slot uniqueness is by id, not name).
        assert!(id2 > _id1);
        Ok(())
    }

    /// `zapi_set_poll_hint` forwards the millisecond delay to the context's
    /// park deadline (task 341).
    #[test]
    fn zapi_set_poll_hint_sets_context_deadline() -> Result<(), i32> {
        let _lock = REG_LOCK.lock().unwrap();
        let mut rt = Runtime::create()?;
        let mut ctx = rt.create_context(ScopedContext::ECMA_CONTEXT_SETUP)?;

        let before = std::time::Instant::now();
        ctx.with_root_scope(|mut scope| {
            let env = &mut scope as *mut ScopedContext as ZqRawCtx;
            unsafe { super::zapi_set_poll_hint(env, 5) };
            let hint = scope.poll_hint.get().expect("a hint must be recorded");
            assert!(hint >= before + std::time::Duration::from_millis(5));
        });
        Ok(())
    }

    /// `payload_type_name` is set on user class via the macro.
    #[test]
    #[cfg(debug_assertions)]
    fn user_class_payload_type_name_set() -> Result<(), i32> {
        use crate::HOST_CLASS_ID_START;

        let _lock = REG_LOCK.lock().unwrap();
        let mut rt = Runtime::create()?;
        let id = rt.register_class_def(
            ClassDef::new("TypeCheckTest", &[], None).payload_type_name(Some("u32")),
            std::ptr::null(),
        )?;
        assert!(id >= HOST_CLASS_ID_START);
        let cd = rt.class_def(id).unwrap();
        assert_eq!(cd.payload_type_name, Some("u32"));
        Ok(())
    }

    /// Multi-runtime isolation regression: the same extension class (one
    /// `ZqClassDef*` — a process-level static in real extensions) registered
    /// into two runtimes must stay fully isolated: per-runtime class ids,
    /// A parent that registers *after* its child: the child is built as a root
    /// class and the pending pass chains it once the parent shows up. That is the
    /// order a module is free to write — `#[zq_class(extends = Base)]` before
    /// `Base` — and the only reason `link_pending_parents` exists, so it is
    /// asserted here instead of being left to the registration order of whichever
    /// module happens to be loaded.
    #[test]
    fn pending_parent_chains_when_it_registers_later() -> Result<(), i32> {
        use std::ffi::{CStr, c_char};

        use zuqe_zapi::ffi::{ZqClassDef, ZqRawCtx};

        use crate::{ClassID, Context};

        fn def(name: &'static CStr, parent: *const ZqClassDef) -> ZqClassDef {
            ZqClassDef {
                name: name.as_ptr() as *const c_char,
                parent_class: parent,
                finalize: None,
                gc_trace: None,
                call: None,
                call_arity: 0,
                proto_entries_len: 0,
                proto_entries: std::ptr::null(),
                static_entries_len: 0,
                static_entries: std::ptr::null(),
                instance_call: None,
            }
        }

        fn register(ctx: &mut Context<'_>, zq: *const ZqClassDef) -> Result<ClassID, i32> {
            let id = ctx.with_new_scope(|cx| unsafe {
                super::zapi_register_class(cx as *mut ScopedContext as ZqRawCtx, zq)
            });
            if id < 0 { Err(-1) } else { Ok(id as ClassID) }
        }

        let _lock = REG_LOCK.lock().unwrap();

        let base: *const ZqClassDef = Box::leak(Box::new(def(c"LateBase", std::ptr::null())));
        let child: *const ZqClassDef = Box::leak(Box::new(def(c"LateChild", base)));

        let mut rt = Runtime::create()?;
        let mut ctx = rt.create_context(ScopedContext::ECMA_CONTEXT_SETUP)?;

        // The child first: its parent is not registered yet, so it starts as a
        // root class.
        let child_id = register(&mut ctx, child)?;
        let base_id = register(&mut ctx, base)?;

        ctx.with_new_scope(|cx| {
            let child_proto = cx.class_proto(child_id).expect("child prototype");
            let base_proto = cx.class_proto(base_id).expect("base prototype");
            assert_eq!(
                child_proto.prototype(cx)?,
                Some(base_proto),
                "a parent that registers later must still chain"
            );
            Ok::<(), i32>(())
        })?;
        Ok(())
    }

    /// A zapi extension has no ABI write barrier. An old instance whose opaque
    /// payload gains a young value must still keep it: a minor re-traces the
    /// payloads of old zapi instances via their `gc_trace` callback.
    #[test]
    #[cfg(all(feature = "gc_generations", debug_assertions))]
    fn old_zapi_instance_payload_keeps_a_young_value_across_a_minor() -> Result<(), i32> {
        use std::ffi::{c_char, c_void};

        use zuqe_zapi::ffi::{ZqClassDef, ZqGcTraceCtxS, ZqRawCtx};

        struct GenPayload {
            value: JSValue,
        }

        unsafe extern "C" fn fin(_rt: *mut c_void, opaque: *mut c_void) {
            if !opaque.is_null() {
                drop(unsafe { Box::from_raw(opaque as *mut GenPayload) });
            }
        }

        unsafe extern "C" fn trace(gcx: *mut ZqGcTraceCtxS, opaque: *mut c_void) {
            let p = unsafe { &*(opaque as *const GenPayload) };
            unsafe {
                let _ = super::zapi_gc_mark(gcx, p.value.0);
            }
        }

        let _lock = REG_LOCK.lock().unwrap();

        let zq: *const ZqClassDef = Box::leak(Box::new(ZqClassDef {
            name: c"GenPayload".as_ptr() as *const c_char,
            parent_class: std::ptr::null(),
            finalize: Some(fin),
            gc_trace: Some(trace),
            call: None,
            call_arity: 0,
            proto_entries_len: 0,
            proto_entries: std::ptr::null(),
            static_entries_len: 0,
            static_entries: std::ptr::null(),
            instance_call: None,
        }));

        let mut rt = Runtime::create()?;
        let mut ctx = rt.create_context(ScopedContext::ECMA_CONTEXT_SETUP)?;
        let id = ctx.with_new_scope(|cx| unsafe {
            super::zapi_register_class(cx as *mut ScopedContext as ZqRawCtx, zq)
        });
        assert!(id >= 0, "class registration failed");

        let payload = Box::into_raw(Box::new(GenPayload {
            value: JSValue::UNDEFINED,
        }));

        ctx.with_root_scope(|mut cx| -> Result<(), i32> {
            let raw = unsafe {
                super::zapi_new_instance(
                    &mut cx as *mut ScopedContext as ZqRawCtx,
                    zq,
                    payload as *mut c_void,
                )
            };
            assert_ne!(
                raw,
                super::ZQ_API_TABLE.const_values[zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION],
                "instance creation failed for class {id}"
            );

            // Promote the rooted instance to the old generation.
            cx.rt_mut().gc_minor();

            // Simulate an extension write: a fresh, unrooted object goes into
            // the opaque payload without any write barrier.
            let young = cx.create_base_object()?;
            let node = young.gc_node_ptr();
            cx.remove_local(node);
            unsafe { (*payload).value = young.into() };

            cx.rt_mut().gc_minor();

            assert!(
                cx.rt()
                    .gc_heap()
                    .nodes(cx.rt().gc_part_id())
                    .any(|n| n == node),
                "young value written into an old zapi payload was collected by a minor"
            );
            Ok(())
        })?;
        Ok(())
    }

    /// create/instanceof/gc_trace/finalize, and one runtime's GC must not touch
    /// the other's objects.
    #[test]
    fn zapi_class_isolated_across_runtimes() -> Result<(), i32> {
        use std::ffi::{c_char, c_void};
        use std::sync::atomic::{AtomicUsize, Ordering};

        use zuqe_zapi::ffi::{ZqClassDef, ZqGcTraceCtxS, ZqRawCtx};

        use crate::{ClassID, Context};

        static FREED: Mutex<Vec<u32>> = Mutex::new(Vec::new());
        static TRACED: AtomicUsize = AtomicUsize::new(0);

        unsafe extern "C" fn fin(_rt: *mut c_void, opaque: *mut c_void) {
            if !opaque.is_null() {
                let p = unsafe { Box::from_raw(opaque as *mut DispPayload) };
                FREED.lock().unwrap().push(p.magic);
            }
        }
        unsafe extern "C" fn trace(_gcx: *mut ZqGcTraceCtxS, _opaque: *mut c_void) {
            TRACED.fetch_add(1, Ordering::SeqCst);
        }

        fn register_via_ffi(
            ctx: &mut Context<'_>,
            zq_ptr: *const ZqClassDef,
        ) -> Result<ClassID, i32> {
            let id = ctx.with_new_scope(|cx| unsafe {
                super::zapi_register_class(cx as *mut ScopedContext as ZqRawCtx, zq_ptr)
            });
            if id < 0 { Err(-1) } else { Ok(id as ClassID) }
        }

        let _lock = REG_LOCK.lock().unwrap();
        FREED.lock().unwrap().clear();
        TRACED.store(0, Ordering::SeqCst);

        // The extension-side class def (name literal lives in the binary).
        let zq = Box::leak(Box::new(ZqClassDef {
            name: c"MultiRt".as_ptr() as *const c_char,
            parent_class: std::ptr::null(),
            finalize: Some(fin),
            gc_trace: Some(trace),
            call: None,
            call_arity: 0,
            proto_entries_len: 0,
            proto_entries: std::ptr::null(),
            static_entries_len: 0,
            static_entries: std::ptr::null(),
            instance_call: None,
        }));
        let zq_ptr: *const ZqClassDef = zq;

        let mut rt_a = Runtime::create()?;
        // An extra class registered only in A shifts A's dynamic ids, so the
        // shared class necessarily lands on a *different* id in A than in B.
        let _only_a =
            rt_a.register_class_def(ClassDef::new("OnlyA", &[], None), std::ptr::null())?;
        let mut rt_b = Runtime::create()?;

        let mut ctx_a = rt_a.create_context(ScopedContext::ECMA_CONTEXT_SETUP)?;
        let mut ctx_b = rt_b.create_context(ScopedContext::ECMA_CONTEXT_SETUP)?;

        let id_a = register_via_ffi(&mut ctx_a, zq_ptr)?;
        let id_b = register_via_ffi(&mut ctx_b, zq_ptr)?;
        assert_ne!(id_a, id_b, "per-runtime dynamic ids must be independent");

        // Reverse lookup is per runtime: the shared extension pointer resolves
        // to each runtime's own id, and the class def is present in both.
        assert_eq!(rt_a.zapi_class_id_of(zq_ptr), Some(id_a));
        assert_eq!(rt_b.zapi_class_id_of(zq_ptr), Some(id_b));
        assert_eq!(rt_a.class_def(id_a).map(|d| d.name), Some("MultiRt"));
        assert_eq!(rt_b.class_def(id_b).map(|d| d.name), Some("MultiRt"));

        // Live instances (root scope) so each runtime's GC mark runs its own
        // gc_trace bridge.
        ctx_a.with_root_scope(|mut cx| -> Result<(), i32> {
            let o =
                cx.create_class_instance(JSValue::UNDEFINED, id_a, DispPayload { magic: 0x0A })?;
            assert_eq!(o.class_id(), id_a);
            Ok(())
        })?;
        ctx_b.with_root_scope(|mut cx| -> Result<(), i32> {
            let o =
                cx.create_class_instance(JSValue::UNDEFINED, id_b, DispPayload { magic: 0x0B })?;
            assert_eq!(o.class_id(), id_b);
            Ok(())
        })?;

        rt_a.gc_collect();
        rt_b.gc_collect();
        assert!(
            TRACED.load(Ordering::SeqCst) >= 2,
            "each runtime must run its own gc_trace bridge"
        );

        // Dead instances (child scope pops) collected by each runtime's GC.
        ctx_a.with_new_scope(|cx| {
            let _o =
                cx.create_class_instance(JSValue::UNDEFINED, id_a, DispPayload { magic: 0xCA })?;
            Ok::<(), i32>(())
        })?;
        ctx_b.with_new_scope(|cx| {
            let _o =
                cx.create_class_instance(JSValue::UNDEFINED, id_b, DispPayload { magic: 0xCB })?;
            Ok::<(), i32>(())
        })?;

        FREED.lock().unwrap().clear();
        rt_a.gc_collect();
        assert_eq!(
            FREED.lock().unwrap().as_slice(),
            &[0xCA],
            "A's GC must finalize only A's instance"
        );
        rt_b.gc_collect();
        let mut freed = FREED.lock().unwrap().clone();
        freed.sort_unstable();
        assert_eq!(
            freed.as_slice(),
            &[0xCA, 0xCB],
            "B's GC finalizes B's instance"
        );
        Ok(())
    }

    /// The module runtime-finalize hook fires exactly once when the runtime is
    /// torn down, with the runtime's own identity handle.
    #[test]
    fn zapi_runtime_finalize_fires_on_drop() -> Result<(), i32> {
        static FIN_CALLED: AtomicUsize = AtomicUsize::new(0);
        static FIN_ID: AtomicUsize = AtomicUsize::new(0);

        unsafe extern "C" fn fin(rt: *mut zuqe_zapi::ffi::ZqRuntime) {
            FIN_CALLED.fetch_add(1, Ordering::SeqCst);
            FIN_ID.store(rt as usize, Ordering::SeqCst);
        }

        let _lock = REG_LOCK.lock().unwrap();
        FIN_CALLED.store(0, Ordering::SeqCst);
        FIN_ID.store(0, Ordering::SeqCst);

        // ctx declared after rt drops first, so rt's finalize runs on scope exit.
        let mut rt = Runtime::create()?;
        let expected_id = rt.id();
        rt.zapi_register_module_finalizer(fin);
        // Registering the same hook twice for one runtime must dedupe.
        rt.zapi_register_module_finalizer(fin);
        assert_eq!(FIN_CALLED.load(Ordering::SeqCst), 0);

        drop(rt);
        assert_eq!(FIN_CALLED.load(Ordering::SeqCst), 1);
        assert_eq!(FIN_ID.load(Ordering::SeqCst), expected_id);
        Ok(())
    }

    /// `get_runtime` hands the extension the same identity the runtime-finalize
    /// hook receives.
    #[test]
    fn zapi_get_runtime_matches_runtime_id() -> Result<(), i32> {
        let _lock = REG_LOCK.lock().unwrap();
        let mut rt = Runtime::create()?;
        let expected = rt.id();
        let mut ctx = rt.create_context(ScopedContext::ECMA_CONTEXT_SETUP)?;

        let got = ctx.with_new_scope(|cx| unsafe {
            super::zapi_get_runtime(cx as *mut ScopedContext as zuqe_zapi::ffi::ZqRawCtx) as usize
        });

        assert_eq!(got, expected);
        Ok(())
    }

    /// A job cancelled by runtime teardown (never run to Done) releases its
    /// opaque `data` through the registered drop callback.
    #[test]
    fn zapi_job_drop_fn_fires_on_runtime_teardown() -> Result<(), i32> {
        static JOB_DROPPED: AtomicUsize = AtomicUsize::new(0);

        // Never completes: would be re-queued on a tick, but we never tick.
        unsafe extern "C" fn job_run(_data: *mut c_void, _env: zuqe_zapi::ffi::ZqRawCtx) -> i32 {
            1 // Block
        }
        unsafe extern "C" fn job_drop(data: *mut c_void) {
            JOB_DROPPED.fetch_add(1, Ordering::SeqCst);
            drop(unsafe { Box::from_raw(data as *mut u32) });
        }

        let _lock = REG_LOCK.lock().unwrap();
        JOB_DROPPED.store(0, Ordering::SeqCst);

        {
            let mut rt = Runtime::create()?;
            let mut ctx = rt.create_context(ScopedContext::ECMA_CONTEXT_SETUP)?;
            ctx.with_new_scope(|cx| {
                let data = Box::into_raw(Box::new(0xABCD_u32)).cast::<c_void>();
                unsafe {
                    super::zapi_add_job(
                        cx as *mut ScopedContext as zuqe_zapi::ffi::ZqRawCtx,
                        job_run,
                        job_drop,
                        data,
                        std::ptr::null(),
                        0,
                    );
                }
                Ok::<(), i32>(())
            })?;
            assert_eq!(JOB_DROPPED.load(Ordering::SeqCst), 0);
            // ctx drops first, then rt: teardown clears the job queue.
        }

        assert_eq!(JOB_DROPPED.load(Ordering::SeqCst), 1);
        Ok(())
    }

    static CALL_COUNT: AtomicUsize = AtomicUsize::new(0);
    static CALL_FLAGS: AtomicU32 = AtomicU32::new(0);

    unsafe extern "C" fn test_instance_call(_env: ZqRawCtx, info: *mut ZqCallInfoS) -> ZqRawValue {
        CALL_COUNT.fetch_add(1, Ordering::SeqCst);
        CALL_FLAGS.store(unsafe { (*info).flags } as u32, Ordering::SeqCst);
        unsafe { (*info).this }
    }

    /// `instance_call` is the instance [[Call]] hook: a plain `obj(...)` reaches
    /// it, the instance becomes `is_callable()`, and `flags` is not the `new` bit.
    #[test]
    fn instance_call_hook_runs_when_instance_is_called() -> Result<(), i32> {
        let _lock = REG_LOCK.lock().unwrap();
        CALL_COUNT.store(0, Ordering::SeqCst);
        CALL_FLAGS.store(0, Ordering::SeqCst);

        let zq = Box::leak(Box::new(ZqClassDef {
            name: c"CallableTest".as_ptr() as *const c_char,
            parent_class: std::ptr::null(),
            finalize: None,
            gc_trace: None,
            call: None,
            call_arity: 0,
            proto_entries_len: 0,
            proto_entries: std::ptr::null(),
            static_entries_len: 0,
            static_entries: std::ptr::null(),
            instance_call: Some(test_instance_call),
        }));

        let mut rt = Runtime::create()?;
        let mut ctx = rt.create_context(ScopedContext::ECMA_CONTEXT_SETUP)?;
        let class_id = ctx.with_new_scope(|cx| unsafe {
            super::zapi_register_class(cx as *mut ScopedContext as ZqRawCtx, zq)
        });
        assert!(class_id >= 0, "class registration failed");

        ctx.with_root_scope(|mut scope| {
            let env = &mut scope as *mut ScopedContext as ZqRawCtx;
            let raw = unsafe { super::zapi_new_instance(env, zq, std::ptr::null_mut()) };
            let Some(obj) = JSValue(raw, std::marker::PhantomData).as_object() else {
                panic!("instance creation failed");
            };
            assert!(
                obj.is_callable(),
                "an `instance_call` class instance must be callable"
            );

            let ret = obj.call(&mut scope, JSValue::UNDEFINED, &[JSValue::from(7.0)])?;
            assert!(ret.is_undefined(), "hook returns `this`, undefined here");
            Ok::<(), i32>(())
        })?;

        assert_eq!(CALL_COUNT.load(Ordering::SeqCst), 1, "hook must run once");
        assert_eq!(
            CALL_FLAGS.load(Ordering::SeqCst) & zuqe_zapi::ffi::ZQ_CALL_FLAG_CONSTRUCTOR as u32,
            0,
            "a plain call must not carry the constructor flag"
        );
        Ok(())
    }
}

/// Async-iterator lifecycle: `return()` retires the iterator without touching
/// the host data, and the host `drop_fn` fires exactly once when the last
/// reference goes away — including when GC, not `return()`, is what dropped it.
#[cfg(test)]
mod async_iterator_tests {
    use std::ffi::c_void;
    use std::rc::Rc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION;

    use crate::builtins::iterator::{AsyncIteratorFetcher, IterFetchStatus};
    use crate::{JSValue, Runtime, ScopedContext};

    use super::{ZQ_API_TABLE, ZapiFetcher};

    /// The three tests share process-wide counters; serialize them.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    static FETCH_CALLS: AtomicUsize = AtomicUsize::new(0);
    static DROP_CALLS: AtomicUsize = AtomicUsize::new(0);
    static RETURN_CALLS: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn test_fetch(
        _: super::ZqRawCtx,
        _: *mut c_void,
        out: *mut super::ZqRawValue,
    ) -> i32 {
        FETCH_CALLS.fetch_add(1, Ordering::SeqCst);
        unsafe { *out = JSValue::UNDEFINED.0 };
        0
    }

    unsafe extern "C" fn test_drop(_: *mut c_void) {
        DROP_CALLS.fetch_add(1, Ordering::SeqCst);
    }

    unsafe extern "C" fn test_return(
        env: super::ZqRawCtx,
        _: *mut c_void,
        value: super::ZqRawValue,
        out: *mut super::ZqRawValue,
    ) -> i32 {
        RETURN_CALLS.fetch_add(1, Ordering::SeqCst);
        let ctx = unsafe { super::ctx_from_env(env) };
        let promise = match crate::builtins::promise::Promise::from_resolve_value(
            ctx,
            JSValue(value, std::marker::PhantomData),
        ) {
            Ok(p) => p,
            Err(_) => return -1,
        };
        let value: JSValue = promise.into();
        unsafe { *out = value.0 };
        1
    }

    fn fetcher(return_fn: Option<zuqe_zapi::ffi::ZqAsyncIterReturnFn>) -> Rc<ZapiFetcher> {
        Rc::new(ZapiFetcher {
            fetch_fn: test_fetch,
            opaque: 1 as *mut c_void,
            trace_fn: None,
            drop_fn: test_drop,
            return_fn,
            closed: AtomicBool::new(false),
        })
    }

    #[test]
    fn close_stops_fetch_and_drop_fires_once() -> Result<(), i32> {
        let _lock = TEST_LOCK.lock().unwrap();
        FETCH_CALLS.store(0, Ordering::SeqCst);
        DROP_CALLS.store(0, Ordering::SeqCst);

        let mut rt = Runtime::create()?;
        let mut ctx = rt.create_context(|cx| {
            ScopedContext::ECMA_CONTEXT_SETUP(cx)?;
            Ok(())
        })?;

        ctx.with_root_scope(|mut scope| {
            let fetcher = fetcher(None);

            assert!(matches!(
                fetcher.try_fetch(&mut scope),
                Ok(IterFetchStatus::Value(_))
            ));
            assert_eq!(FETCH_CALLS.load(Ordering::SeqCst), 1);

            fetcher.close();
            assert!(matches!(
                fetcher.try_fetch(&mut scope),
                Ok(IterFetchStatus::Done)
            ));
            assert_eq!(
                FETCH_CALLS.load(Ordering::SeqCst),
                1,
                "a retired iterator must not call fetch_fn"
            );

            // An in-flight `next()` job holds its own `Rc` clone: the host data
            // must survive the retirement until that clone is gone.
            let inflight = fetcher.clone();
            drop(fetcher);
            assert_eq!(DROP_CALLS.load(Ordering::SeqCst), 0);
            drop(inflight);
            assert_eq!(
                DROP_CALLS.load(Ordering::SeqCst),
                1,
                "drop_fn must fire once"
            );
        });
        Ok(())
    }

    /// GC, not `return()`, is what drops an abandoned iterator: the payload's
    /// `Rc<ZapiFetcher>` must forward that to `drop_fn`.
    #[test]
    fn gc_drops_host_iterator_once() -> Result<(), i32> {
        let _lock = TEST_LOCK.lock().unwrap();
        FETCH_CALLS.store(0, Ordering::SeqCst);
        DROP_CALLS.store(0, Ordering::SeqCst);

        let mut rt = Runtime::create()?;
        let mut ctx = rt.create_context(|cx| {
            ScopedContext::ECMA_CONTEXT_SETUP(cx)?;
            Ok(())
        })?;

        ctx.with_new_scope(|cx| {
            let env = cx as *mut ScopedContext as super::ZqRawCtx;
            let raw = unsafe {
                super::zapi_new_async_iterator(
                    env,
                    test_fetch,
                    None,
                    test_drop,
                    None,
                    1 as *mut c_void,
                )
            };
            assert_ne!(
                raw, ZQ_API_TABLE.const_values[ZQ_CONST_VALUE_SLOT_EXCEPTION],
                "iterator creation failed"
            );
            assert_eq!(
                DROP_CALLS.load(Ordering::SeqCst),
                0,
                "dropped during creation"
            );
            Ok::<(), i32>(())
        })?;

        assert_eq!(
            DROP_CALLS.load(Ordering::SeqCst),
            0,
            "scope-local iterator must stay alive"
        );
        rt.gc_collect();
        assert_eq!(
            DROP_CALLS.load(Ordering::SeqCst),
            1,
            "GC must release the host iterator exactly once"
        );
        Ok(())
    }

    #[test]
    fn custom_return_promise_replaces_the_default_result() -> Result<(), i32> {
        let _lock = TEST_LOCK.lock().unwrap();
        RETURN_CALLS.store(0, Ordering::SeqCst);

        let mut rt = Runtime::create()?;
        let mut ctx = rt.create_context(|cx| {
            ScopedContext::ECMA_CONTEXT_SETUP(cx)?;
            Ok(())
        })?;

        ctx.with_root_scope(|mut scope| {
            let fetcher = fetcher(Some(test_return));

            assert!(
                fetcher.on_return(&mut scope, JSValue::UNDEFINED)?.is_some(),
                "return_fn's Promise must replace the default {{value, done: true}}"
            );
            assert_eq!(RETURN_CALLS.load(Ordering::SeqCst), 1);

            fetcher.close();
            assert!(
                fetcher.on_return(&mut scope, JSValue::UNDEFINED)?.is_none(),
                "a retired iterator must not invoke the hook again"
            );
            assert_eq!(RETURN_CALLS.load(Ordering::SeqCst), 1);
            Ok::<(), i32>(())
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod promise_job_poll_tests {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use zuqe_zapi::ffi::{ZQ_CONST_VALUE_SLOT_EXCEPTION, ZQ_JOB_PENDING, ZQ_JOB_RESOLVE};

    use crate::{JSValue, Runtime, ScopedContext};

    use super::{ZQ_API_TABLE, ZqRawCtx, ZqRawValue, zapi_create_promise_with_job};

    static POLL_CALLS: AtomicUsize = AtomicUsize::new(0);
    static DROP_CALLS: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn test_poll(_: ZqRawCtx, _: *mut c_void, out: *mut ZqRawValue) -> i32 {
        assert_eq!(
            DROP_CALLS.load(Ordering::SeqCst),
            0,
            "the extension's poll state was released while the job was still polling"
        );
        if POLL_CALLS.fetch_add(1, Ordering::SeqCst) == 0 {
            return ZQ_JOB_PENDING;
        }
        unsafe { *out = JSValue::UNDEFINED.0 };
        ZQ_JOB_RESOLVE
    }

    unsafe extern "C" fn test_drop(_: *mut c_void) {
        DROP_CALLS.fetch_add(1, Ordering::SeqCst);
    }

    /// The guard owning the extension's poll state must live exactly as long as
    /// the queued job. Reading only the `poll` / `data` fields used to let
    /// disjoint closure capture take those two scalars, so the guard was dropped
    /// when `zapi_create_promise_with_job` returned — freeing the extension's
    /// state before the first tick and leaving the job to poll freed memory
    /// (UAF; observed as a crash on macOS and a wedged event loop on Windows).
    #[test]
    fn poll_state_is_dropped_with_the_job() -> Result<(), i32> {
        POLL_CALLS.store(0, Ordering::SeqCst);
        DROP_CALLS.store(0, Ordering::SeqCst);

        let mut rt = Runtime::create()?;
        let mut ctx = rt.create_context(|cx| {
            ScopedContext::ECMA_CONTEXT_SETUP(cx)?;
            Ok(())
        })?;

        ctx.with_new_scope(|cx| {
            let env = cx as *mut ScopedContext as ZqRawCtx;
            let raw = unsafe {
                zapi_create_promise_with_job(
                    env,
                    zuqe_zapi::ffi::ZQ_PROMISE_KEEPALIVE_ALWAYS,
                    test_poll,
                    test_drop,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    0,
                )
            };
            assert_ne!(
                raw, ZQ_API_TABLE.const_values[ZQ_CONST_VALUE_SLOT_EXCEPTION],
                "promise_with_job creation failed"
            );
            Ok::<(), i32>(())
        })?;

        assert_eq!(
            DROP_CALLS.load(Ordering::SeqCst),
            0,
            "the poll state was released when the creating call returned"
        );

        rt.tick();
        assert_eq!(POLL_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(
            DROP_CALLS.load(Ordering::SeqCst),
            0,
            "the poll state was released while the job was still queued"
        );

        rt.tick();
        assert_eq!(POLL_CALLS.load(Ordering::SeqCst), 2);
        assert_eq!(
            DROP_CALLS.load(Ordering::SeqCst),
            1,
            "the poll state must be released exactly once when the job ends"
        );

        rt.tick();
        assert_eq!(
            DROP_CALLS.load(Ordering::SeqCst),
            1,
            "the poll state was released more than once"
        );
        Ok(())
    }
}

/// The host creates the result slot together with the Promise and hands the
/// producer handle back through the out slot. A commit through that handle must
/// settle the Promise, and the convert callback owns the committed payload.
#[cfg(test)]
mod promise_result_slot_tests {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use zuqe_zapi::ffi::{ZQ_CONST_VALUE_SLOT_EXCEPTION, ZQ_PROMISE_KEEPALIVE_ALWAYS};

    use crate::builtins::promise::{Promise, PromiseState};
    use crate::{JSValue, Runtime, ScopedContext, TickStatus};

    use super::{
        ZQ_API_TABLE, ZqRawCtx, ZqRawValue, ZqResultSlotS, zapi_create_promise_with_result_slot,
        zapi_result_slot_commit, zapi_result_slot_drop,
    };

    static CONVERT_CALLS: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn convert_i32(
        _env: ZqRawCtx,
        _data: *mut c_void,
        payload: *mut c_void,
    ) -> ZqRawValue {
        CONVERT_CALLS.fetch_add(1, Ordering::SeqCst);
        let v = unsafe { *Box::from_raw(payload as *mut i32) };
        JSValue::from(v).0
    }

    unsafe extern "C" fn drop_convert(_data: *mut c_void) {}

    #[test]
    fn zapi_create_promise_with_result_slot_returns_producer_handle() -> Result<(), i32> {
        CONVERT_CALLS.store(0, Ordering::SeqCst);

        let mut rt = Runtime::create()?;
        let mut ctx = rt.create_context(ScopedContext::ECMA_CONTEXT_SETUP)?;

        let (promise, slot) = ctx.with_root_scope(|mut cx| {
            let env = &mut cx as *mut ScopedContext as ZqRawCtx;
            let mut out_slot: *mut ZqResultSlotS = std::ptr::null_mut();
            let raw = unsafe {
                zapi_create_promise_with_result_slot(
                    env,
                    ZQ_PROMISE_KEEPALIVE_ALWAYS,
                    convert_i32,
                    drop_convert,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    0,
                    &mut out_slot,
                )
            };
            assert_ne!(
                raw,
                ZQ_API_TABLE.const_values[ZQ_CONST_VALUE_SLOT_EXCEPTION]
            );
            assert!(
                !out_slot.is_null(),
                "success must return the producer handle"
            );
            let promise =
                Promise::try_from(JSValue(raw, std::marker::PhantomData)).map_err(|_| -1)?;
            Ok::<_, i32>((promise, out_slot))
        })?;

        // Producer side: commit, then release the handle. The convert callback
        // takes ownership of the payload, so no drop hook is needed.
        let payload = Box::into_raw(Box::new(7_i32)).cast::<c_void>();
        assert_eq!(
            unsafe { zapi_result_slot_commit(slot, payload, None) },
            0,
            "the fresh slot must accept the commit"
        );
        unsafe { zapi_result_slot_drop(slot) };

        while matches!(rt.tick(), TickStatus::Progress) {}

        assert_eq!(CONVERT_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(promise.state(), PromiseState::Fulfilled);
        assert_eq!(promise.result(), JSValue::from(7));
        Ok(())
    }
}
