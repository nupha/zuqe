// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

use std::{
    collections::HashMap,
    ffi::CString,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

use libloading::Library;
use zuqe_zapi::ffi::{
    ZQ_ABI_VERSION, ZQ_API_VERSION, ZQ_CONST_VALUE_SLOT_EXCEPTION, ZQ_FIELD_BOOL, ZQ_FIELD_CLASS,
    ZQ_FIELD_FLOAT, ZQ_FIELD_FUNC, ZQ_FIELD_GETSET, ZQ_FIELD_INT, ZQ_FIELD_STR, ZQ_FIELD_UNDEFINED,
    ZQ_FIELD_VALUE, ZqApi, ZqBodyFn, ZqCallInfoS, ZqFieldDef, ZqModuleInfo, ZqModuleRegisterFn,
    ZqRawCtx, ZqRawValue, packed_abi_version, packed_api_version,
};

use crate::{JSValue, ModuleDef, ScopedContext, class::ClassID, function::Callback};

use super::stub::{ZQ_ABI_MIN, ZQ_API_MIN, ZQ_API_TABLE, zq_to_js_prop_flags};

/// A zapi extension dylib, loaded at most once per process and kept mapped for
/// the whole process lifetime.
///
/// Raw pointers the host hands out or stores (`ZqClassDef*`, `ZqFieldDef`
/// entries, extension function pointers, name strings, the module path) point
/// into this mapping, so unloading it would leave dangling pointers. The same
/// `ZqClassDef` static is shared by every runtime that imports the extension;
/// each runtime registers it independently into its own dynamic class table.
struct ExtLib {
    lib: Library,
    /// Canonicalized filesystem path handed to the extension via `module_path()`.
    path: CString,
}

/// Process-level extension library cache. Keyed by canonicalized path; every
/// dylib is `Library::new`-ed and leaked at most once. `abs_path` is already
/// simplified by the caller.
fn load_ext_lib(abs_path: &Path) -> Result<&'static ExtLib, String> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, &'static ExtLib>>> = OnceLock::new();

    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = cache.lock().unwrap();

    if let Some(entry) = map.get(abs_path) {
        return Ok(entry);
    }

    // Resolve the extension's dependencies from its own directory first, not
    // from the host executable's directory.
    #[cfg(windows)]
    let lib: Library = unsafe {
        use libloading::os::windows::{
            LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
            Library as WinLibrary,
        };
        WinLibrary::load_with_flags(
            abs_path,
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        )
        .map(Into::into)
    }
    .map_err(|e| format!("could not load library '{}': {e}", abs_path.display()))?;

    #[cfg(not(windows))]
    let lib = unsafe { Library::new(abs_path) }
        .map_err(|e| format!("could not load library '{}': {e}", abs_path.display()))?;

    // The extension's own load path, as `module_path()` and `__file__` report it.
    let path = CString::new(abs_path.to_string_lossy().as_ref())
        .map_err(|e| format!("invalid extension path '{}': {e}", abs_path.display()))?;

    // Leak one entry per dylib per process: it must outlive every runtime that
    // imports the extension.
    let entry: &'static ExtLib = Box::leak(Box::new(ExtLib { lib, path }));
    map.insert(abs_path.to_path_buf(), entry);

    Ok(entry)
}

/// Translate a `ZqFieldDef` array into engine `FieldDef` entries (methods,
/// accessors, and constant data props), for class prototypes/constructors.
pub(crate) fn push_class_fields(
    ctx: &mut ScopedContext,
    entries: &mut Vec<crate::FieldDef>,
    fields: &[ZqFieldDef],
) -> Result<(), i32> {
    for f in fields {
        let name = f
            .name_str()
            .ok_or_else(|| ctx.throw_internal_error("zapi class member has no name"))?;

        // Lives in the extension's static data (dylib kept mapped for the whole
        // process), so no per-runtime copy/leak is needed.
        let name: &'static str = unsafe { super::ext_str_static(name) };
        // Attribute bits come from the FFI; translate them bit-by-bit so
        // `ZQ_PROP_*` values stay decoupled from engine `JS_PROP_*` bits.
        let prop_flags = zq_to_js_prop_flags(f.prop_flags);

        match f.kind {
            ZQ_FIELD_FUNC => {
                let Some(body) = f.body else {
                    continue;
                };
                let (_, token) = register_zapi_func_magic(ctx, body, f.magic);
                entries.push(crate::FieldDef::FUNC(
                    name,
                    f.arity,
                    zapi_trampoline_fn,
                    token as i16,
                ));
            }
            ZQ_FIELD_GETSET => {
                let magic = if let Some(body) = f.get.or(f.set) {
                    let (_, token) = register_zapi_func_magic(ctx, body, f.magic);
                    token as i16
                } else {
                    continue;
                };
                entries.push(crate::FieldDef::GETSET(
                    name,
                    f.get
                        .map(|_| zapi_trampoline_fn as crate::function::GetterFn),
                    f.set
                        .map(|_| zapi_trampoline_fn as crate::function::SetterFn),
                    magic,
                ));
            }
            ZQ_FIELD_STR => {
                let s = if f.str_val.is_null() {
                    ""
                } else {
                    unsafe { std::ffi::CStr::from_ptr(f.str_val) }
                        .to_str()
                        .map_err(|_| -1)?
                };
                let s: &'static str = unsafe { super::ext_str_static(s) };
                entries.push(crate::FieldDef::STR(name, s, prop_flags));
            }
            ZQ_FIELD_INT => {
                entries.push(crate::FieldDef::INT32(name, f.i64_val as i32, prop_flags));
            }
            ZQ_FIELD_FLOAT => {
                entries.push(crate::FieldDef::FLOAT64(name, f.f64_val, prop_flags));
            }
            ZQ_FIELD_BOOL => {
                entries.push(crate::FieldDef::BOOL(name, f.u8_val != 0, prop_flags));
            }
            ZQ_FIELD_UNDEFINED => {
                entries.push(crate::FieldDef::UNDEFINED(name, prop_flags));
            }
            _ => {
                return Err(ctx.throw_internal_error(&format!(
                    "zapi class member '{name}': unsupported kind {}",
                    f.kind
                )));
            }
        }
    }
    Ok(())
}

// ──────────────────────────────────────
// Thunk
// ──────────────────────────────────────

/// 通用 zapi 跳板函数：从 `cc.magic()` 读取 token，在 RuntimeImpl 的
/// `zapi_body_registry` 中查找对应的扩展 body 及其用户 magic。
pub(crate) fn zapi_trampoline_fn(
    ctx: &mut ScopedContext,
    cc: crate::function::CallContext,
) -> crate::JSResult {
    let serial = cc.magic();
    let (body, user_magic) = match ctx
        .rt()
        .zapi_body_registry
        .lock()
        .unwrap()
        .get(&serial)
        .copied()
    {
        Some((b, m)) => (b, m),
        None => return Err(-1),
    };

    let args: Vec<ZqRawValue> = cc.arguments().iter().map(|v| v.0).collect();
    let mut call_info = ZqCallInfoS {
        target: 0,
        this: cc.this().0,
        argv: args.as_ptr(),
        argc: args.len(),
        magic: user_magic,
        flags: 0,
    };

    let env = ctx as *mut ScopedContext as ZqRawCtx;
    let result = unsafe { body(env, &mut call_info as *mut _) };
    if result == ZQ_API_TABLE.const_values[ZQ_CONST_VALUE_SLOT_EXCEPTION] {
        Err(-1)
    } else {
        Ok(crate::JSValue(result, std::marker::PhantomData))
    }
}

/// Register an extension body in the runtime's serial registry and return its
/// token (the engine `magic`). The token is what a trampoline reads back to
/// recover the body and its user magic.
pub(crate) fn register_zapi_body(ctx: &mut ScopedContext, body: ZqBodyFn, magic: i32) -> i32 {
    let rt = ctx.rt_mut();
    let token = rt
        .zapi_next_serial
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    rt.zapi_body_registry
        .lock()
        .unwrap()
        .insert(token, (body, magic));
    token
}

/// 同 `register_zapi_func`，但显式指定用户 magic。
pub(crate) fn register_zapi_func_magic(
    ctx: &mut ScopedContext,
    body: unsafe extern "C" fn(env: ZqRawCtx, info: *mut ZqCallInfoS) -> ZqRawValue,
    magic: i32,
) -> (Callback, i32) {
    let token = register_zapi_body(ctx, body, magic);
    (Callback::Func(zapi_trampoline_fn), token)
}

/// 将 zapi 扩展的 body FFI 入口包装为 zuqe 引擎的 `Callback`。
///
/// 因为 `CallbackFn = fn(...)` 是函数指针（无法捕获环境），该宏为每次调用
/// 生成一个独立的跳板函数，将 `body` 编译时内联到函数体中。
///
/// 使用方式：
/// ```ignore
/// let cb = zapi_make_thunk!(my_body);
/// ```
#[macro_export]
macro_rules! zapi_make_thunk {
    ($body:expr) => {{
        use $crate::{JSResult, JSValue, ScopedContext, function::CallContext};

        fn trampoline(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
            let mut env = $crate::zapi::host::env_from_scoped(ctx);
            let raw_args: Vec<u64> = cc.arguments().iter().map(|v| v.0).collect();
            let mut info = zuqe_zapi::ffi::ZqCallInfoS {
                target: 0,
                this: cc.this().0,
                argv: raw_args.as_ptr(),
                argc: cc.length(),
                magic: 0,
                flags: 0,
            };
            let result = unsafe { ($body)(&mut env, &mut info) };
            if result
                == $crate::zapi::stub::ZQ_API_TABLE.const_values
                    [zuqe_zapi::ffi::ZQ_CONST_VALUE_SLOT_EXCEPTION]
            {
                Err(-1)
            } else {
                Ok(JSValue(result, std::marker::PhantomData))
            }
        }
        $crate::function::Callback::Func(trampoline)
    }};
}

impl<'a> ScopedContext<'a> {
    /// Load a zapi extension cdylib and register its exports as a native module.
    ///
    /// `path` is the filesystem path to the `.dylib`/`.so`/`.dll` file.
    ///
    /// Steps:
    /// 1. dlopen the library, resolve `zq_module_register`
    /// 2. Lazy-init Runtime's `ZqApi` table (created once, shared across extensions)
    /// 3. Call `zq_module_register` → extension returns its `ZqModuleInfo`
    ///    (exports + init)
    /// 4. Register classes declared as `ZQ_FIELD_CLASS` (ctors live in `class_slots`)
    /// 5. Return a `ModuleDef` whose exports (classes + functions + values) are
    ///    published to the module namespace at evaluation time, after the optional
    ///    module init hook runs, matching standard ESM semantics
    ///    (`import { X } from '...'` / `import * as m from '...'`).
    pub fn load_zapi_extension(&mut self, path: &std::path::Path) -> Result<ModuleDef, i32> {
        // `canonicalize()` resolves symlinks and junctions, so a specifier that merely
        // *looks* local cannot smuggle in a remote target; on Windows it also
        // resolves a drive letter mapped to a share. The two `#[cfg(windows)]`
        // steps below reduce that to a plain local path: reject a share, drop the
        // `\\?\` prefix. Everything after this deals in one path form.
        let abs_path = path.canonicalize().map_err(|e| {
            self.throw_reference_error(&format!(
                "could not resolve extension path '{}': {e}",
                path.display()
            ))
        })?;

        #[cfg(windows)]
        let abs_path = {
            if crate::module::is_unc(&abs_path) {
                return Err(self.throw_reference_error(&format!(
                    "extension '{}' is on a network share; only local extensions can be loaded",
                    path.display()
                )));
            }
            crate::module::simplified_path(&abs_path)
        };

        // dlopen-ed (and kept mapped) at most once per process, so every runtime
        // that imports it shares the same `ZqClassDef` statics and pointers.
        let ext = load_ext_lib(&abs_path).map_err(|e| self.throw_reference_error(&e))?;

        let module_register_fn: libloading::Symbol<ZqModuleRegisterFn> =
            unsafe { ext.lib.get(c"zq_module_register") }.map_err(|_| {
                self.throw_reference_error(&format!(
                    "could not find zq_module_register in '{}'",
                    abs_path.display()
                ))
            })?;

        // Only build the URL after the library has loaded successfully.
        let file_url = crate::path_to_url(abs_path.to_str().unwrap_or("")).map_err(|_| {
            self.throw_reference_error(&format!(
                "could not convert path to URL: {}",
                abs_path.display()
            ))
        })?;

        let api: &ZqApi = &ZQ_API_TABLE;
        let api_ptr = api as *const ZqApi as *mut ZqApi;

        // Hand the extension its own load path before registration (dlopen-filename
        // pattern): extensions locate sibling resources relative to it via
        // `zuqe_zapi::module_path()`.
        //
        // Ownership: the `CString` is owned by the process-level `ExtLib` cache
        // entry, which lives for the whole process. The extension stores this
        // pointer in its own static (`module_path()` promises `&'static str`)
        // and may read it at any later point, so it must not be freed.
        //
        // The extension returns a pointer to its own `ZqModuleInfo` (a static in
        // the dylib); the host only reads it, so nothing here is host-allocated
        // and an extension cannot write past the host's knowledge. The table
        // size is passed explicitly: the extension refuses without dereferencing
        // a table whose layout differs from what it was built against.
        let info_ptr =
            unsafe { module_register_fn(api_ptr, std::mem::size_of::<ZqApi>(), ext.path.as_ptr()) };
        if info_ptr.is_null() {
            return Err(self.throw_reference_error(&format!(
                "module '{file_url}': the extension refused this host's ZqApi table layout (zq_module_register returned null)"
            )));
        }
        // Read the version word before forming a `&ZqModuleInfo`: that reference
        // requires the entire struct, and an extension built against an older
        // ABI may have a shorter descriptor. `version` is the first field, so a
        // single `u32` read is all it takes to gate.
        //
        // SAFETY: `info_ptr` is non-null (checked above) and points at the
        // first field of the extension's descriptor, a `u32`.
        let packed_version = unsafe { std::ptr::read(info_ptr.cast::<u32>()) };

        // Validate ABI compatibility
        let ext_abi = packed_abi_version(packed_version);
        if !(ZQ_ABI_MIN..=ZQ_ABI_VERSION).contains(&ext_abi) {
            return Err(self.throw_reference_error(&format!(
                "module '{file_url}': zapi ABI version {ext_abi} mismatch (expect {ZQ_ABI_MIN} - {ZQ_ABI_VERSION})"
            )));
        }

        // Validate API capability
        let ext_api = packed_api_version(packed_version);
        if !(ZQ_API_MIN..=ZQ_API_VERSION).contains(&ext_api) {
            return Err(self.throw_reference_error(&format!(
                "module '{file_url}': zapi API version {ext_api} mismatch (expect {ZQ_API_MIN} - {ZQ_API_VERSION})"
            )));
        }

        // Safe to view the descriptor only now that the gate admitted this ABI.
        //
        // SAFETY: the descriptor lives in the mapped dylib for the process
        // lifetime, is written once during registration (which has returned),
        // and its ABI is one this build decodes.
        let md_info: &ZqModuleInfo = unsafe { &*info_ptr };

        // Safe to read only now, after the gate admitted this ABI.
        let module_version = md_info.module_version_str().unwrap_or("unknown");

        // Pre-pass: snapshot the exports and register every CLASS field (host
        // needs the class registered before module evaluation). The `ZqFieldDef`
        // array lives in the extension's static data and the dylib stays mapped
        // for the whole process, so names/pointers stay valid.
        //
        // Decode contract (ABI dispatch): everything below reads extension
        // memory through this build's layouts, which is only sound because the
        // gate above admitted `ext_abi` alone. If `ZQ_ABI_MIN` ever falls below
        // `ZQ_ABI_VERSION`, each admitted ABI needs its own `ZqClassDef` decoder
        // here — `register_class` is a process-wide table entry with no caller
        // ABI, so a translation must happen at this point, not inside it.
        let register_class = api.register_class;
        let fields: Vec<ZqFieldDef> = md_info.exports().to_vec();
        let mut class_ids: Vec<ClassID> = Vec::new();
        let mut export_names: Vec<String> = Vec::new();

        for def in &fields {
            let name = def
                .name_str()
                .ok_or_else(|| self.throw_type_error("invalid export name in zapi module"))?;
            if def.kind == ZQ_FIELD_CLASS {
                if def.class_def.is_null() {
                    return Err(self.throw_reference_error(&format!(
                        "zapi module '{file_url}' (version {module_version}): class export '{name}' has no class def"
                    )));
                }
                let env = self as *mut ScopedContext as ZqRawCtx;
                let r = unsafe { register_class(env, def.class_def) };
                if r < 0 {
                    return Err(self.throw_reference_error(&format!(
                        "zapi module '{file_url}' (version {module_version}): failed to register class '{name}'"
                    )));
                }
                class_ids.push(r as ClassID);
            }
            if !export_names.iter().any(|n| n == name) {
                export_names.push(name.to_string());
            }
        }

        // Inject `__file__` — the canonical load path as a plain string —
        // into the module namespace (Python `__file__` semantics) unless the
        // extension exports its own (author wins). Host-side so prebuilt
        // extensions get it without recompiling. Same value as
        // `zuqe_zapi::module_path()`.

        // Disabled for now — may be re-enabled later. Rust-side extensions
        // locate bundled resources via `zuqe_zapi::module_path()` instead.
        // let inject_file = !export_names.iter().any(|n| n == "__file__");
        // if inject_file {
        //     export_names.push("__file__".to_string());
        // }
        // let module_path_str = abs_path.to_string_lossy().into_owned();
        // let module_path_clone = module_path_str.clone();

        let init_ptr = md_info.init;
        let runtime_finalize = md_info.runtime_finalize;

        // Module init runs at evaluation time, after the export VarRefs exist:
        // run the extension's init hook first (module-load setup), then publish
        // each field (function / class ctor / value / constant) to the module
        // namespace instead of `globalThis`.
        let init_fn = move |ctx: &mut ScopedContext, md: &ModuleDef| -> Result<(), i32> {
            // Bind the extension's runtime-finalize hook to this runtime (once;
            // deduped by pointer). It runs when the runtime is torn down.
            if let Some(fin) = runtime_finalize {
                ctx.rt_mut().zapi_register_module_finalizer(fin);
            }

            if let Some(init_f) = init_ptr {
                let env = ctx as *mut ScopedContext as ZqRawCtx;
                if unsafe { init_f(env) } != 0 {
                    return Err(ctx.throw_internal_error("zapi module init failed"));
                }
            }

            let mut class_iter = class_ids.iter();
            for def in &fields {
                let name = def
                    .name_str()
                    .ok_or_else(|| ctx.throw_internal_error("zapi module export has no name"))?;
                let class_id = if def.kind == ZQ_FIELD_CLASS {
                    class_iter.next().copied()
                } else {
                    None
                };
                let value = eval_field_value(ctx, def, class_id)?;
                set_module_export(ctx, md, name, value)?;
            }

            // Disabled for now — may be re-enabled later (see `__file__`
            // injection above, commented out).
            // if inject_file {
            //     // export `__file__` field
            //     let sr = ctx
            //         .create_string_from_utf8(module_path_clone.as_bytes().to_vec())
            //         .map_err(|_| -1)?;
            //     set_module_export(ctx, md, "__file__", crate::JSValue::make_string(sr))?;
            // }

            Ok(())
        };

        // Register under the canonical `file://` URL of the dylib (not the
        // extension-declared module name): module resolution keys `loaded_modules`
        // by the canonicalized URL, and dlopen is file-based — one file loaded once.
        ModuleDef::create(
            self,
            file_url.as_str(),
            export_names.iter().map(String::as_str),
            init_fn,
        )
    }
}

/// Evaluate a `ZqFieldDef` to a JS value for a module-namespace export.
/// `class_id` is the registered `ClassID` for `ZQ_FIELD_CLASS` fields.
fn eval_field_value(
    ctx: &mut ScopedContext,
    def: &ZqFieldDef,
    class_id: Option<ClassID>,
) -> Result<JSValue, i32> {
    match def.kind {
        ZQ_FIELD_FUNC => {
            let body = def.body.ok_or(-1)?;
            let (cb, token) = register_zapi_func_magic(ctx, body, def.magic);
            let name = def.name_str().unwrap_or("");
            let fn_obj = ctx.create_native_function(cb, name, def.arity, token as i16)?;
            Ok(fn_obj.into())
        }
        ZQ_FIELD_CLASS => {
            let cid = class_id.ok_or(-1)?;
            let Some(ctor) = ctx.class_slots[cid as usize].ctor else {
                return Err(ctx.throw_internal_error("zapi class export has no constructor"));
            };
            Ok(ctor.into())
        }
        ZQ_FIELD_VALUE => {
            let value_fn = def.value_fn.ok_or(-1)?;
            let env = ctx as *mut ScopedContext as ZqRawCtx;
            let mut out: ZqRawValue = 0;
            if unsafe { value_fn(env, &mut out) } != 0 {
                return Err(ctx.throw_internal_error(&format!(
                    "zapi module export '{}' failed",
                    def.name_str().unwrap_or("<unnamed>")
                )));
            }
            Ok(JSValue(out, std::marker::PhantomData))
        }
        ZQ_FIELD_STR => {
            let bytes = if def.str_val.is_null() {
                Vec::new()
            } else {
                unsafe { std::ffi::CStr::from_ptr(def.str_val) }
                    .to_bytes()
                    .to_vec()
            };
            let sr = ctx.create_string_from_utf8(bytes).map_err(|_| -1)?;
            Ok(crate::JSValue::make_string(sr))
        }
        ZQ_FIELD_INT => Ok(crate::JSValue::from(def.i64_val as i32)),
        ZQ_FIELD_FLOAT => Ok(crate::JSValue::from(def.f64_val)),
        ZQ_FIELD_BOOL => {
            if def.u8_val != 0 {
                Ok(crate::JSValue::TRUE)
            } else {
                Ok(crate::JSValue::FALSE)
            }
        }
        ZQ_FIELD_UNDEFINED => Ok(crate::JSValue::UNDEFINED),
        _ => Err(ctx.throw_internal_error(&format!(
            "zapi module export '{}': unsupported kind {}",
            def.name_str().unwrap_or("<unnamed>"),
            def.kind
        ))),
    }
}

/// Set one module export binding to `value` during native module init.
fn set_module_export(
    ctx: &mut ScopedContext,
    md: &ModuleDef,
    name: &str,
    value: JSValue,
) -> Result<(), i32> {
    let atom = crate::function::prop_str_to_atom(ctx, name)?;
    let Some(me) = md.find_export(atom) else {
        return Err(
            ctx.throw_internal_error(&format!("zapi module: export '{name}' is not declared"))
        );
    };
    let crate::module::ExportType::JS_EXPORT_TYPE_LOCAL {
        var_ref: Some(mut vr),
        ..
    } = me.export_type()
    else {
        return Err(ctx.throw_internal_error(&format!(
            "zapi module: export '{name}' has no local binding"
        )));
    };
    vr.set_value(&mut ctx.rt_ptr(), value);
    Ok(())
}
