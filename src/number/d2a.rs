// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: Copyright (c) 2025-2026 John Ray <996351336@qq.com>

use std::{borrow::Cow, ffi::CStr};

use super::MAX_SAFE_INTEGER;

// radix != 10 is only supported with flags = JS_DTOA_VAR_FORMAT
// use as many digits as necessary
pub const JS_DTOA_VAR_FORMAT: i32 = 0;
/// use n_digits significant digits (1 <= n_digits <= 101)
pub const JS_DTOA_FIXED_FORMAT: i32 = 1;
/// force fractional format: [-]dd.dd with n_digits fractional digits
pub const JS_DTOA_FRAC_FORMAT: i32 = 2;
/// force exponential notation either in fixed or variable format
pub const JS_DTOA_FORCE_EXP: i32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundingMode {
    FE_TONEAREST,
    FE_DOWNWARD,
    FE_UPWARD,
    FE_TOWARDZERO,
}

impl RoundingMode {
    pub fn round(&self, v: f64) -> f64 {
        match self {
            Self::FE_TONEAREST => {
                let f = v.fract();
                if f > 0.5 {
                    v.ceil()
                } else if f < 0.5 {
                    v.floor()
                } else {
                    v
                }
            }
            Self::FE_DOWNWARD => v.floor(),
            Self::FE_UPWARD => v.ceil(),
            Self::FE_TOWARDZERO => v.trunc(),
        }
    }

    pub fn roundn(&self, v: f64, decimals: u32) -> f64 {
        let scale = 10_f64.powi(decimals as i32);
        self.round(v * scale) / scale
    }
}

/// format an f64
pub(crate) fn f64_stringify(
    num: f64,
    radix: u32,
    fixed_digits: Option<u32>, // limit count of digits after decimal point
    flags: i32,
) -> Cow<'static, str> {
    // fast path
    if !num.is_finite() {
        return if num.is_nan() {
            "NaN"
        } else if num.is_sign_negative() {
            "-Infinity"
        } else {
            "Infinity"
        }
        .into();
    } else if flags == JS_DTOA_VAR_FORMAT
        && num.fract() == 0.0
        && (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&(num as i64))
    {
        // safe integer
        let mut buf = [0u8; 65];
        unsafe {
            let p = i64toa(buf.as_mut_ptr(), num as i64, radix);
            return CStr::from_ptr(p.cast())
                .to_string_lossy()
                .into_owned()
                .into();
        }
    }

    let num = if num == 0.0 {
        0.0 // -0 to 0
    } else {
        num
    };

    if flags == JS_DTOA_FRAC_FORMAT {
        if let Some(p) = fixed_digits {
            format!("{:.1$}", num, p as usize)
        } else {
            format!("{num}")
        }
        .into()
    } else {
        let force_exp = flags & JS_DTOA_FORCE_EXP != 0;
        let is_fixed = flags & JS_DTOA_FIXED_FORMAT == JS_DTOA_FIXED_FORMAT;

        if force_exp {
            // force scientific notation
            f64_scientific(num, fixed_digits, true)
        } else if is_fixed {
            // fixed number of digits
            let n_max = fixed_digits.unwrap_or(21);
            debug_assert!(n_max > 0);

            let t0 = format!("{:.1$e}", num.abs(), 0);
            let mut parts = t0.splitn(2, 'e');
            let mentissa = parts.next().unwrap();
            let exp = parts.next().unwrap().parse::<i32>().unwrap();

            let n = mentissa.len() as u32 - if mentissa.contains('.') { 1 } else { 0 };
            let cnt = n as i32 + exp;

            if cnt > -6 && cnt <= n_max as i32 {
                format!("{:.1$}", num, (n_max as i32 - cnt) as usize).into()
            } else {
                // use scientific notation with round=n_max-1
                f64_scientific(num, Some(n_max - 1), true)
            }
        } else {
            // variable format
            if num == 0.0 || (1e-6..1e21).contains(&num.abs()) {
                if let Some(p) = fixed_digits {
                    format!("{:.1$}", num, p as usize)
                } else {
                    format!("{num}")
                }
                .into()
            } else {
                // use scientific notation
                f64_scientific(num, fixed_digits, true)
            }
        }
    }
}

// 'round': limit count of digits after decimal point
fn f64_scientific(num: f64, round: Option<u32>, exp_plus_sign: bool) -> Cow<'static, str> {
    let mut t = if let Some(p) = round {
        let t0 = format!("{:.1$e}", num, p as usize + 1);
        let i = t0.find('e').unwrap();
        let exp = t0[i + 1..].parse::<i32>().unwrap();
        let mentissa = &t0[0..i];

        if let Some(b'5') = mentissa.as_bytes().get(p as usize + 2) {
            // 检测是否为中间值(x.5)
            let m: f64 = num / 10_f64.powi(exp);

            let is_tie = if (1e-15..=1e15).contains(&num.abs()) {
                // fast path: 小数字使用容差比较来避免浮点数精度问题
                let factor = 10_f64.powi(p as i32);
                let scaled = m * factor;
                (scaled.fract() - 0.5).abs() < 1e-10
                    && (scaled.abs() - scaled.abs().floor() - 0.5).abs() < 1e-10
            } else {
                // slow path: 大数字使用精确的比较
                f64_round_is_tie(num, p as _)
            };

            // Note:
            // ECMAScript规定，如果四舍五入是中间值，则用round away from zero模式。
            // 否则用round to nearest
            if is_tie {
                let rnd = if num.is_sign_negative() {
                    RoundingMode::FE_DOWNWARD
                } else {
                    RoundingMode::FE_UPWARD
                };
                return format!("{:.1$}e{exp:+}", rnd.roundn(m, p), p as usize).into();
            }
        }

        // round to nearest
        format!("{:.1$e}", num, p as usize)
    } else {
        format!("{num:e}")
    };

    if exp_plus_sign {
        // add '+' for positive exp
        let i = t.find('e').unwrap();
        let exp = t[i + 1..].parse::<i32>().unwrap();
        if exp >= 0 {
            t = format!("{}e+{}", &t[..i], exp)
        }
    }

    t.into()
}

/// 检测四舍五入是否为中间值
fn f64_round_is_tie(num: f64, precision: usize) -> bool {
    // 1. 使用字符串表示来精确解析数字
    let num_str = format!("{:.16e}", num);
    let mut parts = num_str.splitn(2, 'e');
    let base_part = parts.next().unwrap();
    // let exponent_part = parts.next().unwrap_or("0");

    // 2. 解析尾数和指数
    // let exponent = exponent_part.parse::<i32>().unwrap_or(0);
    let mut base_parts = base_part.splitn(2, '.');
    let int_part = base_parts.next().unwrap();
    let dec_part = base_parts.next().unwrap_or("0");

    // 3. 重建精确的尾数
    let full_mantissa = format!("{}{}", int_part, dec_part);
    let mantissa = full_mantissa.parse::<f64>().unwrap_or(0.0) / 10_f64.powi(dec_part.len() as i32);
    let mantissa = if num < 0.0 { -mantissa } else { mantissa };

    // 4. 计算缩放后的值
    let factor = 10_f64.powi(precision as i32);
    let scaled = mantissa * factor;

    // 5. 更精确的中间值检测
    // 获取需要判断的位
    let digits = format!("{:.20}", scaled.abs());
    let mut digit_parts = digits.split('.');
    let _int_part = digit_parts.next().unwrap_or("0");
    let dec_part = digit_parts.next().unwrap_or("0");

    // 检查是否正好是x.50000...
    let is_half = dec_part.starts_with("5") && dec_part.chars().skip(1).all(|c| c == '0');

    // 检查整数部分是否是整数
    let is_whole = scaled.fract().abs() < 1e-10;

    is_half && is_whole
}

// 2 <= base <= 36
unsafe fn i64toa(buf: *mut u8, mut n: i64, base: u32) -> *mut u8 {
    let mut is_neg = 0;

    if n < 0 {
        is_neg = 1;
        n = -n;
    }

    let mut q = buf;

    // 在 unsafe fn 里显式使用 unsafe 块包住原始指针操作
    unsafe {
        // 从缓冲区末尾向前写（NUL 终止符放在最后），保证所有写入都在 buf 范围内，
        // 避免原先从 buf-1 向前写导致的栈缓冲区下溢（UB，会污染相邻栈内存，
        // 使 ToString 大整数结果带前导 NUL，进而破坏基于整数键名的属性枚举）。
        q = q.add(64);
        *q = b'\0';

        loop {
            let digit = (n as u64) % (base as u64);
            n /= base as i64;

            q = q.offset(-1);
            if digit < 10 {
                *q = digit as u8 + b'0';
            } else {
                *q = digit as u8 - 10 + b'a';
            }

            if n == 0 {
                break;
            }
        }

        if is_neg != 0 {
            q = q.offset(-1);
            *q = b'-';
        }

        q
    }
}
