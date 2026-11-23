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
    ZQ_FIELD_VALUE, ZQ_MODULE_ABI_SYMBOL, ZQ_MODULE_REGISTER_SYMBOL, ZqApi, ZqBodyFn, ZqCallInfoS,
    ZqFieldDef, ZqModuleInfo, ZqModuleRegisterFn, ZqRawCtx, ZqRawValue, packed_abi_version,
    packed_api_version,
};

use crate::{JSValue, ModuleDef, ScopedContext, class::ClassID, function::Callback};

use super::stub::{ZQ_ABI_MIN, ZQ_API_MIN, ZQ_API_TABLE, zq_to_js_prop_flags};

/// A zapi extension dylib, loaded once per process and never unloaded.
///
/// Every pointer the host stores or hands out — class defs, field entries,
/// function pointers, name strings, the module path — points into this mapping,
/// so unloading it would dangle them. The extension's `ZqClassDef`s are shared
/// by every importing runtime; each registers them into its own class table.
struct ExtLib {
    lib: Library,
    /// The canonical path handed to the extension via `module_path()`.
    path: CString,
}

/// Process-level extension cache: keyed by canonical path, each dylib loaded and
/// leaked at most once. `abs_path` is already simplified by the caller.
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

    // The extension's own load path, as `module_path()` reports it.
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

        // Points into the extension's static data; the dylib stays mapped for the
        // process lifetime, so no copy is needed.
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

/// Trampoline for extension function bodies: takes its token from `cc.magic()`
/// and looks up the body and its user magic in `zapi_body_registry`.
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

/// Register an extension function body with its user magic and return the engine
/// callback plus the registry token.
pub(crate) fn register_zapi_func_magic(
    ctx: &mut ScopedContext,
    body: unsafe extern "C" fn(env: ZqRawCtx, info: *mut ZqCallInfoS) -> ZqRawValue,
    magic: i32,
) -> (Callback, i32) {
    let token = register_zapi_body(ctx, body, magic);
    (Callback::Func(zapi_trampoline_fn), token)
}

/// Wrap an extension body FFI entry point as an engine `Callback`.
///
/// `CallbackFn` is a plain function pointer with no environment, so the macro
/// generates a dedicated trampoline per use and inlines `body` into it.
///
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
    /// 1. dlopen the library and gate on its `zq_module_abi` marker
    /// 2. Resolve `zq_module_register` and call it with the `ZqApi` table
    ///    (built once per process, shared across extensions)
    /// 3. Register classes declared as `ZQ_FIELD_CLASS` (ctors live in `class_slots`)
    /// 4. Return a `ModuleDef` whose exports (classes + functions + values) are
    ///    published to the module namespace at evaluation time, after the
    ///    optional init hook runs.
    pub fn load_zapi_extension(&mut self, path: &std::path::Path) -> Result<ModuleDef, i32> {
        // Resolve symlinks and junctions so the extension is identified by one
        // canonical local path; on Windows this also resolves a drive letter
        // mapped to a share. The Windows steps below reject a share and drop the
        // `\\?\` prefix, so everything after this deals in one path form.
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

        // Loaded once per process and kept mapped, so every importing runtime
        // shares the same class defs and pointers.
        let ext = load_ext_lib(&abs_path).map_err(|e| self.throw_reference_error(&e))?;

        // Only build the URL after the library has loaded successfully.
        let file_url = crate::path_to_url(abs_path.to_str().unwrap_or("")).map_err(|_| {
            self.throw_reference_error(&format!(
                "could not convert path to URL: {}",
                abs_path.display()
            ))
        })?;

        // ABI gate, before the entry is resolved or called. An extension built
        // with the older `(api, info)` entry signature would read the `api_size`
        // argument as a descriptor pointer and crash if invoked through the
        // current shape, so the marker is checked first and a mismatch is refused
        // cleanly. The marker is the only version declaration — `ZqModuleInfo`
        // carries none — so the descriptor is decoded as the ABI admitted here.
        let abi_marker: Option<unsafe extern "C" fn() -> u32> = unsafe {
            ext.lib
                .get::<unsafe extern "C" fn() -> u32>(ZQ_MODULE_ABI_SYMBOL)
                .ok()
                .map(|sym| *sym)
        };
        let Some(abi_marker) = abi_marker else {
            return Err(self.throw_reference_error(&format!(
                "module '{file_url}': the extension declares no zapi ABI marker (built against an older zuqe_zapi); refusing to load this host, which accepts zapi ABI {ZQ_ABI_MIN} - {ZQ_ABI_VERSION} / API {ZQ_API_MIN} - {ZQ_API_VERSION} — rebuild the extension with the current zuqe_zapi / zuqe_zapi_macros (`mbx build` / `make sync`)"
            )));
        };
        let ext_packed_version = unsafe { abi_marker() };
        let ext_abi = packed_abi_version(ext_packed_version);
        if !(ZQ_ABI_MIN..=ZQ_ABI_VERSION).contains(&ext_abi) {
            return Err(self.throw_reference_error(&format!(
                "module '{file_url}': zapi ABI version {ext_abi} mismatch (expect {ZQ_ABI_MIN} - {ZQ_ABI_VERSION}); rebuild the extension with the current zuqe_zapi / zuqe_zapi_macros (`mbx build` / `make sync`)"
            )));
        }
        let ext_api = packed_api_version(ext_packed_version);
        if !(ZQ_API_MIN..=ZQ_API_VERSION).contains(&ext_api) {
            return Err(self.throw_reference_error(&format!(
                "module '{file_url}': zapi API version {ext_api} mismatch (expect {ZQ_API_MIN} - {ZQ_API_VERSION}); rebuild the extension with the current zuqe_zapi / zuqe_zapi_macros (`mbx build` / `make sync`)"
            )));
        }

        let module_register_fn: libloading::Symbol<ZqModuleRegisterFn> =
            unsafe { ext.lib.get(ZQ_MODULE_REGISTER_SYMBOL) }.map_err(|_| {
                self.throw_reference_error(&format!(
                    "could not find {ZQ_MODULE_REGISTER_SYMBOL} in '{}'",
                    abs_path.display()
                ))
            })?;

        let api: &ZqApi = &ZQ_API_TABLE;
        let api_ptr = api as *const ZqApi as *mut ZqApi;

        // Pass the dylib path now so the extension can locate sibling resources
        // (`module_path()`). The `CString` lives in the `ExtLib` cache for the
        // whole process, so the pointer it stores stays valid. The returned
        // descriptor is a static in the dylib that the host only reads; the table
        // size lets the extension refuse a mismatched layout without
        // dereferencing it.
        let info_ptr =
            unsafe { module_register_fn(api_ptr, std::mem::size_of::<ZqApi>(), ext.path.as_ptr()) };
        if info_ptr.is_null() {
            return Err(self.throw_reference_error(&format!(
                "module '{file_url}': the extension refused this host's ZqApi table layout ({ZQ_MODULE_REGISTER_SYMBOL} returned null; extension zapi ABI {ext_abi} / API {ext_api})"
            )));
        }

        // The descriptor is decoded as the ABI the marker declared.
        //
        // SAFETY: it lives in the mapped dylib, was written once during
        // registration (which has returned), and its ABI is one this build
        // decodes.
        let md_info: &ZqModuleInfo = unsafe { &*info_ptr };

        let module_version = md_info.module_version_str().unwrap_or("unknown");

        // Pre-pass: register every CLASS export before evaluation, since a class
        // must exist before its members are evaluated. Names and pointers stay
        // valid because they live in the mapped dylib. Reading extension memory
        // here is sound only because the gate admitted its ABI.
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

        let init_ptr = md_info.init;
        let runtime_finalize = md_info.runtime_finalize;

        // Evaluation order: the export bindings exist by now; run the extension's
        // init hook first, then publish each field into the module namespace.
        let init_fn = move |ctx: &mut ScopedContext, md: &ModuleDef| -> Result<(), i32> {
            // Bind the finalize hook to this runtime, deduped by pointer; it runs
            // at teardown.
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

            Ok(())
        };

        // Register under the dylib's canonical file:// URL, not the decorative
        // module name: resolution keys on that URL and dlopen is per file.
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
