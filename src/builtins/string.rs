// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

#[cfg(feature = "all_unicode")]
use unicode_normalization::UnicodeNormalization;

use crate::{
    Array, JS_CLASS_STRING_ITERATOR, ScopedContext,
    atom::Atom,
    builtins::{
        common::arg_rel_index32,
        iterator::{ArrayIterPayload, JSIteratorKindEnum, js_create_array_iterator},
    },
    error::JSResult,
    function::{CallContext, FieldDef, IteratorState},
    object::{JS_PROP_C_W_E, JS_PROP_CONFIGURABLE, JS_PROP_THROW},
    string::{
        CharCode, JS_ConcatString3, JS_STRING_LEN_MAX, StringBuf, StringData, StringRef,
        js_string_exotic_methods,
    },
    value::JSValue,
};

const MAGIC_INCLUDES: i32 = 1;
const MAGIC_STARTS_WITH: i32 = 2;
const MAGIC_ENDS_WITH: i32 = 3;

pub fn js_string_constructor(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let new_target = cc.this();

    let str_val = if cc.length() == 0 {
        Atom::CONST_empty_string.force_string(ctx)?
    } else {
        if let Some(s) = cc.arg(0).as_symbol(false)
            && new_target.is_undefined()
        {
            // "Symbol(desc)"
            JS_ConcatString3(ctx, c"Symbol(", JSValue::make_string(s), c")")?
        } else {
            cc.arg(0).to_string(ctx)?
        }
    };

    if !new_target.is_undefined() {
        // make String object using `new_target` as prototype.
        str_val.objectify(ctx, new_target).map(JSValue::from)
    } else {
        Ok(JSValue::make_string(str_val))
    }
}

/// impl for `charAt()`, `at()`, `chatCodeAt()`
fn js_string_at(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let str = cc.this().to_string_non_undefined_or_null(ctx)?;
    let what = cc.magic(); // 0: charAt, 1: at, 2: charCodeAt
    let buf_len = str.len() as i32;

    let mut buf_idx: i32 = cc.arg(0).to_number(ctx)?.to_i32_saturating();
    if buf_idx < 0 && what == 1 {
        // at() allows minus index
        buf_idx += buf_len;
    }

    if buf_idx < 0 || buf_idx >= buf_len {
        match what {
            0 => Atom::CONST_empty_string
                .force_string(ctx)
                .map(JSValue::make_string),
            1 => Ok(JSValue::UNDEFINED),
            2 => Ok(JSValue::NAN),
            _ => unreachable!(),
        }
    } else {
        let code = str.get(buf_idx as usize).unwrap();
        if what == 2 {
            // charCodeAt() returns int
            Ok(JSValue::from(code as i32))
        } else {
            // charAt(), at() returns string
            ctx.create_string_from_char(code.into())
                .map(JSValue::make_string)
        }
    }
}

fn js_string_codePointAt(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let this = cc.this();
    let s = this.to_string_non_undefined_or_null(ctx)?;
    let i: i32 = cc.arg(0).to_number(ctx)?.to_i32_saturating();

    if (0..s.len() as i32).contains(&i) {
        let (_, c) = s.iter_chars_from(i as usize).next().unwrap();
        Ok(JSValue::from(c.to_u32()))
    } else {
        Ok(JSValue::UNDEFINED)
    }
}

fn js_string_concat(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    // `to_string_non_undefined_or_null` preserves a rope (it no longer flattens
    // by default), so repeated `s = s.concat(x)` accumulation stays O(1)
    // amortized via the `concat2` rope path + consolidation, matching `+`.
    let mut s = cc.this().to_string_non_undefined_or_null(ctx)?;
    for a in cc.arguments() {
        s = s.concat(ctx, *a)?;
    }
    Ok(JSValue::make_string(s))
}

fn js_string_isWellFormed(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let this = cc.this();
    let p = this.to_string_non_undefined_or_null(ctx)?;
    let well_formed = p.iter_chars().all(|(_, c)| matches!(c, CharCode::Char(_)));
    Ok(well_formed.into())
}

fn js_string_toWellFormed(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let p = cc.this().to_string_non_undefined_or_null(ctx)?;

    let mut buf = Vec::<u16>::new();
    buf.try_reserve_exact(p.len())
        .map_err(|_| ctx.throw_out_of_memory())?;
    let mut well_formed = true;
    for (_, c) in p.iter_chars() {
        match c {
            CharCode::Char(c) => buf.extend_from_slice(c.encode_utf16(&mut [0; 2])),
            CharCode::Code(_) => {
                well_formed = false;
                // invalid code point is replaced with U+FFFD
                buf.extend_from_slice('\u{FFFD}'.encode_utf16(&mut [0; 2]));
            }
        }
    }

    if well_formed {
        Ok(JSValue::make_string(p))
    } else {
        ctx.create_string_with_buf(buf.into())
            .map(JSValue::make_string)
    }
}

pub fn js_string_indexOf(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let lastIndexOf = cc.magic();

    let p = cc.this().to_string_non_undefined_or_null(ctx)?;
    let p1 = cc.arg(0).to_string(ctx)?;

    let len = p.len() as i32;
    let v_len = p1.len() as i32;

    let start: i32;
    let stop: i32;
    let inc: i32;

    if lastIndexOf != 0 {
        let mut pos = len - v_len;
        if cc.length() > 1 {
            let d: f64 = cc.arg(1).to_number(ctx)?.to_f64();
            if !d.is_nan() {
                if d <= 0.0 {
                    pos = 0;
                } else if d < pos as f64 {
                    pos = d as i32;
                }
            }
        }
        start = pos;
        stop = 0;
        inc = -1;
    } else {
        start = if cc.length() > 1 {
            cc.arg(1).to_number(ctx)?.to_i32_clamp(0, len, 0)
        } else {
            0
        };
        stop = len - v_len;
        inc = 1;
    }

    let mut ret = -1;
    if len >= v_len && inc * (stop - start) >= 0 {
        let mut i = start;
        loop {
            if string_cmp(&p, &p1, i as usize, 0, v_len as usize) == 0 {
                ret = i;
                break;
            }
            if i == stop {
                break;
            }
            i += inc;
        }
    }

    Ok(JSValue::from(ret))
}

fn js_string_replace(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let is_replace_all = cc.magic() != 0;

    let this = cc.this();

    if this.is_undefined_or_null() {
        return Err(ctx.throw_type_error("cannot convert to object"));
    }

    let search = cc.arg(0);
    let replacement = cc.arg(1);

    if !search.is_undefined_or_null() {
        #[cfg(feature = "builtin_regexp")]
        if is_replace_all {
            check_regexp_g_flag(ctx, search)?;
        }

        if let Some(o) = search.as_object() {
            let replacer = o.get_property(ctx, Atom::CONST_Symbol_replace)?;
            if !replacer.is_undefined_or_null() {
                return replacer.call(ctx, search, &[this, replacement]);
            }
        }
    }

    let str = this.to_string_non_undefined_or_null(ctx)?;
    let flat_str = str.flatten(ctx)?;
    let cc = flat_str.as_flat_unchecked().content();
    let buf_len = cc.len();

    let search_for = search.to_string(ctx)?;
    let flat_search = search_for.flatten(ctx)?;
    let (replace_func, replace_str) = if replacement.is_callable() {
        (true, None)
    } else {
        (false, Some(replacement.to_string(ctx)?))
    };
    let flat_replace_str = match replace_str.as_ref() {
        Some(s) => Some(s.flatten(ctx)?),
        None => None,
    };

    let mut is_first = true;
    let mut endOfLastMatch = 0_usize;
    let mut res_string = StringBuf::Empty;

    loop {
        let found = if search_for.is_empty() {
            if is_first {
                Some(0)
            } else if endOfLastMatch >= buf_len {
                None
            } else {
                Some(endOfLastMatch + 1)
            }
        } else {
            cc.index_of(
                flat_search.as_flat_unchecked().content(),
                endOfLastMatch as _,
            )
        };

        if let Some(pos) = found {
            // calculate replacement
            let replacement = if replace_func {
                replacement
                    .call(
                        ctx,
                        JSValue::UNDEFINED,
                        &[
                            JSValue::make_string(search_for),
                            JSValue::from(pos as u32),
                            JSValue::make_string(str),
                        ],
                    )
                    .and_then(|v| v.to_string(ctx))
            } else {
                let sb = StringData::substitution_buf(
                    flat_search.as_flat_unchecked().content(),
                    cc,
                    pos,
                    flat_replace_str
                        .as_ref()
                        .unwrap()
                        .as_flat_unchecked()
                        .content(),
                    |_| Ok(None),
                    0,
                    false,
                    |_| Ok(None),
                )
                .map_err(|e| {
                    if e.is_some() {
                        ctx.throw_out_of_memory()
                    } else {
                        -1
                    }
                })?;

                ctx.create_string_with_buf(sb)
            }?;

            res_string
                .push_content_range(cc, endOfLastMatch..pos)
                .map_err(|_| ctx.throw_out_of_memory())?;

            res_string
                .push_ref(&replacement)
                .map_err(|_| ctx.throw_out_of_memory())?;

            endOfLastMatch = pos + search_for.len();
            is_first = false;

            if !is_replace_all {
                break;
            }
        } else if is_first {
            return Ok(JSValue::make_string(str));
        } else {
            break;
        }
    }

    // concat remainder part of string
    if endOfLastMatch < str.len() {
        res_string
            .push_chars_iter(cc.chars_since(endOfLastMatch).map(|(_, c)| c))
            .map_err(|_| ctx.throw_out_of_memory())?;
    }

    // create result string
    ctx.create_string_with_buf(res_string)
        .map(JSValue::make_string)
}

fn js_string_split(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let this = cc.this();
    if this.is_undefined_or_null() {
        return Err(ctx.throw_type_error("cannot convert to object"));
    }

    let separator = cc.arg(0);
    let limit = cc.arg(1);

    // Per spec, @@split is only consulted when the separator is an Object;
    // primitive separators (including BigInt) are stringified directly.
    if separator.is_object()
        && let Some(method) = separator.get_method(ctx, Atom::CONST_Symbol_split)?
    {
        return method.call(ctx, separator, &[this, limit]);
    }

    // don't change following parse order of str, limit, sep
    let str = this.to_string_non_undefined_or_null(ctx)?;
    let str_len = str.len();

    let lim = if limit.is_undefined() {
        0xffff_ffff
    } else {
        limit.to_number(ctx)?.to_u32()
    };

    let sep = separator.to_string(ctx)?;
    let sep_len = sep.len();

    // create result array
    let mut ret_arr = Array::create(ctx)?;

    if lim == 0 {
        return Ok(ret_arr.into());
    }

    if separator.is_undefined() {
        ret_arr.define_property_value_u32(
            ctx,
            0,
            JSValue::make_string(str),
            JS_PROP_C_W_E | JS_PROP_THROW,
        )?;
        return Ok(ret_arr.into());
    }

    if sep_len == 0 {
        for (i, (_, c)) in str.iter_chars().enumerate().take(lim as usize) {
            let t = ctx.create_string_from_char(c)?;
            ret_arr.define_property_value_u32(
                ctx,
                i as _,
                JSValue::make_string(t),
                JS_PROP_C_W_E | JS_PROP_THROW,
            )?;
        }
    } else {
        let mut cursor = 0;
        let mut idx = 0u32;

        while let Some(i) = str.index_of_str(&sep, cursor) {
            let t = str.sub_string(ctx, cursor..i)?;
            ret_arr.define_property_value_u32(
                ctx,
                idx,
                JSValue::make_string(t),
                JS_PROP_C_W_E | JS_PROP_THROW,
            )?;
            idx += 1;
            if idx == lim {
                break;
            }
            cursor = i + sep_len;
        }

        if idx < lim {
            cursor = std::cmp::min(cursor, str_len);

            // remaining part of str
            let t = str.sub_string(ctx, cursor..str_len)?;
            ret_arr.define_property_value_u32(
                ctx,
                idx as _,
                JSValue::make_string(t),
                JS_PROP_C_W_E | JS_PROP_THROW,
            )?;
        }
    }

    Ok(ret_arr.into())
}

fn js_string_substring(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let p = cc.this().to_string_non_undefined_or_null(ctx)?;

    let len = p.len() as i32;
    let a = cc.arg(0).to_number(ctx)?.to_i32_clamp(0, len, 0);
    let b = if !cc.arg(1).is_undefined() {
        cc.arg(1).to_number(ctx)?.to_i32_clamp(0, len, 0)
    } else {
        len
    };
    let (start, end) = if a < b { (a, b) } else { (b, a) };

    p.sub_string(ctx, start as usize..end as usize)
        .map(JSValue::make_string)
}

fn js_string_substr(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let p = cc.this().to_string_non_undefined_or_null(ctx)?;
    let len = p.len() as i32;

    let a: i32 = arg_rel_index32(ctx, &cc, 0, len, 0)?;
    let n = if !cc.arg(1).is_undefined() {
        cc.arg(1).to_number(ctx)?.to_i32_clamp(0, len - a, 0)
    } else {
        len - a
    };

    p.sub_string(ctx, a as usize..(a + n) as usize)
        .map(JSValue::make_string)
}

fn js_string_slice(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let p = cc.this().to_string_non_undefined_or_null(ctx)?;
    let len = p.len() as i32;
    let start = arg_rel_index32(ctx, &cc, 0, len, 0)?;
    let end = arg_rel_index32(ctx, &cc, 1, len, len)?;

    p.sub_string(ctx, start as usize..std::cmp::max(end, start) as usize)
        .map(JSValue::make_string)
}

fn js_string_pad(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let is_pad_end = cc.magic() != 0;

    // don't change parse args order.
    let str = cc.this().to_string_non_undefined_or_null(ctx)?;
    let len = str.len() as i32;

    let mut ttl_len: i32 = cc.arg(0).to_number(ctx)?.to_i32_saturating();
    if len >= ttl_len {
        return Ok(JSValue::make_string(str));
    }
    ttl_len -= len;

    let mut fill_str: Option<StringRef> = None;
    let mut fill_char = CharCode::Char(' ');

    if cc.length() > 1 && !cc.arg(1).is_undefined() {
        let s = cc.arg(1).to_string(ctx)?;
        if s.is_empty() {
            return Ok(JSValue::make_string(str));
        }

        if s.len() == 1 {
            fill_char = CharCode::from(s.get(0).unwrap());
        } else {
            fill_str.replace(s);
        }
    }

    if ttl_len > JS_STRING_LEN_MAX as i32 {
        return Err(ctx.throw_internal_error("string too long"));
    }

    let mut sbuf = if is_pad_end {
        str.to_buf().map_err(|_| ctx.throw_out_of_memory())?
    } else {
        StringBuf::Empty
    };

    if let Some(s) = fill_str {
        // fill with str
        let cnt = (ttl_len as usize).div_ceil(s.len());

        if let Some(bb) = s.ascii() {
            let fill = std::iter::repeat_n(bb, cnt)
                .flatten()
                .copied()
                .take(ttl_len as usize);
            sbuf.push_u8_iter(fill)
        } else {
            let fill = (0..cnt)
                .flat_map(|_| s.iter_chars().map(|(_, c)| c))
                .flat_map(|cc| {
                    let mut a = [0; 2];
                    cc.encode_utf16(&mut a);
                    a
                })
                .take(ttl_len as usize);
            sbuf.push_u16_iter(fill)
        }
    } else {
        // fill with char
        sbuf.push_chars_iter(std::iter::repeat_n(fill_char, ttl_len as usize))
    }
    .map_err(|_| ctx.throw_out_of_memory())?;

    if !is_pad_end {
        sbuf.push_ref(&str).map_err(|_| ctx.throw_out_of_memory())?;
    }

    ctx.create_string_with_buf(sbuf).map(JSValue::make_string)
}

fn js_string_repeat(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let p = cc.this().to_string_non_undefined_or_null(ctx)?;

    let repeat: i64 = cc.arg(0).to_number(ctx)?.to_i64_saturating();
    if !(0..=0x7fffffff).contains(&repeat) {
        return Err(ctx.throw_range_error("invalid repeat count"));
    }

    let repeat = repeat as usize;
    let len = p.len();
    if len == 0 || repeat == 1 {
        return Ok(JSValue::make_string(p));
    }
    if repeat * len > JS_STRING_LEN_MAX {
        return Err(ctx.throw_internal_error("string too long"));
    }

    let mut res_string =
        StringBuf::with_capacity(repeat * len, false).map_err(|_| ctx.throw_out_of_memory())?;

    for _ in 0..repeat {
        res_string
            .push_chars_iter(p.iter_chars().map(|(_, c)| c))
            .unwrap();
    }

    ctx.create_string_with_buf(res_string)
        .map(JSValue::make_string)
}

fn js_string_includes(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let p = cc.this().to_string_non_undefined_or_null(ctx)?;
    let arg0 = cc.arg(0);

    #[cfg(feature = "builtin_regexp")]
    if super::regexp::is_regexp(ctx, arg0)? {
        return Err(ctx.throw_type_error("regex not supported"));
    }

    let pat = arg0.to_string(ctx)?;
    let mut str_len = p.len();
    let pat_len = pat.len();

    let mut pos = if cc.magic() == MAGIC_ENDS_WITH {
        str_len
    } else {
        0
    };
    if cc.length() > 1 {
        let a = cc.arg(1);
        if !a.is_undefined() {
            pos = a.to_number(ctx)?.to_i32_clamp(0, str_len as _, 0) as usize;
            if cc.magic() == MAGIC_ENDS_WITH {
                str_len = pos;
            }
        }
    }

    if pat_len == 0 {
        Ok(JSValue::from(true))
    } else if pat_len > str_len {
        Ok(JSValue::from(false))
    } else {
        match cc.magic() {
            MAGIC_INCLUDES => Ok(p
                .index_of_str(&pat, pos)
                .map_or(JSValue::from(false), |_| JSValue::from(true))),

            m @ (MAGIC_STARTS_WITH | MAGIC_ENDS_WITH) => {
                let range = if m == MAGIC_ENDS_WITH {
                    (str_len - pat_len)..str_len
                } else if pos > 0 {
                    pos..str_len
                } else {
                    0..str_len
                };
                let mut it1 = p.iter_chars_range(range);
                let mut it2 = pat.iter_chars().map(|(_, c)| c);

                let b = loop {
                    match (it1.next(), it2.next()) {
                        (Some(c1), Some(c2)) => {
                            if c1 != c2 {
                                break false;
                            }
                        }
                        (_, None) => {
                            break true;
                        }
                        (None, _) => {
                            break false;
                        }
                    }
                };
                Ok(b.into())
            }

            _ => unreachable!(),
        }
    }
}

/// ensure regexp `obj` must have g flag.
#[cfg(feature = "builtin_regexp")]
fn check_regexp_g_flag(ctx: &mut ScopedContext, obj: JSValue) -> Result<(), i32> {
    if super::regexp::is_regexp(ctx, obj)? {
        let flags = obj.get_property(ctx, Atom::CONST_flags)?;
        if flags.is_undefined_or_null() {
            return Err(ctx.throw_type_error("cannot convert to object"));
        } else {
            let s = flags.to_string(ctx)?;
            if s.index_of_char('g', 0).is_none() {
                return Err(ctx.throw_type_error("regexp must have the 'g' flag"));
            }
        }
    }
    Ok(())
}

const MAGIC_MATCH: i32 = 1;
const MAGIC_MATCH_ALL: i32 = 2;
const MAGIC_MATCH_SEARCH: i32 = 3;

fn js_string_match(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let magic = cc.magic();

    let this = cc.this();

    if this.is_undefined_or_null() {
        return Err(ctx.throw_type_error("cannot convert to object"));
    }

    let method_name: Atom = match magic {
        MAGIC_MATCH => Atom::CONST_Symbol_match,
        MAGIC_MATCH_ALL => Atom::CONST_Symbol_matchAll,
        MAGIC_MATCH_SEARCH => Atom::CONST_Symbol_search,
        _ => {
            unreachable!();
        }
    };

    let regexp_val = cc.arg(0);

    if let Some(o) = regexp_val.as_object() {
        let func = o.get_property(ctx, method_name)?;

        #[cfg(feature = "builtin_regexp")]
        if magic == MAGIC_MATCH_ALL {
            check_regexp_g_flag(ctx, regexp_val)?;
        }

        if !func.is_undefined_or_null() {
            return func.call(ctx, regexp_val, std::slice::from_ref(&this));
        }
    }

    // create RegExp instance, invoke method
    #[cfg(feature = "builtin_regexp")]
    {
        let mut args = [
            regexp_val,         // pattern
            JSValue::UNDEFINED, // flags
        ];
        let mut args_len = 1;
        if magic == MAGIC_MATCH_ALL {
            args[args_len] = JSValue::make_string(ctx.create_string_from_char('g'.into())?);
            args_len += 1;
        }
        let regexp_obj = {
            let f = ctx.regexp_ctor();
            f.call_ctor(ctx, &args[0..args_len])?
        };

        // NOTE: `regexp_obj` does NOT need an explicit `gc_protect_transient_force`.
        // It is the freshly-allocated result of `regexp_ctor().call_ctor(...)`, and a
        // freshly-allocated node is already protected from collection within the
        // current GcScope (the engine's "new allocation = young root" invariant: a
        // fresh node is either a scope-local young root or a permanent root). So it
        // stays alive across the `to_string_non_undefined_or_null` safepoint and
        // through `regexp_obj.invoke(...)` with no extra guard. The explicit call
        // would in fact be a no-op here, because `add_non_local` skips any node that
        // is already a root or scope-local.
        //
        // This line is kept only as a harmless backstop: it would only matter if
        // `call_ctor` ever returned a *non-fresh* / aliased node (e.g. a constructor
        // that does `return existingObject`), which the built-in RegExp constructor
        // never does. In the normal flow it is never triggered, hence commented out.
        // ctx.gc_protect_transient_force(&regexp_obj);

        let s = this.to_string_non_undefined_or_null(ctx)?;
        regexp_obj.invoke(
            ctx,
            method_name,
            std::slice::from_ref(&JSValue::make_string(s)),
        )
    }

    #[cfg(not(feature = "builtin_regexp"))]
    {
        Err(ctx.throw_internal_error("regex not supported"))
    }
}

fn js_string_trim(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let this = cc.this();
    let str = this.to_string_non_undefined_or_null(ctx)?;
    let mut s = str.to_buf().map_err(|_| ctx.throw_out_of_memory())?;
    s.trim(cc.magic() & 1 != 0, cc.magic() & 2 != 0);
    ctx.create_string_with_buf(s).map(JSValue::make_string)
}

pub fn string_cmp(p1: &StringRef, p2: &StringRef, x1: usize, x2: usize, len: usize) -> i32 {
    // Random access by code unit avoids materialising either rope and does not
    // re-scan from the beginning for every successive `indexOf`/`lastIndexOf`
    // candidate.
    let mut a = x1;
    let mut b = x2;

    for _ in 0..len {
        match (p1.char_at_unit(a), p2.char_at_unit(b)) {
            (Some((c1, n1)), Some((c2, n2))) => {
                let c1 = c1.to_u32();
                let c2 = c2.to_u32();
                if c1 > c2 {
                    return 1;
                } else if c1 < c2 {
                    return -1;
                }
                a += n1;
                b += n2;
            }
            (None, None) => {
                break;
            }
            (Some(_), None) => {
                return 1;
            }
            (None, Some(_)) => {
                return -1;
            }
        }
    }

    0
}

/// also used for String.prototype.valueOf
fn js_string_toString(ctx: &mut ScopedContext, cc: CallContext) -> Result<JSValue, i32> {
    js_thisStringValue(ctx, cc.this()).map(JSValue::make_string)
}

#[inline]
fn js_thisStringValue(ctx: &mut ScopedContext, this_val: JSValue) -> Result<StringRef, i32> {
    this_val
        .as_string(true)
        .ok_or_else(|| ctx.throw_type_error("not a string"))
}

fn js_string_toLowerCase(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let to_lower = cc.magic() != 0;

    let this = cc.this();
    let p = this.to_string_non_undefined_or_null(ctx)?;
    if p.is_empty() {
        return Ok(JSValue::make_string(p));
    }

    let flat = p.flatten(ctx)?;
    let sbuf = match flat.as_flat_unchecked().content() {
        StringData::Ascii(s) => {
            let s8 = unsafe { str::from_utf8_unchecked(s.as_ref()) };
            StringBuf::Ascii(
                if to_lower {
                    s8.to_ascii_lowercase()
                } else {
                    s8.to_ascii_uppercase()
                }
                .into_bytes(),
            )
        }
        StringData::Utf16(s) => {
            let mut buf =
                StringBuf::with_capacity(s.len(), false).map_err(|_| ctx.throw_out_of_memory())?;
            let s8 = String::from_utf16_lossy(s);
            buf.push_u16_iter(
                if to_lower {
                    s8.to_lowercase()
                } else {
                    s8.to_uppercase()
                }
                .encode_utf16(),
            )
            .map_err(|_| ctx.throw_out_of_memory())?;

            buf
        }
        StringData::AsciiStatic(s) => {
            let t = if to_lower {
                s.to_lowercase()
            } else {
                s.to_uppercase()
            };
            if t.eq(s) {
                return Ok(JSValue::make_string(p));
            }
            StringBuf::from_utf8(t.into_bytes())?
        }
        s => {
            unreachable!("{:?}", s);
        }
    };

    ctx.create_string_with_buf(sbuf).map(JSValue::make_string)
}

#[cfg(feature = "intl402")]
fn js_string_toLocaleCase(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let to_lower = cc.magic() != 0;
    let this = cc.this();
    let p = this.to_string_non_undefined_or_null(ctx)?;

    // ECMA-402 TransformCase: CanonicalizeLocaleList(locales) validates every
    // element (throwing RangeError for any invalid identifier), then uses the
    // first canonical locale.
    let arg0 = cc.arg(0);
    let list = crate::builtins::intl::common::canonicalize_locale_list(ctx, arg0)?;
    let first = list
        .as_object()
        .and_then(|obj| obj.get_property_i64(ctx, 0).ok())
        .filter(|v| v.is_string())
        .and_then(|v| crate::builtins::intl::common::to_utf8_string(ctx, v).ok());

    let root = icu::locale::langid!("und");
    let langid = match first {
        Some(s) => s.parse::<icu::locale::LanguageIdentifier>().unwrap_or(root),
        None => root,
    };

    let src = p.encode_utf8(false).into_owned();
    let cm = icu::casemap::CaseMapper::new();
    let result = if to_lower {
        cm.lowercase_to_string(&src, &langid)
    } else {
        cm.uppercase_to_string(&src, &langid)
    };

    let bytes = result.into_owned().into_bytes();
    let str_ref = ctx.create_string_from_utf8(bytes)?;
    Ok(JSValue::make_string(str_ref))
}

#[cfg(feature = "all_unicode")]
const fn lossy_char(c: CharCode) -> char {
    match c {
        CharCode::Char(c) => c,
        CharCode::Code(_) => '\u{FFFD}',
    }
}

#[cfg(feature = "all_unicode")]
fn js_string_localeCompare(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let a = cc.this().to_string_non_undefined_or_null(ctx)?;
    let b = cc.arg(0).to_string(ctx)?;

    // ECMA-402 §13.1.1: localeCompare delegates to a new Intl.Collator with the
    // same (locales, options) arguments, so validation errors (e.g. `locales`
    // null, invalid options) are thrown identically.
    #[cfg(feature = "intl402")]
    {
        let data = crate::builtins::intl::collator::build_collator_data(ctx, cc.arg(1), cc.arg(2))?;
        let a_str = a.encode_utf8(false).into_owned();
        let b_str = b.encode_utf8(false).into_owned();
        let ord = crate::builtins::intl::collator::compare_collator_data(&data, &a_str, &b_str);
        return Ok(JSValue::from(match ord {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        }));
    }

    // locale normalize
    let mut u1 = a.iter_chars().map(|(_, c)| c).map(lossy_char).nfc();
    let mut u2 = b.iter_chars().map(|(_, c)| c).map(lossy_char).nfc();

    let cmp = loop {
        match (u1.next(), u2.next()) {
            (Some(c1), Some(c2)) if c1 == c2 => {
                continue;
            }
            (Some(c1), Some(c2)) => {
                break c1.cmp(&c2);
            }
            (None, None) => break std::cmp::Ordering::Equal,
            (None, Some(_)) => break std::cmp::Ordering::Less,
            (Some(_), None) => break std::cmp::Ordering::Greater,
        }
    };

    Ok(JSValue::from(match cmp {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }))
}

#[cfg(feature = "all_unicode")]
fn js_string_normalize(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let val = cc.this().to_string_non_undefined_or_null(ctx)?;

    #[allow(clippy::upper_case_acronyms)]
    enum UnicodeNormalizationEnum {
        NFC,
        NFD,
        NFKC,
        NFKD,
    }
    let n_type = if cc.length() == 0 || cc.arg(0).is_undefined() {
        UnicodeNormalizationEnum::NFC
    } else {
        let form = cc.arg(0);
        if form.is_null() {
            return Err(ctx.throw_range_error("bad normalization form"));
        } else {
            match form.to_string(ctx)?.encode_utf8(false).as_ref() {
                "NFC" => UnicodeNormalizationEnum::NFC,
                "NFD" => UnicodeNormalizationEnum::NFD,
                "NFKC" => UnicodeNormalizationEnum::NFKC,
                "NFKD" => UnicodeNormalizationEnum::NFKD,
                _ => {
                    return Err(ctx.throw_range_error("bad normalization form"));
                }
            }
        }
    };

    let chars_it = val.chars_lossy();
    let ns = match n_type {
        UnicodeNormalizationEnum::NFC => String::from_iter(chars_it.nfc()),
        UnicodeNormalizationEnum::NFD => String::from_iter(chars_it.nfd()),
        UnicodeNormalizationEnum::NFKC => String::from_iter(chars_it.nfkc()),
        UnicodeNormalizationEnum::NFKD => String::from_iter(chars_it.nfkd()),
    };

    ctx.create_string_from_utf8(ns.into_bytes())
        .map(JSValue::make_string)
}

// non-standard
fn js_string__quote(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let val = cc.this();
    if val.is_undefined_or_null() {
        Err(ctx.throw_type_error("undefined or null is not allowed"))
    } else {
        let s = val.to_string(ctx)?;
        let s = s.encode_utf8(true);
        ctx.create_string_from_utf8(format!("\"{}\"", s).into_bytes())
            .map(JSValue::make_string)
    }
}

pub const js_string_proto_funcs: &[FieldDef] = &[
    FieldDef::INT32("length", 0, JS_PROP_CONFIGURABLE),
    FieldDef::FUNC("charAt", 1, js_string_at, 0),
    FieldDef::FUNC("at", 1, js_string_at, 1),
    FieldDef::FUNC("charCodeAt", 1, js_string_at, 2),
    FieldDef::FUNC("concat", 1, js_string_concat, 0),
    FieldDef::FUNC("codePointAt", 1, js_string_codePointAt, 0),
    FieldDef::FUNC("isWellFormed", 0, js_string_isWellFormed, 0),
    FieldDef::FUNC("toWellFormed", 0, js_string_toWellFormed, 0),
    FieldDef::FUNC("indexOf", 1, js_string_indexOf, 0),
    FieldDef::FUNC("lastIndexOf", 1, js_string_indexOf, 1),
    FieldDef::FUNC("includes", 1, js_string_includes, MAGIC_INCLUDES as _),
    FieldDef::FUNC("endsWith", 1, js_string_includes, MAGIC_ENDS_WITH as _),
    FieldDef::FUNC("startsWith", 1, js_string_includes, MAGIC_STARTS_WITH as _),
    FieldDef::FUNC("match", 1, js_string_match, MAGIC_MATCH as _),
    FieldDef::FUNC("matchAll", 1, js_string_match, MAGIC_MATCH_ALL as _),
    FieldDef::FUNC("search", 1, js_string_match, MAGIC_MATCH_SEARCH as _),
    FieldDef::FUNC("split", 2, js_string_split, 0),
    FieldDef::FUNC("substring", 2, js_string_substring, 0),
    FieldDef::FUNC("substr", 2, js_string_substr, 0),
    FieldDef::FUNC("slice", 2, js_string_slice, 0),
    FieldDef::FUNC("repeat", 1, js_string_repeat, 0),
    FieldDef::FUNC("replace", 2, js_string_replace, 0),
    FieldDef::FUNC("replaceAll", 2, js_string_replace, 1),
    FieldDef::FUNC("padEnd", 1, js_string_pad, 1),
    FieldDef::FUNC("padStart", 1, js_string_pad, 0),
    FieldDef::FUNC("trim", 0, js_string_trim, 3),
    FieldDef::FUNC("trimEnd", 0, js_string_trim, 2),
    FieldDef::ALIAS("trimRight", "trimEnd"),
    FieldDef::FUNC("trimStart", 0, js_string_trim, 1),
    FieldDef::ALIAS("trimLeft", "trimStart"),
    FieldDef::FUNC("toString", 0, js_string_toString, 0),
    FieldDef::FUNC("valueOf", 0, js_string_toString, 0),
    FieldDef::FUNC("toLowerCase", 0, js_string_toLowerCase, 1),
    FieldDef::FUNC("toUpperCase", 0, js_string_toLowerCase, 0),
    FieldDef::FUNC(
        "[Symbol.iterator]",
        0,
        js_create_array_iterator,
        (JSIteratorKindEnum::JS_ITERATOR_KIND_VALUE as i16) | 4,
    ),
    #[cfg(feature = "all_unicode")]
    FieldDef::FUNC("normalize", 0, js_string_normalize, 0),
    #[cfg(feature = "all_unicode")]
    FieldDef::FUNC("localeCompare", 1, js_string_localeCompare, 0),
    #[cfg(feature = "intl402")]
    FieldDef::FUNC("toLocaleLowerCase", 0, js_string_toLocaleCase, 1),
    #[cfg(feature = "intl402")]
    FieldDef::FUNC("toLocaleUpperCase", 0, js_string_toLocaleCase, 0),
    // DEBUG: for repl only
    FieldDef::FUNC("__quote", 0, js_string__quote, 0),
];

fn js_string_iterator_next(
    ctx: &mut ScopedContext,
    cc: CallContext,
    state: &mut IteratorState,
) -> JSResult {
    let this = cc.this();
    let this_obj = this
        .as_object()
        .ok_or_else(|| ctx.throw_type_error_invalid_class(JS_CLASS_STRING_ITERATOR))?;
    let it: &ArrayIterPayload = this_obj
        .payload_array_iterator()
        .ok_or_else(|| ctx.throw_type_error_invalid_class(JS_CLASS_STRING_ITERATOR))?;

    let val = it.value();

    if val.is_undefined() {
        *state = IteratorState::Done;
        Ok(JSValue::UNDEFINED)
    } else if let Some(ss) = val.as_string(true) {
        // iterate over string buf to get char or code at `idx`
        if let Some((start, c)) = ss.iter_chars_from(it.index() as usize).next() {
            it.set_index((start + c.unit_len()) as u32);
            *state = IteratorState::NotDone;
            ctx.create_string_from_char(c).map(JSValue::make_string)
        } else {
            it.set_value(JSValue::UNDEFINED);
            *state = IteratorState::Done;
            Ok(JSValue::UNDEFINED)
        }
    } else {
        unreachable!();
    }
}

pub const js_string_iterator_proto_funcs: &[FieldDef] = &[
    FieldDef::ITERATOR_NEXT("next", 0, js_string_iterator_next, 0),
    FieldDef::STR(
        "[Symbol.toStringTag]",
        "String Iterator",
        JS_PROP_CONFIGURABLE,
    ),
];

fn js_string_fromCharCode(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let mut sbuf = StringBuf::Empty;
    for a in cc.arguments() {
        let cp = a.to_number(ctx)?.to_u16();
        sbuf.push_u16(cp).map_err(|_| ctx.throw_out_of_memory())?;
    }
    ctx.create_string_with_buf(sbuf).map(JSValue::make_string)
}

fn js_string_fromCodePoint(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    let mut sbuf = StringBuf::Empty;

    if cc.length() > 0 {
        sbuf.try_reserve_exact(cc.length())
            .map_err(|_| ctx.throw_out_of_memory())?;

        for a in cc.arguments() {
            let code: i32 = if let Some(i) = a.as_int() {
                if (0..=0x10ffff).contains(&i) {
                    i
                } else {
                    -1 // bad code
                }
            } else {
                let d: f64 = a.to_number(ctx)?.to_f64();
                if d.fract() == 0.0 {
                    let n = d.trunc() as i64;
                    if !(0..=0x10ffff).contains(&n) {
                        -1 // bad code
                    } else {
                        n as i32
                    }
                } else {
                    -1 // bad code
                }
            };

            if code >= 0 {
                sbuf.push_u32(code as u32)
                    .map_err(|_| ctx.throw_out_of_memory())?;
            } else {
                return Err(ctx.throw_range_error("invalid code point"));
            }
        }
    }

    ctx.create_string_with_buf(sbuf).map(JSValue::make_string)
}

fn js_string_raw(ctx: &mut ScopedContext, cc: CallContext) -> JSResult {
    // raw(temp,...a)

    let cooked = cc.arg(0).objectify(ctx)?;
    let raw = cooked.get_property(ctx, Atom::CONST_raw)?.objectify(ctx)?;

    let n = raw.get_length_prop(ctx)?;
    let mut sbuf = StringBuf::Empty;

    for i in 0..n {
        let str = raw.get_property_i64(ctx, i)?.to_string(ctx)?;
        sbuf.push_ref(&str).map_err(|_| ctx.throw_out_of_memory())?;

        if i < n - 1 && i + 1 < cc.length() as i64 {
            let val = cc.arg(i as usize + 1);
            let s = val.to_string(ctx)?;
            sbuf.push_ref(&s).map_err(|_| ctx.throw_out_of_memory())?;
        }
    }

    ctx.create_string_with_buf(sbuf).map(JSValue::make_string)
}

pub const js_string_funcs: &[FieldDef] = &[
    FieldDef::FUNC("fromCharCode", 1, js_string_fromCharCode, 0),
    FieldDef::FUNC("fromCodePoint", 1, js_string_fromCodePoint, 0),
    FieldDef::FUNC("raw", 1, js_string_raw, 0),
];

crate::def_native_object!(
    builtin,
    "String",
    CLASS_DEF_STRING,
    class_id: (crate::JS_CLASS_STRING, crate::Atom::CONST_String),
    crate::string::StringRef,
    js_string_proto_funcs,
    Some(
        crate::class::ClassCtorDef::new(js_string_constructor, 1, true)
            .entries(js_string_funcs)
            .expose_to_global(),
    ),
    exotic: &js_string_exotic_methods
);

crate::def_native_object!(
    builtin,
    "StringIterator",
    CLASS_DEF_STRING_ITERATOR,
    class_id: (JS_CLASS_STRING_ITERATOR, Atom::CONST_String_Iterator),
    ArrayIterPayload,
    js_string_iterator_proto_funcs,
    None
);
