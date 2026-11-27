// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

use std::collections::TryReserveError;

use crate::string::{CharCode, CharCodeDecoder, StringBuf, StringData, Utf8Stream, Utf16Stream};

impl StringData {
    #[allow(clippy::too_many_arguments)]
    pub fn substitution_buf<NC: FnMut(&str) -> Result<Option<StringData>, i32>>(
        matched: &Self,     // 匹配到的子字符串（对应 $&）
        str: &Self,         // 原字串
        position: usize,    // 匹配发生的位置索引
        replacement: &Self, // 替换字符串或替换函数。
        captures: impl FnMut(usize) -> Result<Option<StringData>, i32>, // 捕获（对应 $1, $2 等）
        captures_len: usize, // 最大捕获ID
        has_named_captures: bool, // enable named_captures
        named_captures: NC, // 命名捕获（对应 $<name>）
    ) -> Result<StringBuf, Option<TryReserveError>> {
        do_substitution(
            str,
            position,
            matched,
            replacement,
            captures,
            captures_len,
            has_named_captures,
            named_captures,
        )
    }

    /// make quoted string
    pub fn quote(&self) -> Result<StringBuf, TryReserveError> {
        let mut buf = StringBuf::with_capacity(self.len() + 2, false)?;
        self.quote_into(&mut buf)?;
        Ok(buf)
    }

    /// Append a double-quoted (JSON) form of `self` to `dst`.
    ///
    /// Writing straight into the caller's buffer avoids allocating a temporary
    /// `StringBuf` and copying it back for every value. When the content needs
    /// no escaping the whole slice is appended in one bulk copy.
    pub fn quote_into(&self, dst: &mut StringBuf) -> Result<(), TryReserveError> {
        match self {
            Self::Empty | Self::Ident => {
                dst.push_u8(b'"')?;
                dst.push_u8(b'"')?;
                Ok(())
            }
            Self::Ascii(s) => quote_bytes_into(s, dst),
            Self::AsciiStatic(s) => quote_bytes_into(s.as_bytes(), dst),
            Self::Utf16(s) => quote_utf16_into(s, dst),
        }
    }
}

/// 该函数是 JavaScript 正则替换功能的核心实现，处理了替换字符串中的所有特殊模式，确保符合 ECMAScript 规范要求。
///
/// 实现 JavaScript 字符串替换中的特殊替换模式（如 $&, $1, `$`` 等）
/// 对应规范：ECMAScript 的 GetSubstitution 抽象操作.
/// 返回: 包含替换后的字符串值
#[allow(clippy::too_many_arguments)]
fn do_substitution<NC: FnMut(&str) -> Result<Option<StringData>, i32>>(
    str: &StringData,                                                   // 原始字符串。
    position: usize,                                                    // 匹配发生的位置索引
    matched: &StringData,     // 匹配到的子字符串（对应 $&）
    replacement: &StringData, // 替换字符串或替换函数。
    mut captures: impl FnMut(usize) -> Result<Option<StringData>, i32>, // 捕获（对应 $1, $2 等）
    captures_len: usize,      // 最大捕获ID
    has_named_captures: bool, // enable named_captures handler
    mut named_captures: NC,   // 命名捕获（对应 $<name>）
) -> Result<StringBuf, Option<TryReserveError>> {
    // alloc result string buf
    let mut sbuf = StringBuf::with_capacity(matched.len(), false)?;
    let mut replace_chars = replacement.chars();

    // escape $-patterns in `replacement`
    while let Some((_, c)) = replace_chars.next() {
        if c == CharCode::Char('$') {
            if let Some((_, c1)) = replace_chars.next() {
                match c1 {
                    CharCode::Char('$') => {
                        // $$ -> $
                        sbuf.push_u8(b'$')?;
                    }
                    CharCode::Char('&') => {
                        // $& -> matched
                        sbuf.push_content(matched)?;
                    }
                    CharCode::Char('`') => {
                        // $` -> str[0..position]
                        sbuf.push_content_range(str, 0..position)?;
                    }
                    CharCode::Char('\'') => {
                        // $' -> str[position+matched.len()..]
                        sbuf.push_content_range(str, (position + matched.len())..str.len())?;
                    }
                    CharCode::Char(a @ ('0'..='9')) => {
                        // $k -> captures[k]
                        let mut id = a as u32 - '0' as u32;
                        if let Some((CharCode::Char(c2), _)) = replace_chars.current_char()
                            && c2.is_ascii_digit()
                        {
                            let n1 = id * 10 + (c2 as u32 - '0' as u32);
                            if (1..captures_len as u32).contains(&n1) {
                                id = n1;
                                replace_chars.seek_relative(1); // consume digit
                            }
                        }

                        if (1..captures_len as u32).contains(&id) {
                            if let Some(s) = captures(id as usize).map_err(|_| None)? {
                                sbuf.push_content(&s).map_err(Some)?;
                            }
                        } else {
                            sbuf.push_char(c)?; // $ 
                            sbuf.push_char(a)?; // 0
                        }
                    }
                    CharCode::Char('<') if has_named_captures => {
                        // $<name> -> names_captures[name]
                        let name_start = sbuf.len();
                        sbuf.push_str("$<")?;

                        for (_, c1) in replace_chars.by_ref() {
                            if c1 == CharCode::Char('>') {
                                let name = sbuf
                                    .chars_since(name_start)
                                    .map(|(_, c)| match c {
                                        CharCode::Char(c) => c,
                                        CharCode::Code(_) => '\u{FFFD}',
                                    })
                                    .skip(2) // chop leading $<
                                    .collect::<String>();

                                sbuf.drain(name_start..sbuf.len());
                                if let Some(s) = named_captures(&name).map_err(|_| None)? {
                                    sbuf.push_content(&s)?;
                                }
                                break; // end of $<...>
                            } else {
                                sbuf.push_char(c1)?;
                            }

                            sbuf.try_reserve(8)?;
                        }
                    }
                    _ => {
                        sbuf.push_char(c)?;
                        sbuf.push_char(c1)?;
                    }
                }
            } else {
                sbuf.push_char(c)?; // '$'
            }
        } else {
            sbuf.push_char(c)?;
        }

        sbuf.try_reserve(8)?;
    }

    Ok(sbuf)
}

impl StringBuf {
    /// make quoted string from buf
    pub fn quote(&self) -> Result<Self, TryReserveError> {
        let mut dst = Self::with_capacity(self.len() + 2, false)?;
        self.quote_into(&mut dst)?;
        Ok(dst)
    }

    /// Append a double-quoted (JSON) form of `self` to `dst`.
    pub fn quote_into(&self, dst: &mut Self) -> Result<(), TryReserveError> {
        match self {
            Self::Empty => {
                dst.push_u8(b'"')?;
                dst.push_u8(b'"')?;
                Ok(())
            }
            Self::Ascii(s) => quote_bytes_into(s, dst),
            Self::Utf16(s) => quote_utf16_into(s, dst),
        }
    }
}

/// Bytes that force the slow, escaping path: control chars, `"` and `\`.
#[inline]
fn bytes_need_escape(src: &[u8]) -> bool {
    src.iter().any(|&b| b < 0x20 || b == b'"' || b == b'\\')
}

/// Code units that force the slow, escaping path.
///
/// Valid surrogate pairs (which decode to a non-BMP `Char`) never need
/// escaping; a lone surrogate is a broken code point and is escaped as
/// `\uXXXX`, matching the streaming decoder.
#[inline]
fn utf16_needs_escape(src: &[u16]) -> bool {
    let mut i = 0;
    while i < src.len() {
        let u = src[i];
        if u < 0x20 || u == b'"' as u16 || u == b'\\' as u16 {
            return true;
        }
        if (0xD800..0xDC00).contains(&u) {
            if i + 1 < src.len() && (0xDC00..0xE000).contains(&src[i + 1]) {
                i += 2;
                continue;
            }
            return true; // lone high surrogate
        }
        if (0xDC00..0xE000).contains(&u) {
            return true; // lone low surrogate
        }
        i += 1;
    }
    false
}

fn quote_bytes_into(src: &[u8], dst: &mut StringBuf) -> Result<(), TryReserveError> {
    dst.push_u8(b'"')?;
    if bytes_need_escape(src) {
        quote_stream_into(Utf8Stream::new(src), dst)?;
    } else {
        dst.push_u8_slice(src)?;
    }
    dst.push_u8(b'"')
}

fn quote_utf16_into(src: &[u16], dst: &mut StringBuf) -> Result<(), TryReserveError> {
    dst.push_u8(b'"')?;
    if utf16_needs_escape(src) {
        quote_stream_into(Utf16Stream::new(src), dst)?;
    } else {
        dst.push_u16_slice(src)?;
    }
    dst.push_u8(b'"')
}

/// Append the leading `"`, the escaped content and the trailing `"`.
fn quote_stream_into<S: CharCodeDecoder>(
    src: S,
    dst: &mut StringBuf,
) -> Result<(), TryReserveError> {
    for (_, ch) in src {
        push_escaped_char(dst, ch)?;
    }

    Ok(())
}

/// Append one escaped character (without surrounding quotes) to `dst`.
pub(crate) fn push_escaped_char(dst: &mut StringBuf, ch: CharCode) -> Result<(), TryReserveError> {
    if dst.capacity() - dst.len() < 6 {
        dst.try_reserve(64)?;
    }

    match ch {
        CharCode::Char('\t') => dst.push_u8_slice(b"\\t"),
        CharCode::Char('\r') => dst.push_u8_slice(b"\\r"),
        CharCode::Char('\n') => dst.push_u8_slice(b"\\n"),
        CharCode::Char('\u{0008}') => dst.push_u8_slice(b"\\b"),
        CharCode::Char('\u{000C}') => dst.push_u8_slice(b"\\f"),
        CharCode::Char('"') => dst.push_u8_slice(b"\\\""),
        CharCode::Char('\\') => dst.push_u8_slice(b"\\\\"),
        CharCode::Char(c) if (c as u32) < 32 => push_unicode_escape(dst, c as u32),
        CharCode::Char(c) => dst.push_char(c),
        CharCode::Code(c) => push_unicode_escape(dst, c),
    }
}

/// Append `\uXXXX` (lowercase hex) for a 16-bit code.
#[inline]
fn push_unicode_escape(dst: &mut StringBuf, code: u32) -> Result<(), TryReserveError> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = [b'\\', b'u', 0, 0, 0, 0];
    for (k, slot) in out[2..].iter_mut().enumerate() {
        *slot = HEX[((code >> (12 - 4 * k as u32)) & 0xF) as usize];
    }
    dst.push_u8_slice(&out)
}
