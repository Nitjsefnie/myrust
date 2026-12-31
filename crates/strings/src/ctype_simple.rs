// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, strings/ctype-simple.cc and strings/ctype-bin.cc.

//! Character sets of one byte, and `binary`; the numbers of all that contain ASCII.

use mysys::dtoa::my_strtod;
use mysys::my_strtoll10::{MY_ERRNO_EDOM, MY_ERRNO_ERANGE};

use crate::charset_info::*;
use crate::ctype::{MatchT, StrNum, my_strxfrm_pad, stack_overrun};
use crate::tables::FROM_UNI;

/// Adds one byte to the two numbers of the old hash.
#[inline(always)]
pub(crate) fn hash_add(nr1: &mut u64, nr2: &mut u64, value: u64) {
    *nr1 ^= ((*nr1 & 63).wrapping_add(*nr2))
        .wrapping_mul(value)
        .wrapping_add(*nr1 << 8);
    *nr2 = nr2.wrapping_add(3);
}

/// `skip_trailing_space`: the string without the spaces at its end.
#[inline]
pub(crate) fn skip_trailing_space(s: &[u8]) -> &[u8] {
    let mut len = s.len();
    while len >= 8 && s[len - 8..len] == [b' '; 8] {
        len -= 8;
    }
    while len > 0 && s[len - 1] == b' ' {
        len -= 1;
    }
    &s[..len]
}

/// The sign of comparing what is left of the longer string with spaces; `swap` is -1 if it is the second one.
#[inline]
pub(crate) fn compare_with_spaces(rest: &[u8], swap: i32) -> i32 {
    match rest.iter().find(|&&c| c != b' ') {
        None => 0,
        Some(&c) if c < b' ' => -swap,
        Some(_) => swap,
    }
}

fn weight_difference(map: &[u8; 256], a: &[u8], b: &[u8]) -> i32 {
    for (&x, &y) in a.iter().zip(b) {
        let (x, y) = (map[x as usize], map[y as usize]);
        if x != y {
            return x as i32 - y as i32;
        }
    }
    0
}

pub(crate) fn my_strnncoll_simple(map: &[u8; 256], s: &[u8], t: &[u8], t_is_prefix: bool) -> i32 {
    match weight_difference(map, s, t) {
        0 if t_is_prefix && s.len() > t.len() => 0,
        0 => s.len().cmp(&t.len()) as i32,
        difference => difference,
    }
}

pub(crate) fn my_strnncollsp_simple(map: &[u8; 256], a: &[u8], b: &[u8]) -> i32 {
    match weight_difference(map, a, b) {
        0 => {
            let (rest, swap) = if a.len() < b.len() {
                (&b[a.len()..], -1)
            } else {
                (&a[b.len()..], 1)
            };
            let space = map[b' ' as usize];
            match rest.iter().map(|&c| map[c as usize]).find(|&w| w != space) {
                None => 0,
                Some(w) if w < space => -swap,
                Some(_) => swap,
            }
        }
        difference => difference,
    }
}

pub(crate) fn my_strnxfrm_simple(cs: &CharsetInfo, dst: &mut [u8], nweights: u32, src: &[u8], flags: u32) -> usize {
    let map = cs.sort_order();
    let len = dst.len().min(nweights as usize).min(src.len());
    for (d, &s) in dst.iter_mut().zip(&src[..len]) {
        *d = map[s as usize];
    }
    my_strxfrm_pad(cs, dst, len, nweights - len as u32, flags)
}

pub(crate) fn my_hash_sort_simple(map: &[u8; 256], key: &[u8], nr1: &mut u64, nr2: &mut u64) {
    for &c in skip_trailing_space(key) {
        hash_add(nr1, nr2, map[c as usize] as u64);
    }
}

/// The hash of `binary`; for the `_bin` collations of 8-bit character sets the spaces at the end are taken off before.
pub(crate) fn my_hash_sort_bin(key: &[u8], nr1: &mut u64, nr2: &mut u64) {
    for &c in key {
        hash_add(nr1, nr2, c as u64);
    }
}

/// Compares two strings that end with their slices or before a zero.
pub(crate) fn my_strcasecmp_8bit(map: &[u8; 256], s: &[u8], t: &[u8]) -> i32 {
    let at = |s: &[u8], i: usize| map[s.get(i).copied().unwrap_or(0) as usize];
    let mut i = 0;
    while at(s, i) == at(t, i) {
        if s.get(i).copied().unwrap_or(0) == 0 {
            return 0;
        }
        i += 1;
    }
    at(s, i) as i32 - at(t, i) as i32
}

/// `strcmp`
pub(crate) fn my_strcasecmp_bin(s: &[u8], t: &[u8]) -> i32 {
    let end = |s: &[u8]| s.iter().position(|&c| c == 0).unwrap_or(s.len());
    s[..end(s)].cmp(&t[..end(t)]) as i32
}

#[inline(always)]
pub(crate) fn my_mb_wc_8bit(cs: &CharsetInfo, s: &[u8]) -> (i32, u32) {
    let Some(&c) = s.first() else {
        return (MY_CS_TOOSMALL, 0);
    };
    let wc = cs.tab_to_uni.expect("an 8-bit character set").get(c);
    (if wc == 0 && c != 0 { -1 } else { 1 }, wc as u32)
}

#[inline(always)]
pub(crate) fn my_wc_mb_8bit(cs: &CharsetInfo, wc: u32, s: &mut [u8]) -> i32 {
    let Some(s) = s.first_mut() else {
        return MY_CS_TOOSMALL;
    };
    for idx in cs.tab_from_uni.expect("an 8-bit character set") {
        if idx.from as u32 <= wc && wc <= idx.to as u32 {
            *s = FROM_UNI[idx.tab as usize + (wc - idx.from as u32) as usize];
            return if *s == 0 && wc != 0 { MY_CS_ILUNI } else { 1 };
        }
    }
    MY_CS_ILUNI
}

pub(crate) fn my_mb_wc_bin(s: &[u8]) -> (i32, u32) {
    match s.first() {
        None => (MY_CS_TOOSMALL, 0),
        Some(&c) => (1, c as u32),
    }
}

pub(crate) fn my_wc_mb_bin(wc: u32, s: &mut [u8]) -> i32 {
    match s.first_mut() {
        None => MY_CS_TOOSMALL,
        Some(s) if wc < 256 => {
            *s = wc as u8;
            1
        }
        Some(_) => MY_CS_ILUNI,
    }
}

/// `my_wildcmp_8bit` with `conv` = the sort order, `my_wildcmp_bin` with the byte itself. The latter compares signed bytes
/// with the wildcards, so 0xFF is one where there is none (-1).
pub(crate) fn my_wildcmp_8bit<F: Fn(u8) -> u8 + Copy>(
    conv: F,
    signed: bool,
    str: &[u8],
    wild: &[u8],
    (escape, w_one, w_many): (i32, i32, i32),
    recurse_level: i32,
) -> i32 {
    let wide = |c: u8| if signed { c as i8 as i32 } else { c as i32 };
    let mut result = -1; // not found, using wildcards
    if stack_overrun(recurse_level) {
        return -1;
    }
    let (mut s, mut w) = (0, 0);
    while w != wild.len() {
        while wide(wild[w]) != w_many && wide(wild[w]) != w_one {
            if wide(wild[w]) == escape && w + 1 != wild.len() {
                w += 1;
            }
            if s == str.len() || conv(wild[w]) != conv(str[s]) {
                return 1;
            }
            w += 1;
            s += 1;
            if w == wild.len() {
                return (s != str.len()) as i32;
            }
            result = 1; // found an anchor character
        }
        if wide(wild[w]) == w_one {
            loop {
                if s == str.len() {
                    return result;
                }
                s += 1;
                w += 1;
                if w >= wild.len() || wide(wild[w]) != w_one {
                    break;
                }
            }
            if w == wild.len() {
                break;
            }
        }
        if wide(wild[w]) == w_many {
            w += 1;
            while w != wild.len() {
                if wide(wild[w]) == w_one {
                    if s == str.len() {
                        return -1;
                    }
                    s += 1;
                } else if wide(wild[w]) != w_many {
                    break;
                }
                w += 1;
            }
            if w == wild.len() {
                return 0;
            }
            if s == str.len() {
                return -1;
            }
            if wild[w] as i32 == escape && w + 1 != wild.len() {
                w += 1;
            }
            let cmp = conv(wild[w]);
            w += 1;
            loop {
                match str[s..].iter().position(|&c| conv(c) == cmp) {
                    None => return -1,
                    Some(skipped) => s += skipped + 1,
                }
                let tmp = my_wildcmp_8bit(
                    conv,
                    signed,
                    &str[s..],
                    &wild[w..],
                    (escape, w_one, w_many),
                    recurse_level + 1,
                );
                if tmp <= 0 {
                    return tmp;
                }
                if s == str.len() {
                    return -1;
                }
            }
        }
    }
    (s != str.len()) as i32
}

/// Fills `min_str` and `max_str` to their ends and returns the lengths of the two bounds.
pub(crate) fn my_like_range_simple(
    cs: &CharsetInfo,
    ptr: &[u8],
    (escape, w_one, w_many): (u8, u8, u8),
    min_str: &mut [u8],
    max_str: &mut [u8],
) -> Option<(usize, usize)> {
    let res_length = min_str.len();
    let max_sort_char = cs.max_sort_char as u8;
    let mut p = 0;
    let mut out = 0;
    let mut charlen = res_length / cs.mbmaxlen as usize;
    while p != ptr.len() && out != res_length && charlen > 0 {
        charlen -= 1;
        let mut c = ptr[p];
        if c == escape && p + 1 != ptr.len() {
            p += 1;
            c = ptr[p];
        } else if c == w_one {
            min_str[out] = 0;
            max_str[out] = max_sort_char;
            out += 1;
            p += 1;
            continue;
        } else if c == w_many {
            let min_length = if cs.is_binsort() { out } else { res_length };
            min_str[out..].fill(0);
            max_str[out..].fill(max_sort_char);
            return Some((min_length, res_length));
        }
        min_str[out] = c;
        max_str[out] = c;
        out += 1;
        p += 1;
    }
    min_str[out..].fill(b' ');
    max_str[out..].fill(b' ');
    Some((out, out))
}

/// `my_instr_simple`, `my_instr_bin`
pub(crate) fn my_instr_8bit(conv: impl Fn(u8) -> u8 + Copy, b: &[u8], s: &[u8]) -> Option<MatchT> {
    let Some((&first, tail)) = s.split_first() else {
        return Some(MatchT { end: 0, mb_len: 0 });
    };
    if s.len() > b.len() {
        return None;
    }
    let first = conv(first);
    let equal = |i: usize| b[i + 1..].iter().zip(tail).all(|(&x, &y)| conv(x) == conv(y));
    (0..=b.len() - s.len())
        .find(|&i| conv(b[i]) == first && equal(i))
        .map(|i| MatchT { end: i, mb_len: i })
}

/// Digits of a number in any base, behind blanks and a sign.
struct Digits {
    negative: bool,
    value: u64,
    overflow: bool,
    end: usize,
}

/// The common part of `my_strntol_8bit` and its three siblings; `max` is the largest number of the unsigned type.
fn digits(cs: &CharsetInfo, s: &[u8], base: u32, max: u64) -> Option<Digits> {
    let mut i = 0;
    while i < s.len() && cs.isspace(s[i]) {
        i += 1;
    }
    let negative = *s.get(i)? == b'-';
    if negative || s[i] == b'+' {
        i += 1;
    }
    let first = i;
    let (mut value, mut overflow) = (0u64, false);
    while let Some(digit) = s.get(i).and_then(|&c| (c as char).to_digit(36)).filter(|&d| d < base) {
        match value.checked_mul(base as u64).and_then(|v| v.checked_add(digit as u64)) {
            Some(v) if v <= max => value = v,
            _ => overflow = true,
        }
        i += 1;
    }
    (i != first).then_some(Digits {
        negative,
        value,
        overflow,
        end: i,
    })
}

fn no_conversion<T: Default>() -> StrNum<T> {
    StrNum {
        value: T::default(),
        end: 0,
        error: MY_ERRNO_EDOM,
    }
}

fn found<T>(value: T, end: usize, overflow: bool) -> StrNum<T> {
    StrNum {
        value,
        end,
        error: if overflow { MY_ERRNO_ERANGE } else { 0 },
    }
}

fn signed(d: Option<Digits>, min: i64, max: i64) -> StrNum<i64> {
    let Some(d) = d else {
        return no_conversion();
    };
    let limit = if d.negative { min.unsigned_abs() } else { max as u64 };
    if d.overflow || d.value > limit {
        return found(if d.negative { min } else { max }, d.end, true);
    }
    let value = d.value as i64;
    found(if d.negative { value.wrapping_neg() } else { value }, d.end, false)
}

fn unsigned(d: Option<Digits>, max: u64) -> StrNum<u64> {
    let Some(d) = d else {
        return no_conversion();
    };
    if d.overflow {
        return found(max, d.end, true);
    }
    found(if d.negative { d.value.wrapping_neg() } else { d.value }, d.end, false)
}

/// The number is one of 32 bits.
pub(crate) fn my_strntol_8bit(cs: &CharsetInfo, s: &[u8], base: u32) -> StrNum<i64> {
    signed(digits(cs, s, base, u32::MAX as u64), i32::MIN as i64, i32::MAX as i64)
}

/// The number is one of 32 bits, but a negative one is negated in 64.
pub(crate) fn my_strntoul_8bit(cs: &CharsetInfo, s: &[u8], base: u32) -> StrNum<u64> {
    unsigned(digits(cs, s, base, u32::MAX as u64), u32::MAX as u64)
}

pub(crate) fn my_strntoll_8bit(cs: &CharsetInfo, s: &[u8], base: u32) -> StrNum<i64> {
    signed(digits(cs, s, base, u64::MAX), i64::MIN, i64::MAX)
}

pub(crate) fn my_strntoull_8bit(cs: &CharsetInfo, s: &[u8], base: u32) -> StrNum<u64> {
    unsigned(digits(cs, s, base, u64::MAX), u64::MAX)
}

pub(crate) fn my_strntod_8bit(s: &[u8]) -> StrNum<f64> {
    let read = my_strtod(s);
    StrNum {
        value: read.value,
        end: read.end,
        error: if read.overflow { MY_ERRNO_ERANGE } else { 0 },
    }
}

/// Reads a decimal number with point and exponent and rounds it to an integer, halves away from zero.
pub(crate) fn my_strntoull10rnd_8bit(s: &[u8], unsigned_flag: bool) -> StrNum<u64> {
    const CUTOFF: u64 = u64::MAX / 10;
    const CUTLIM: u64 = u64::MAX % 10;
    const DIGITS_IN_ULONGLONG: i32 = 20;
    let digit = |i: usize| s.get(i).filter(|c| c.is_ascii_digit()).map(|c| (c - b'0') as u64);
    let edom = |end| StrNum {
        value: 0,
        end,
        error: MY_ERRNO_EDOM,
    };
    let mut i = 0;
    while i < s.len() && (s[i] == b' ' || s[i] == b'\t') {
        i += 1;
    }
    if i >= s.len() {
        return edom(i);
    }
    let negative = s[i] == b'-';
    if negative || s[i] == b'+' {
        i += 1;
        if i == s.len() {
            return edom(i);
        }
    }
    let too_big = |end| {
        let value = match (unsigned_flag, negative) {
            (true, true) => 0,
            (true, false) => u64::MAX,
            (false, true) => i64::MIN as u64,
            (false, false) => i64::MAX as u64,
        };
        found(value, end, true)
    };
    let with_sign = |ull: u64, end| {
        if unsigned_flag {
            return if negative {
                found(0, end, ull != 0)
            } else {
                found(ull, end, false)
            };
        }
        if ull
            > if negative {
                i64::MIN.unsigned_abs()
            } else {
                i64::MAX as u64
            }
        {
            return too_big(end);
        }
        found(if negative { ull.wrapping_neg() } else { ull }, end, false)
    };

    let beg = i;
    let (mut ull, mut digits, mut addon) = (0u64, 0, false);
    let mut dot: Option<usize> = None;
    let mut shift: Option<i32> = None;
    while i < s.len() {
        let Some(ch) = digit(i) else {
            if s[i] == b'.' && dot.is_none() {
                dot = Some(i + 1);
                i += 1;
                continue;
            }
            break;
        };
        if ull < CUTOFF || (ull == CUTOFF && ch <= CUTLIM) {
            ull = ull * 10 + ch;
            digits += 1;
            i += 1;
            continue;
        }
        // The next digit would overflow: it is kept for rounding, and the others are only counted.
        if ull == CUTOFF {
            ull = u64::MAX;
            addon = true;
            i += 1;
        } else {
            addon = ch >= 5;
        }
        match dot {
            None => {
                let first = i;
                while digit(i).is_some() {
                    i += 1;
                }
                shift = Some((i - first) as i32);
                if i < s.len() && s[i] == b'.' {
                    i += 1;
                    while digit(i).is_some() {
                        i += 1;
                    }
                }
            }
            Some(dot) => {
                shift = Some(dot as i32 - i as i32);
                while digit(i).is_some() {
                    i += 1;
                }
            }
        }
        break;
    }
    let mut shift = shift.unwrap_or_else(|| {
        addon = false;
        dot.map_or(0, |dot| dot as i32 - i as i32)
    });
    if digits == 0 {
        return edom(beg);
    }

    if i < s.len() && matches!(s[i], b'e' | b'E') {
        i += 1;
        if i < s.len() {
            let negative_exp = s[i] == b'-';
            let signed = negative_exp || s[i] == b'+';
            i += signed as usize;
            if !(signed && i == s.len()) {
                let mut exponent = 0i64;
                while let Some(ch) = digit(i) {
                    if exponent > (i64::MAX - ch as i64) / 10 {
                        return too_big(i);
                    }
                    exponent = exponent * 10 + ch as i64;
                    i += 1;
                }
                shift = shift.wrapping_add(if negative_exp {
                    exponent.wrapping_neg()
                } else {
                    exponent
                } as i32);
            } else if shift < 0 {
                // MySQL goes on behind the case of a negative shift here, where nothing is shifted.
                return with_sign(ull, i);
            } else if shift == 0 {
                addon = false;
            }
        }
    }

    if shift == 0 {
        if addon {
            if ull == u64::MAX {
                return too_big(i);
            }
            ull += 1;
        }
        return with_sign(ull, i);
    }
    if shift < 0 {
        if shift == i32::MIN || -shift >= DIGITS_IN_ULONGLONG {
            return found(0, i, false);
        }
        let d = 10u64.pow(-shift as u32);
        let r = ull % d;
        ull /= d;
        if r >= d / 2 {
            ull += 1;
        }
        return with_sign(ull, i);
    }
    if shift > DIGITS_IN_ULONGLONG {
        return if ull == 0 { with_sign(0, i) } else { too_big(i) };
    }
    for _ in 0..shift {
        if ull > CUTOFF {
            return too_big(i);
        }
        ull *= 10;
    }
    with_sign(ull, i)
}

pub(crate) fn my_scan_8bit(cs: &CharsetInfo, s: &[u8], sq: Sequence) -> usize {
    match sq {
        Sequence::Inttail => {
            if s.first() != Some(&b'.') {
                return 0;
            }
            1 + s[1..].iter().take_while(|&&c| c == b'0').count()
        }
        Sequence::Spaces => s.iter().take_while(|&&c| cs.isspace(c)).count(),
    }
}
