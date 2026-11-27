// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

//! Public string API from a host's point of view.
//!
//! These tests use only `zuqe::{…}` exports (no crate internals): a rope from
//! JS, the streaming views, `as_flat()`/`flatten(ctx)`, rope-aware encoders and
//! `StringBuf::push_ref`.

use zuqe::{
    CharCode, EvalFlags, EvalName, EvalType, FlattenChars, FlattenSlices, FlattenUnits, Runtime,
    ScopedContext, StringBuf, StringRef, StringSlice, WindowChars,
};

fn with_ctx<T>(f: impl FnOnce(&mut zuqe::Context) -> T) -> T {
    let mut rt = Runtime::create().unwrap();
    let mut ctx = rt
        .create_context(ScopedContext::ECMA_CONTEXT_SETUP)
        .unwrap();
    f(&mut ctx)
}

fn eval_rope(ctx: &mut zuqe::Context) -> StringRef {
    let value = ctx
        .eval(
            br#"("a".repeat(600)) + ("\u4e2d".repeat(600))"#,
            &EvalName::Name("native-strings.js".into()),
            EvalType::Global,
            EvalFlags::empty(),
        )
        .unwrap();
    let s = value.as_string(false).expect("a string");
    assert!(!s.is_flat(), "the expression must produce a rope");
    s
}

#[test]
fn public_streaming_api_reads_a_rope() {
    with_ctx(|ctx| {
        let s = eval_rope(ctx);
        assert_eq!(s.len(), 1200);

        // Nameable public stream types + payloads.
        let it: FlattenUnits<'_> = s.iter_units();
        let units: Vec<u16> = it.collect();
        assert_eq!(units.len(), 1200);
        assert_eq!(units[0], b'a' as u16);
        assert_eq!(units[600], 0x4E2D);

        let mut slices = 0usize;
        let mut from_slices: Vec<u16> = Vec::new();
        let it: FlattenSlices<'_> = s.iter_slices();
        for slice in it {
            slices += 1;
            match slice {
                StringSlice::Ascii(b) => from_slices.extend(b.iter().map(|&b| b as u16)),
                StringSlice::Utf16(w) => from_slices.extend_from_slice(w),
            }
        }
        assert_eq!(slices, 2, "one flat piece per leaf");
        assert_eq!(from_slices, units);

        let chars: Vec<(usize, CharCode)> = s.iter_chars().collect();
        let it: FlattenChars<'_> = s.iter_chars_from(599);
        let window: Vec<CharCode> = s.iter_chars_range(598..602).collect();
        let it2: WindowChars<'_> = s.iter_chars_range(0..2);
        assert_eq!(it2.count(), 2);
        assert_eq!(it.count(), chars.iter().filter(|(i, _)| *i >= 599).count());
        assert_eq!(window.len(), 4);
        assert_eq!(s.char_at_unit(0), Some((CharCode::Char('a'), 1)));
    });
}

#[test]
fn public_flat_access_is_checked() {
    with_ctx(|ctx| {
        let s = eval_rope(ctx);
        assert!(s.as_flat().is_none(), "a rope is not flat");

        let mut cx = ctx.root_scope();
        let flat: StringRef = s.flatten(&mut cx).unwrap();
        let data = flat
            .as_flat()
            .expect("flatten yields a flat handle")
            .content();
        assert_eq!(data.len(), 1200);
        assert_eq!(data.get(600), Some(0x4E2D));

        // A plain flat string exposes Some.
        let flat2 = cx.create_string_from_utf8(b"abc".to_vec()).unwrap();
        assert!(flat2.as_flat().is_some());
    });
}

#[test]
fn public_encoders_and_push_ref_handle_ropes() {
    with_ctx(|ctx| {
        let s = eval_rope(ctx);
        assert_eq!(s.utf8_len(), 600 + 600 * 3);
        assert_eq!(s.encode_utf8(false).len(), 600 + 600 * 3);
        assert_eq!(s.encode_utf8_bytes(false).len(), 600 + 600 * 3);

        let mut buf = StringBuf::Empty;
        buf.push_ref(&s).unwrap();
        assert_eq!(buf.len(), 1200);
        assert_eq!(buf.chars().count(), 1200);
    });
}
