// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2026 John Ray <996351336@qq.com>

//! Streaming read path over [`StringRef`].
//!
//! A rope stores its content as a tree of flat leaves. Historically every read
//! operation first called [`StringRef::content`], which materialises and
//! memoises a contiguous node with a permanent GC root. That is wasteful for
//! one-shot reads (equality, search, encoding, JSON quoting) and leaks a ROOT
//! per queried rope.
//!
//! This module provides a lazy, allocation-free view of the same content:
//!
//! * [`FlattenSlices`] — the raw leaves in left-to-right order (a flat string is
//!   exactly one slice).
//! * [`FlattenUnits`] — the UTF-16 code-unit stream.
//! * [`FlattenChars`] — decoded code points with their starting unit index.
//!
//! Surrogate pairs are merged **across leaf boundaries**, so the decoded stream
//! is identical to what a contiguous copy would yield. The produced values are
//! owned; the borrowed leaves are reached through the existing
//! [`flat_content_ref`] free-lifetime accessor, so no permanent root is needed.
//!
//! Constraint: the rope must stay alive and no JS re-entry / GC may happen
//! while an iterator is live. Every operation here is a pure read.

use std::{collections::TryReserveError, ops::Range};

use crate::string::{
    CharCode,
    rope::{RopeIter, flat_content_ref, rope_flatten_data},
};

use super::{StringBuf, StringData, StringRef};

/// A borrowed contiguous leaf of a string: ASCII bytes or UTF-16 code units.
///
/// Both encode the same UTF-16 code-unit sequence; the difference is only the
/// storage width. Use [`StringRef::is_wide`] when the representation itself
/// matters.
#[derive(Clone, Copy, Debug)]
pub enum StringSlice<'a> {
    Ascii(&'a [u8]),
    Utf16(&'a [u16]),
}

impl<'a> StringSlice<'a> {
    #[inline]
    fn from_data(data: &'a StringData) -> Self {
        match data {
            StringData::Ascii(s) => Self::Ascii(s),
            StringData::AsciiStatic(s) => Self::Ascii(s.as_bytes()),
            StringData::Utf16(s) => Self::Utf16(s),
            StringData::Empty | StringData::Ident => Self::Ascii(&[]),
        }
    }

    #[inline]
    pub(crate) const fn len(&self) -> usize {
        match self {
            Self::Ascii(s) => s.len(),
            Self::Utf16(s) => s.len(),
        }
    }

    /// Code unit at `index`. The caller must keep `index` in bounds.
    #[inline]
    pub(crate) const fn get(&self, index: usize) -> u16 {
        match self {
            Self::Ascii(s) => s[index] as u16,
            Self::Utf16(s) => s[index],
        }
    }

    /// Append `range` (clamped by the caller) to `dst`, preserving the bulk
    /// copy path when the representations match.
    pub(crate) fn push_range_to(
        &self,
        dst: &mut StringBuf,
        range: Range<usize>,
    ) -> Result<(), TryReserveError> {
        match self {
            Self::Ascii(s) => dst.push_u8_slice(&s[range]),
            Self::Utf16(s) => dst.push_u16_slice(&s[range]),
        }
    }

    #[inline]
    fn push_all_to(&self, dst: &mut StringBuf) -> Result<(), TryReserveError> {
        self.push_range_to(dst, 0..self.len())
    }
}

/// Left-to-right iterator over the flat leaves of a string.
///
/// A flat string yields exactly one slice, so callers need no shape branch.
pub struct FlattenSlices<'a> {
    root: &'a StringRef,
    rope: Option<RopeIter>,
    flat_done: bool,
}

impl<'a> FlattenSlices<'a> {
    fn new(root: &'a StringRef) -> Self {
        let rope = if root.is_flat() {
            None
        } else {
            Some(RopeIter::new(root))
        };
        Self {
            root,
            rope,
            flat_done: false,
        }
    }
}

impl<'a> Iterator for FlattenSlices<'a> {
    type Item = StringSlice<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(iter) = &mut self.rope {
            iter.next()
                .map(|leaf| StringSlice::from_data(flat_content_ref(&leaf)))
        } else if self.flat_done {
            None
        } else {
            self.flat_done = true;
            Some(StringSlice::from_data(flat_content_ref(self.root)))
        }
    }
}

/// Iterator over the UTF-16 code units of a string.
pub struct FlattenUnits<'a> {
    slices: FlattenSlices<'a>,
    cur: Option<StringSlice<'a>>,
    pos: usize,
    peeked: Option<u16>,
}

impl<'a> FlattenUnits<'a> {
    fn new(root: &'a StringRef) -> Self {
        Self {
            slices: FlattenSlices::new(root),
            cur: None,
            pos: 0,
            peeked: None,
        }
    }

    fn take_raw(&mut self) -> Option<u16> {
        if let Some(v) = self.peeked.take() {
            return Some(v);
        }
        loop {
            if let Some(s) = &self.cur
                && self.pos < s.len()
            {
                let v = s.get(self.pos);
                self.pos += 1;
                return Some(v);
            }
            self.cur = Some(self.slices.next()?);
            self.pos = 0;
        }
    }

    /// Look at the next code unit without consuming it.
    pub(crate) fn peek(&mut self) -> Option<u16> {
        if self.peeked.is_none() {
            loop {
                if let Some(s) = &self.cur
                    && self.pos < s.len()
                {
                    self.peeked = Some(s.get(self.pos));
                    self.pos += 1;
                    break;
                }
                self.cur = Some(self.slices.next()?);
                self.pos = 0;
            }
        }
        self.peeked
    }
}

impl Iterator for FlattenUnits<'_> {
    type Item = u16;

    #[inline]
    fn next(&mut self) -> Option<u16> {
        self.take_raw()
    }
}

/// Iterator over decoded code points, paired with the starting unit index.
///
/// Surrogate pairs are merged across leaf boundaries; a lone surrogate is
/// reported as [`CharCode::Code`], matching `StringData::chars()`.
pub struct FlattenChars<'a> {
    units: FlattenUnits<'a>,
    index: usize,
}

impl<'a> FlattenChars<'a> {
    fn new(root: &'a StringRef) -> Self {
        Self {
            units: FlattenUnits::new(root),
            index: 0,
        }
    }

    /// Skip `target` code units *as units*, then continue decoding. Landing in
    /// the middle of a surrogate pair intentionally splits the pair, which is
    /// what `chars_since(target)` does on a contiguous string.
    pub(crate) fn advance_to(&mut self, target: usize) {
        while self.index < target {
            if self.units.next().is_none() {
                break;
            }
            self.index += 1;
        }
    }
}

impl Iterator for FlattenChars<'_> {
    type Item = (usize, CharCode);

    fn next(&mut self) -> Option<Self::Item> {
        let start = self.index;
        let u = self.units.next()?;
        self.index += 1;

        if u < 0x80 {
            return Some((start, CharCode::Char(u as u8 as char)));
        }
        if (0xD800..0xDC00).contains(&u) {
            if let Some(lo) = self.units.peek()
                && (0xDC00..0xE000).contains(&lo)
            {
                self.units.next();
                self.index += 1;
                let cp = (((u as u32) - 0xD800) << 10) + ((lo as u32) - 0xDC00) + 0x10000;
                // SAFETY: a surrogate pair always forms a valid code point.
                return Some((
                    start,
                    CharCode::Char(unsafe { char::from_u32_unchecked(cp) }),
                ));
            }
            return Some((start, CharCode::Code(u as u32)));
        }
        if (0xDC00..0xE000).contains(&u) {
            return Some((start, CharCode::Code(u as u32)));
        }
        Some((start, CharCode::Char(char::from_u32(u as u32).unwrap())))
    }
}

/// Decoded code points over a bounded unit window `[start, start + remaining)`.
///
/// A surrogate pair is only merged when both units fall inside the window,
/// exactly like `StringData::chars_range`.
pub struct WindowChars<'a> {
    units: FlattenUnits<'a>,
    remaining: usize,
}

impl Iterator for WindowChars<'_> {
    type Item = CharCode;

    fn next(&mut self) -> Option<CharCode> {
        if self.remaining == 0 {
            return None;
        }
        let u = self.units.next()?;
        self.remaining -= 1;

        if u < 0x80 {
            return Some(CharCode::Char(u as u8 as char));
        }
        if (0xD800..0xDC00).contains(&u) {
            if self.remaining > 0
                && let Some(lo) = self.units.peek()
                && (0xDC00..0xE000).contains(&lo)
            {
                self.units.next();
                self.remaining -= 1;
                let cp = (((u as u32) - 0xD800) << 10) + ((lo as u32) - 0xDC00) + 0x10000;
                // SAFETY: a surrogate pair always forms a valid code point.
                return Some(CharCode::Char(unsafe { char::from_u32_unchecked(cp) }));
            }
            return Some(CharCode::Code(u as u32));
        }
        if (0xDC00..0xE000).contains(&u) {
            return Some(CharCode::Code(u as u32));
        }
        Some(CharCode::Char(char::from_u32(u as u32).unwrap()))
    }
}

/// Number of UTF-16 code units a decoded code point occupies.
#[inline]
const fn char_unit_len(c: CharCode) -> usize {
    c.unit_len()
}

impl StringBuf {
    /// Append a whole [`StringRef`], streaming rope leaves without
    /// materialising them.
    pub fn push_ref(&mut self, src: &StringRef) -> Result<(), TryReserveError> {
        if src.is_flat() {
            return self.push_content(src.as_flat_unchecked().content());
        }
        for slice in src.iter_slices() {
            match slice {
                StringSlice::Ascii(s) => self.push_u8_slice(s)?,
                StringSlice::Utf16(s) => self.push_u16_slice(s)?,
            }
        }
        Ok(())
    }
}

impl StringRef {
    // ---- core streaming views ----

    /// Leaves in left-to-right order (a flat string yields one slice).
    pub fn iter_slices(&self) -> FlattenSlices<'_> {
        FlattenSlices::new(self)
    }

    /// UTF-16 code units in order.
    pub fn iter_units(&self) -> FlattenUnits<'_> {
        FlattenUnits::new(self)
    }

    /// Decoded code points with their starting unit index.
    pub fn iter_chars(&self) -> FlattenChars<'_> {
        FlattenChars::new(self)
    }

    /// Decode from `start` unit index, merging pairs across leaves.
    pub fn iter_chars_from(&self, start: usize) -> FlattenChars<'_> {
        let mut it = FlattenChars::new(self);
        it.advance_to(start);
        it
    }

    /// Decode the bounded unit range, merging pairs only inside the range.
    pub fn iter_chars_range(&self, range: Range<usize>) -> WindowChars<'_> {
        let len = self.len();
        let (start, end) = if range.is_empty() || range.start >= len {
            (0, 0)
        } else {
            (range.start, range.end.min(len))
        };
        let mut units = self.iter_units();
        for _ in 0..start {
            if units.next().is_none() {
                break;
            }
        }
        WindowChars {
            units,
            remaining: end - start,
        }
    }

    /// Decode the code point at unit `idx` (pairing with `idx + 1` when valid).
    pub fn char_at_unit(&self, idx: usize) -> Option<(CharCode, usize)> {
        let u = self.get(idx)?;
        if u < 0x80 {
            return Some((CharCode::Char(u as u8 as char), 1));
        }
        if (0xD800..0xDC00).contains(&u) {
            if let Some(lo) = self.get(idx + 1)
                && (0xDC00..0xE000).contains(&lo)
            {
                let cp = (((u as u32) - 0xD800) << 10) + ((lo as u32) - 0xDC00) + 0x10000;
                // SAFETY: a surrogate pair always forms a valid code point.
                return Some((CharCode::Char(unsafe { char::from_u32_unchecked(cp) }), 2));
            }
            return Some((CharCode::Code(u as u32), 1));
        }
        if (0xDC00..0xE000).contains(&u) {
            return Some((CharCode::Code(u as u32), 1));
        }
        Some((CharCode::Char(char::from_u32(u as u32).unwrap()), 1))
    }

    /// Owned contiguous content, without needing a context.
    ///
    /// Flat strings clone their data; ropes are linearised into a plain
    /// `StringData` that is **not** a GC node. Use this only for temporary
    /// values: never return a borrow into it.
    pub(crate) fn flatten_data(&self) -> StringData {
        if self.is_flat() {
            self.as_flat_unchecked().content().clone()
        } else {
            rope_flatten_data(self)
        }
    }

    // ---- byte buffer conversion ----

    pub fn to_buf(self) -> Result<StringBuf, TryReserveError> {
        if self.is_flat() {
            return self.as_flat_unchecked().content().to_buf();
        }
        self.to_buf_range(0..self.len())
    }

    pub fn to_buf_range(self, range: Range<usize>) -> Result<StringBuf, TryReserveError> {
        if self.is_flat() {
            return self.as_flat_unchecked().content().to_buf_range(range);
        }

        let len = self.len();
        if range.is_empty() || range.start >= len {
            return Ok(StringBuf::Empty);
        }
        let start = range.start;
        let end = range.end.min(len);
        if start >= end {
            return Ok(StringBuf::Empty);
        }

        // Pick the output width from the actual selected span: a wide string
        // can still yield an ASCII-only sub-range, and the legacy behaviour
        // narrows in that case.
        let wide = self.span_has_wide(start, end);
        let mut dst = StringBuf::with_capacity(end - start, wide)?;

        let mut offset = 0usize;
        for slice in self.iter_slices() {
            let slice_start = offset;
            let slice_end = slice_start + slice.len();
            offset = slice_end;

            if slice_end <= start {
                continue;
            }
            if slice_start >= end {
                break;
            }

            let from = start.saturating_sub(slice_start);
            let to = end.min(slice_end) - slice_start;
            slice.push_range_to(&mut dst, from..to)?;
        }

        Ok(dst)
    }

    fn span_has_wide(&self, start: usize, end: usize) -> bool {
        self.is_wide()
            && self
                .iter_units()
                .skip(start)
                .take(end - start)
                .any(|u| u >= 0x80)
    }

    /// UTF-8 encoded byte length, computed without allocating.
    pub fn utf8_len(&self) -> usize {
        if self.is_flat() {
            return self.as_flat_unchecked().content().utf8_len();
        }
        if !self.is_wide() {
            return self.len();
        }
        self.iter_chars()
            .map(|(_, c)| match c {
                CharCode::Char(c) => c.len_utf8(),
                CharCode::Code(_) => 3,
            })
            .sum()
    }

    // ---- equality ----

    pub fn eq_str(&self, other: &str) -> bool {
        if self.is_flat() {
            return self.as_flat_unchecked().content().eq_str(other);
        }
        let mut mine = self.iter_units();
        let mut theirs = other.encode_utf16();
        loop {
            match (mine.next(), theirs.next()) {
                (None, None) => return true,
                (Some(a), Some(b)) if a == b => {}
                _ => return false,
            }
        }
    }

    pub fn eq_buf(&self, other: &StringBuf) -> bool {
        if self.is_flat() {
            return self.as_flat_unchecked().content().eq_buf(other);
        }
        let mine = self.iter_units();
        match other {
            StringBuf::Empty => mine.count() == 0,
            StringBuf::Ascii(v) => units_eq(mine, v.iter().map(|&b| b as u16)),
            StringBuf::Utf16(v) => units_eq(mine, v.iter().copied()),
        }
    }

    // ---- search ----

    pub fn index_of_code(&self, code: u16, start: usize) -> Option<usize> {
        if self.is_flat() {
            return self
                .as_flat_unchecked()
                .content()
                .index_of_code(code, start);
        }
        if start >= self.len() {
            return None;
        }
        let mut found = None;
        for (offset, u) in self.iter_units().skip(start).enumerate() {
            if u == code {
                found = Some(start + offset);
                break;
            }
        }
        found
    }

    /// Find `needle` starting at or after unit `start`.
    ///
    /// The comparison mirrors `StringData::index_of`: a candidate is a position
    /// whose first unit matches, and the comparison window is exactly
    /// `needle.len()` units (surrogate pairs merge only inside the window).
    pub fn index_of(&self, needle: &StringData, start: usize) -> Option<usize> {
        if self.is_flat() {
            return self.as_flat_unchecked().content().index_of(needle, start);
        }
        index_of_impl(self, needle, start)
    }

    /// Same as [`Self::index_of`], with a rope-aware needle.
    pub fn index_of_str(&self, needle: &StringRef, start: usize) -> Option<usize> {
        if needle.is_flat() {
            return self.index_of(needle.as_flat_unchecked().content(), start);
        }
        index_of_impl(self, needle, start)
    }

    pub fn index_of_char<C: Into<CharCode>>(&self, ch: C, start: usize) -> Option<usize> {
        if self.is_flat() {
            return self.as_flat_unchecked().content().index_of_char(ch, start);
        }
        let len = self.len();
        if start >= len {
            return None;
        }
        let ch: CharCode = ch.into();
        self.iter_chars_from(start)
            .find_map(|(i, c)| (c == ch).then(|| i + char_unit_len(c) + start))
    }

    pub fn index_of_next(&self, pos: usize, must_char: bool) -> Option<usize> {
        if self.is_flat() {
            return self
                .as_flat_unchecked()
                .content()
                .index_of_next(pos, must_char);
        }
        if pos >= self.len() {
            return None;
        }
        if must_char && self.is_wide() {
            self.iter_chars_from(pos)
                .find_map(|(i, c)| matches!(c, CharCode::Char(_)).then(|| i + char_unit_len(c)))
        } else {
            Some(pos + 1)
        }
    }

    pub(crate) fn index_of_next_i64(&self, pos: i64, must_char: bool) -> Option<i64> {
        if (0..self.len() as i64).contains(&pos) {
            self.index_of_next(pos as usize, must_char)
                .map(|x| x as i64)
        } else {
            None
        }
    }

    // ---- numeric parsing (narrow strings only, matching StringData) ----

    pub fn parse_u32(&self) -> Option<u32> {
        if self.is_flat() {
            return self.as_flat_unchecked().content().parse_u32();
        }
        if self.is_wide() {
            return None;
        }
        let len = self.len();
        if len == 0 || len > 10 {
            return None;
        }
        let mut num: u32 = 0;
        for (i, u) in self.iter_units().enumerate() {
            let c = u as u8;
            if c.is_ascii_digit() {
                if i == 0 && c == b'0' {
                    return if len != 1 { None } else { Some(0) };
                }
                let n = (c - b'0') as u64;
                let n64 = (num as u64) * 10 + n;
                if n64 >> 32 != 0 {
                    return None;
                }
                num = n64 as u32;
            } else if i > 0 && c == b'_' {
                // skip separator
            } else {
                return None;
            }
        }
        Some(num)
    }

    pub fn parse_i64(&self) -> Option<i64> {
        if self.is_flat() {
            return self.as_flat_unchecked().content().parse_i64();
        }
        if self.is_wide() {
            return None;
        }
        let total = self.len();
        let mut units = self.iter_units();
        let minus = units.peek() == Some(b'-' as u16);
        if minus {
            units.next();
        }
        let len = total - minus as usize;
        if len == 0 {
            return None;
        }
        let mut num: i64 = 0;
        for (i, u) in units.enumerate() {
            let c = u as u8;
            if c.is_ascii_digit() {
                if i == 0 && c == b'0' {
                    return if len != 1 { None } else { Some(0) };
                }
                let n = (c - b'0') as i64;
                num = num.checked_mul(10).and_then(|x| x.checked_add(n))?;
            } else if i > 0 && c == b'_' {
                // skip separator
            } else {
                return None;
            }
        }
        if minus {
            num.checked_mul(-1)
        } else {
            Some(num)
        }
    }

    // ---- JSON quoting ----

    /// Append the double-quoted JSON form of this string to `dst`.
    ///
    /// Flat strings keep the existing `StringData` path; ropes are quoted
    /// straight from their leaves, with surrogate pairs decoded across them so
    /// the output matches a contiguous copy.
    pub(crate) fn quote_into(&self, dst: &mut StringBuf) -> Result<(), TryReserveError> {
        if self.is_flat() {
            return self.as_flat_unchecked().content().quote_into(dst);
        }

        dst.push_u8(b'"')?;
        if self.needs_escape() {
            for (_, ch) in self.iter_chars() {
                super::sub::push_escaped_char(dst, ch)?;
            }
        } else {
            for slice in self.iter_slices() {
                slice.push_all_to(dst)?;
            }
        }
        dst.push_u8(b'"')
    }

    fn needs_escape(&self) -> bool {
        for (_, c) in self.iter_chars() {
            match c {
                CharCode::Char(c) => {
                    if (c as u32) < 0x20 || c == '"' || c == '\\' {
                        return true;
                    }
                }
                CharCode::Code(_) => return true,
            }
        }
        false
    }
}

/// A flat or rope needle for the streaming search.
trait NeedleSeq {
    fn unit_len(&self) -> usize;
    fn first_unit(&self) -> Option<u16>;
    fn char_codes(&self) -> impl Iterator<Item = CharCode> + '_;
}

impl NeedleSeq for StringData {
    fn unit_len(&self) -> usize {
        self.len()
    }

    fn first_unit(&self) -> Option<u16> {
        self.get(0)
    }

    fn char_codes(&self) -> impl Iterator<Item = CharCode> + '_ {
        self.chars().map(|(_, c)| c)
    }
}

impl NeedleSeq for StringRef {
    fn unit_len(&self) -> usize {
        self.len()
    }

    fn first_unit(&self) -> Option<u16> {
        self.get(0)
    }

    fn char_codes(&self) -> impl Iterator<Item = CharCode> + '_ {
        self.iter_chars().map(|(_, c)| c)
    }
}

/// Ring-buffer search over the haystack unit stream.
///
/// The ring holds the last `needle_len` units, so each candidate costs O(m)
/// and the scan is O(n + hits·m). Under allocation failure we fall back to a
/// no-allocation restart scan that is correct but slower.
fn index_of_impl<N: NeedleSeq + ?Sized>(
    hay: &StringRef,
    needle: &N,
    start: usize,
) -> Option<usize> {
    let len = hay.len();
    let m = needle.unit_len();

    if start > len || m > len - start {
        return None;
    }
    if m == 0 {
        return Some(start);
    }

    let first = needle.first_unit().unwrap();

    let mut units = hay.iter_units();
    for _ in 0..start {
        units.next()?;
    }

    let mut ring: Vec<u16> = Vec::new();
    if ring.try_reserve_exact(m).is_err() {
        return index_of_naive(hay, needle, start, first, m);
    }
    for _ in 0..m {
        ring.push(units.next()?);
    }

    let last_candidate = len - m;
    let mut head = 0usize;
    let mut i = start;
    loop {
        if ring[head] == first && window_matches_ring(&ring, head, needle.char_codes()) {
            return Some(i);
        }
        if i == last_candidate {
            break;
        }
        ring[head] = units.next()?;
        head += 1;
        if head == m {
            head = 0;
        }
        i += 1;
    }
    None
}

/// Allocation-free fallback for [`index_of_impl`]. O(n) restart per candidate.
fn index_of_naive<N: NeedleSeq + ?Sized>(
    hay: &StringRef,
    needle: &N,
    start: usize,
    first: u16,
    m: usize,
) -> Option<usize> {
    let len = hay.len();
    let mut cursor = start;
    while let Some(i) = hay.index_of_code(first, cursor) {
        if chars_seq_eq(hay.iter_chars_range(i..i + m), needle.char_codes()) {
            return Some(i);
        }
        cursor = i + 1;
        if cursor > len || m > len - cursor {
            break;
        }
    }
    None
}

/// Compare the circular window `ring[head..head + ring.len()]` against a needle
/// code-point stream, merging surrogate pairs only inside the window.
fn window_matches_ring<I: Iterator<Item = CharCode>>(ring: &[u16], head: usize, needle: I) -> bool {
    let m = ring.len();
    let at = |k: usize| ring[(head + k) % m];

    let mut k = 0usize;
    let mut needle = needle;
    while k < m {
        let u = at(k);
        let (code, step) = if u < 0x80 {
            (CharCode::Char(u as u8 as char), 1)
        } else if (0xD800..0xDC00).contains(&u) {
            if k + 1 < m && (0xDC00..0xE000).contains(&at(k + 1)) {
                let lo = at(k + 1);
                let cp = (((u as u32) - 0xD800) << 10) + ((lo as u32) - 0xDC00) + 0x10000;
                // SAFETY: a surrogate pair always forms a valid code point.
                (CharCode::Char(unsafe { char::from_u32_unchecked(cp) }), 2)
            } else {
                (CharCode::Code(u as u32), 1)
            }
        } else if (0xDC00..0xE000).contains(&u) {
            (CharCode::Code(u as u32), 1)
        } else {
            (CharCode::Char(char::from_u32(u as u32).unwrap()), 1)
        };

        match needle.next() {
            Some(nc) if nc == code => k += step,
            Some(_) => return false,
            // `zip().all(..)` semantics: the shorter side ends the comparison.
            None => return true,
        }
    }
    true
}

#[inline]
fn chars_seq_eq<A: Iterator<Item = CharCode>, B: Iterator<Item = CharCode>>(a: A, b: B) -> bool {
    a.zip(b).all(|(x, y)| x == y)
}

#[inline]
fn units_eq<A: Iterator<Item = u16>, B: Iterator<Item = u16>>(mut a: A, mut b: B) -> bool {
    loop {
        match (a.next(), b.next()) {
            (None, None) => return true,
            (Some(x), Some(y)) if x == y => {}
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use fallible_collections::TryCollect;

    use super::*;
    use crate::{
        Runtime, ScopedContext,
        string::{RopeImpl, StringData},
    };

    fn with_ctx(f: impl FnOnce(&mut ScopedContext)) {
        let mut rt = Runtime::create().unwrap();
        let mut ctx = rt
            .create_context(ScopedContext::ECMA_CONTEXT_SETUP)
            .unwrap();
        ctx.with_new_scope(|cx| f(cx));
    }

    fn leaf(cx: &mut ScopedContext, units: &[u16]) -> StringRef {
        let buf = if units.iter().any(|&u| u >= 0x80) {
            StringBuf::Utf16(units.to_vec())
        } else {
            StringBuf::Ascii(units.iter().map(|&u| u as u8).collect())
        };
        cx.create_string_with_buf(buf).unwrap()
    }

    fn build_rope(cx: &mut ScopedContext, leaves: &[&[u16]]) -> StringRef {
        let mut parts: Vec<StringRef> = leaves.iter().map(|u| leaf(cx, u)).collect();
        let mut s = parts.remove(0);
        for p in parts {
            s = RopeImpl::create(cx, s, p).unwrap();
        }
        s
    }

    fn units_of_buf(buf: &StringBuf) -> Vec<u16> {
        match buf {
            StringBuf::Empty => Vec::new(),
            StringBuf::Ascii(v) => v.iter().map(|&b| b as u16).collect(),
            StringBuf::Utf16(v) => v.clone(),
        }
    }

    /// Compare every streamed view/operation against the flattened content.
    fn check_matches_flat(rope: StringRef, cx: &mut ScopedContext) {
        assert!(!rope.is_flat(), "test rope must not be flat");

        let flat_ref = rope.flatten(cx).unwrap();
        let flat = flat_ref.as_flat().unwrap().content();
        let flat_units = units_of_buf(&flat.to_buf().unwrap());

        let units: Vec<u16> = rope.iter_units().try_collect::<Vec<u16>>().unwrap();
        assert_eq!(units, flat_units, "unit stream differs");

        let mut sliced = Vec::new();
        for slice in rope.iter_slices() {
            match slice {
                StringSlice::Ascii(s) => sliced.extend(s.iter().map(|&b| b as u16)),
                StringSlice::Utf16(s) => sliced.extend_from_slice(s),
            }
        }
        assert_eq!(sliced, flat_units, "slice stream differs");

        let flat_chars: Vec<(usize, CharCode)> = flat.chars().map(|(r, c)| (r.start, c)).collect();
        let chars: Vec<(usize, CharCode)> = rope.iter_chars().collect();
        assert_eq!(chars, flat_chars, "code-point stream differs");

        assert_eq!(rope.utf8_len(), flat.utf8_len(), "utf8_len differs");
        assert_eq!(
            units_of_buf(&rope.to_buf().unwrap()),
            flat_units,
            "to_buf differs"
        );
        let mut appended = StringBuf::Empty;
        appended.push_ref(&rope).unwrap();
        assert_eq!(
            units_of_buf(&appended),
            flat_units,
            "StringBuf::push_ref differs"
        );

        let len = flat.len();
        let ranges = [
            0..len,
            0..0,
            1..len.saturating_sub(1).max(1),
            len.saturating_sub(3)..len,
            0..len + 5,
        ];
        for range in ranges {
            assert_eq!(
                units_of_buf(&rope.to_buf_range(range.clone()).unwrap()),
                units_of_buf(&flat.to_buf_range(range.clone()).unwrap()),
                "to_buf_range({range:?}) differs"
            );
            assert_eq!(
                rope.encode_utf8_range(range.clone(), false).as_ref(),
                flat.encode_utf8_range(range.clone(), false).as_ref(),
                "encode_utf8_range({range:?}) differs"
            );
            assert_eq!(
                rope.encode_utf8_range(range.clone(), true).as_ref(),
                flat.encode_utf8_range(range.clone(), true).as_ref(),
                "escaped encode_utf8_range({range:?}) differs"
            );
        }

        assert_eq!(
            rope.encode_utf8(false).as_ref(),
            flat.encode_utf8(false).as_ref()
        );
        assert_eq!(
            rope.encode_utf8(true).as_ref(),
            flat.encode_utf8(true).as_ref()
        );
        assert_eq!(
            rope.encode_utf8_bytes(false).as_ref(),
            flat.encode_utf8_bytes(false).as_ref()
        );
        assert_eq!(
            rope.encode_utf8_bytes(true).as_ref(),
            flat.encode_utf8_bytes(true).as_ref()
        );
        assert_eq!(
            rope.chars_lossy().collect::<Vec<_>>(),
            flat.chars_lossy().collect::<Vec<_>>()
        );
        assert_eq!(
            units_of_buf(&rope.flatten_data().to_buf().unwrap()),
            flat_units
        );
        assert!(
            rope.ascii().is_none(),
            "a rope must not lend an ascii slice"
        );

        let starts = [0usize, 1, len / 2, len.saturating_sub(1), len, len + 1];

        let mut needles = vec![StringData::Empty];
        for m in [1usize, 2, 3, 5] {
            if m <= flat_units.len() {
                needles.push(StringData::from_buf(StringBuf::Utf16(
                    flat_units[..m].to_vec(),
                )));
            }
        }
        if flat_units.len() >= 2 {
            let mid = flat_units.len() / 2;
            needles.push(StringData::from_buf(StringBuf::Utf16(
                flat_units[mid..flat_units.len().min(mid + 2)].to_vec(),
            )));
        }

        for needle in &needles {
            for &start in &starts {
                assert_eq!(
                    rope.index_of(needle, start),
                    flat.index_of(needle, start),
                    "index_of({needle:?}, {start}) differs"
                );
            }
        }

        let codes: Vec<u16> = flat_units
            .iter()
            .copied()
            .take(3)
            .chain([0xD800, 0xDC00])
            .collect();
        for code in codes {
            for &start in &starts {
                assert_eq!(
                    rope.index_of_code(code, start),
                    flat.index_of_code(code, start),
                    "index_of_code({code:#x}, {start}) differs"
                );
            }
        }

        let mut chars_to_find: Vec<CharCode> = flat.chars().take(3).map(|(_, c)| c).collect();
        chars_to_find.push(CharCode::from(0xD800u16));
        chars_to_find.push(CharCode::from(0xDC00u16));
        for ch in chars_to_find {
            for &start in &starts {
                assert_eq!(
                    rope.index_of_char(ch, start),
                    flat.index_of_char(ch, start),
                    "index_of_char({ch:?}, {start}) differs"
                );
            }
        }

        for &pos in &starts {
            for must_char in [false, true] {
                assert_eq!(
                    rope.index_of_next(pos, must_char),
                    flat.index_of_next(pos, must_char),
                    "index_of_next({pos}, {must_char}) differs"
                );
            }
        }

        for lit in ["", "a", "abc", "中", "😀", "a中", "a\u{1F600}"] {
            assert_eq!(
                rope.eq_str(lit),
                flat.eq_str(lit),
                "eq_str({lit:?}) differs"
            );
            let buf = StringBuf::from_str(lit).unwrap();
            assert_eq!(
                rope.eq_buf(&buf),
                flat.eq_buf(&buf),
                "eq_buf({lit:?}) differs"
            );
        }

        assert_eq!(rope.parse_u32(), flat.parse_u32(), "parse_u32 differs");
        assert_eq!(rope.parse_i64(), flat.parse_i64(), "parse_i64 differs");

        let mut quoted_rope = StringBuf::Empty;
        rope.quote_into(&mut quoted_rope).unwrap();
        let mut quoted_flat = StringBuf::Empty;
        flat.quote_into(&mut quoted_flat).unwrap();
        assert_eq!(
            units_of_buf(&quoted_rope),
            units_of_buf(&quoted_flat),
            "quote_into differs"
        );
    }

    /// A rope whose leaves split a surrogate pair across the boundary must
    /// still decode as one code point.
    #[test]
    fn surrogate_pair_merges_across_leaves() {
        with_ctx(|cx| {
            let hi = vec![0xD800u16; 4];
            let lo = vec![0xDC00u16; 4];
            let rope = build_rope(cx, &[&hi[..], &lo[..]]);
            let chars: Vec<(usize, CharCode)> = rope.iter_chars().collect();

            assert_eq!(chars[2], (2, CharCode::Code(0xD800)));
            assert_eq!(
                chars[3],
                (3, CharCode::Char(char::from_u32(0x10000).unwrap()))
            );
            assert_eq!(chars[4], (5, CharCode::Code(0xDC00)));
            assert_eq!(chars.len(), 7);
            let flat_ref = rope.flatten(cx).unwrap();
            assert_eq!(
                chars,
                flat_ref
                    .as_flat()
                    .unwrap()
                    .content()
                    .chars()
                    .map(|(r, c)| (r.start, c))
                    .collect::<Vec<_>>(),
                "rope chars must equal contiguous chars"
            );
        });
    }

    #[test]
    fn mixed_leaves_match_flat() {
        with_ctx(|cx| {
            let a: Vec<u16> = (0..600).map(|_| b'a' as u16).collect();
            let b: Vec<u16> = (0..600).map(|_| 0x4E2D).collect();
            let c: Vec<u16> = "abc\"\\\n中😀".encode_utf16().collect();
            let rope = build_rope(cx, &[&a[..], &b[..], &c[..]]);
            check_matches_flat(rope, cx);
        });
    }

    #[test]
    fn empty_leaves_are_harmless() {
        with_ctx(|cx| {
            let a = vec![b'x' as u16; 3];
            let empty: Vec<u16> = Vec::new();
            let b = vec![0x4E2Du16; 2];
            let rope = build_rope(cx, &[&empty[..], &a[..], &empty[..], &b[..]]);
            check_matches_flat(rope, cx);
        });
    }

    #[test]
    fn rope_needle_search_matches_flat() {
        with_ctx(|cx| {
            let hay_a: Vec<u16> = "z中".encode_utf16().collect();
            let hay_b: Vec<u16> = "中z中".encode_utf16().collect();
            let hay = build_rope(cx, &[&hay_a[..], &hay_b[..]]);

            let n_a: Vec<u16> = "中".encode_utf16().collect();
            let n_b: Vec<u16> = "z".encode_utf16().collect();
            let needle = build_rope(cx, &[&n_a[..], &n_b[..]]);

            let flat_hay_ref = hay.flatten(cx).unwrap();
            let flat_needle_ref = needle.flatten(cx).unwrap();
            let flat_hay = flat_hay_ref.as_flat().unwrap().content();
            let flat_needle = flat_needle_ref.as_flat().unwrap().content();
            for start in [0usize, 1, 2, 3, 5] {
                assert_eq!(
                    hay.index_of_str(&needle, start),
                    flat_hay.index_of(flat_needle, start),
                    "rope-needle index_of at {start} differs"
                );
            }
        });
    }

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0
        }
    }

    /// Property check: random leaf splits must produce exactly the contiguous
    /// behaviour for every streamed operation.
    #[test]
    fn random_ropes_match_flat() {
        with_ctx(|cx| {
            let mut rng = Lcg(0x9E37_79B9_7F4A_7C15);
            for _ in 0..200 {
                let n_leaves = 2 + (rng.next() % 4) as usize;
                let mut leaves: Vec<Vec<u16>> = Vec::with_capacity(n_leaves);
                for _ in 0..n_leaves {
                    let len = (rng.next() % 10) as usize;
                    let mut units = Vec::with_capacity(len);
                    for _ in 0..len {
                        let u = match rng.next() % 8 {
                            0..=3 => (rng.next() % 0x80) as u16,
                            4 => 0xD800 + (rng.next() % 0x400) as u16,
                            5 => 0xDC00 + (rng.next() % 0x400) as u16,
                            6 => 0x4E00 + (rng.next() % 0x800) as u16,
                            _ => 0x80 + (rng.next() % 0x80) as u16,
                        };
                        units.push(u);
                    }
                    leaves.push(units);
                }
                let refs: Vec<&[u16]> = leaves.iter().map(|v| v.as_slice()).collect();
                let rope = build_rope(cx, &refs);
                if rope.is_flat() {
                    continue;
                }
                check_matches_flat(rope, cx);
            }
        });
    }

    /// All streamed reads must work without ever making the rope contiguous.
    #[test]
    fn streaming_reads_avoid_flat_only_apis() {
        with_ctx(|cx| {
            let a: Vec<u16> = (0..600).map(|_| b'a' as u16).collect();
            let b: Vec<u16> = (0..600).map(|_| 0x4E2Du16).collect();
            let rope = build_rope(cx, &[&a[..], &b[..]]);
            assert!(!rope.is_flat());

            let _: Vec<u16> = rope.iter_units().try_collect().unwrap();
            let _: Vec<(usize, CharCode)> = rope.iter_chars().collect();
            let _ = rope.iter_slices().count();
            let _ = rope.utf8_len();
            let needle = StringData::from_buf(StringBuf::from_str("中").unwrap());
            let _ = rope.index_of(&needle, 0);
            let _ = rope.index_of_char('a', 0);
            let _ = rope.index_of_next(0, true);
            let _ = rope.to_buf().unwrap();
            let _ = rope.to_buf_range(1..5).unwrap();
            let _ = rope.eq_str("abc");
            let _ = rope.eq_buf(&StringBuf::from_str("abc").unwrap());
            let _ = rope.parse_u32();
            let _ = rope.encode_utf8(false);
            let _ = rope.encode_utf8(true);
            let _ = rope.encode_utf8_bytes(false);
            let _ = rope.encode_utf8_range(1..5, true);
            let _ = rope.chars_lossy().count();
            let _ = rope.chars_range_lossy(1..5).count();
            let _ = rope.flatten_data();
            assert!(rope.ascii().is_none());
            let mut quoted = StringBuf::Empty;
            rope.quote_into(&mut quoted).unwrap();
        });
    }

    /// Public flat access is checked: a rope reports `None`, never a panic.
    #[test]
    fn as_flat_is_none_for_rope() {
        with_ctx(|cx| {
            let a: Vec<u16> = (0..600).map(|_| b'a' as u16).collect();
            let b: Vec<u16> = (0..600).map(|_| 0x4E2Du16).collect();
            let rope = build_rope(cx, &[&a[..], &b[..]]);
            assert!(rope.as_flat().is_none());

            let flat = rope.flatten(cx).unwrap();
            let flat = flat.as_flat().expect("flatten returns a flat handle");
            assert_eq!(flat.content().len(), rope.len());
        });
    }
}
