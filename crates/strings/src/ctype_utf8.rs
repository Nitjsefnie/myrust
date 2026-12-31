// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, strings/ctype-utf8.cc and strings/mb_wc.h.

//! utf8mb3 and utf8mb4, and the collations that weigh each character by a table of letters.

use crate::charset_info::*;
use crate::ctype::stack_overrun;
use crate::ctype_mb::MbWc;
use crate::ctype_simple::{compare_with_spaces, hash_add, skip_trailing_space};
use crate::tables::UnicaseInfo;

const MY_CS_REPLACEMENT_CHARACTER: u32 = 0xFFFD;

/// `Mb_wc_utf8mb3`
#[derive(Clone, Copy)]
pub(crate) struct Utf8mb3;

/// `Mb_wc_utf8mb4`
#[derive(Clone, Copy)]
pub(crate) struct Utf8mb4;

/// `my_mb_wc_utf8_prototype`
#[inline(always)]
fn my_mb_wc_utf8<const SUPPORT_MB4: bool>(s: &[u8]) -> (i32, u32) {
    const ILSEQ: (i32, u32) = (MY_CS_ILSEQ, 0);
    let Some(&c) = s.first() else {
        return (MY_CS_TOOSMALL, 0);
    };
    if c < 0x80 {
        return (1, c as u32);
    }
    let tail = |c: u8| c & 0xC0 == 0x80;
    let bits = |c: u8| c as u32 & 0x3F;
    if c < 0xE0 {
        if c < 0xC2 {
            return ILSEQ;
        }
        return match s {
            [_, c1, ..] if tail(*c1) => (2, (c as u32 & 0x1F) << 6 | bits(*c1)),
            [_, _, ..] => ILSEQ,
            _ => (MY_CS_TOOSMALL2, 0),
        };
    }
    if c < 0xF0 {
        let [_, c1, c2, ..] = s else {
            return (MY_CS_TOOSMALL3, 0);
        };
        let wc = (c as u32 & 0x0F) << 12 | bits(*c1) << 6 | bits(*c2);
        if !tail(*c1) || !tail(*c2) || wc < 0x800 || (0xD800..=0xDFFF).contains(&wc) {
            return ILSEQ;
        }
        return (3, wc);
    }
    if !SUPPORT_MB4 {
        return ILSEQ;
    }
    let [_, c1, c2, c3, ..] = s else {
        return (MY_CS_TOOSMALL4, 0);
    };
    let wc = (c as u32 & 0x07) << 18 | bits(*c1) << 12 | bits(*c2) << 6 | bits(*c3);
    if c >= 0xF8 || !tail(*c1) || !tail(*c2) || !tail(*c3) || !(0x10000..=0x10FFFF).contains(&wc) {
        return ILSEQ;
    }
    (4, wc)
}

impl MbWc for Utf8mb3 {
    #[inline(always)]
    fn mb_wc(self, s: &[u8]) -> (i32, u32) {
        my_mb_wc_utf8::<false>(s)
    }
}

impl MbWc for Utf8mb4 {
    #[inline(always)]
    fn mb_wc(self, s: &[u8]) -> (i32, u32) {
        my_mb_wc_utf8::<true>(s)
    }
}

/// What differs between the two but the reading of a character.
pub(crate) trait Utf8: MbWc {
    const SUPPORT_MB4: bool;
}

impl Utf8 for Utf8mb3 {
    const SUPPORT_MB4: bool = false;
}

impl Utf8 for Utf8mb4 {
    const SUPPORT_MB4: bool = true;
}

/// `my_uni_utf8mb3`, `my_wc_mb_utf8mb4`. The latter writes numbers up to 0x1FFFFF.
#[inline(always)]
pub(crate) fn my_wc_mb_utf8<U: Utf8>(_: U, wc: u32, r: &mut [u8]) -> i32 {
    let tail = |shift: u32| 0x80 | (wc >> shift) as u8 & 0x3F;
    let count = match wc {
        0..0x80 => 1,
        0x80..0x800 => 2,
        0x800..0x10000 => 3,
        0x10000..0x200000 if U::SUPPORT_MB4 => 4,
        _ => return if r.is_empty() { MY_CS_TOOSMALL } else { MY_CS_ILUNI },
    };
    match (count, r) {
        (1, [r, ..]) => *r = wc as u8,
        (2, [r0, r1, ..]) => (*r0, *r1) = (0xC0 | (wc >> 6) as u8, tail(0)),
        (3, [r0, r1, r2, ..]) => (*r0, *r1, *r2) = (0xE0 | (wc >> 12) as u8, tail(6), tail(0)),
        (4, [r0, r1, r2, r3, ..]) => {
            (*r0, *r1, *r2, *r3) = (0xF0 | (wc >> 18) as u8, tail(12), tail(6), tail(0));
        }
        (_, []) => return MY_CS_TOOSMALL,
        _ => return -100 - count,
    }
    count
}

/// `my_mbcharlen_utf8mb3`, `my_mbcharlen_utf8mb4`
pub(crate) fn my_mbcharlen_utf8<U: Utf8>(_: U, c: u32) -> u32 {
    match c {
        0..0x80 => 1,
        0xC2..0xE0 => 2,
        0xE0..0xF0 => 3,
        0xF0..0xF8 if U::SUPPORT_MB4 => 4,
        _ => 0,
    }
}

/// `my_charpos_mb4`: quick over ASCII.
pub(crate) fn my_charpos_mb4(s: &[u8], mut length: usize) -> usize {
    let mut pos = 0;
    while length >= 8
        && let Some(chunk) = s[pos..].first_chunk::<8>()
        && u64::from_le_bytes(*chunk) & 0x8080_8080_8080_8080 == 0
    {
        pos += 8;
        length -= 8;
    }
    while length != 0 && pos < s.len() {
        pos += Utf8mb4.mb_wc(&s[pos..]).0.max(1) as usize;
        length -= 1;
    }
    if length != 0 { s.len() + 2 } else { pos }
}

/// `my_tosort_unicode`
#[inline(always)]
pub(crate) fn my_tosort_unicode(uni_plane: &UnicaseInfo, wc: u32, flags: u32) -> u32 {
    if wc > uni_plane.maxchar {
        return MY_CS_REPLACEMENT_CHARACTER;
    }
    match uni_plane.page(wc >> 8) {
        Some(page) if flags & MY_CS_LOWER_SORT != 0 => page.tolower(wc),
        Some(page) => page.sort(wc),
        None => wc,
    }
}

/// `my_tolower_utf8mb4`
#[inline(always)]
pub(crate) fn my_tolower_unicode(uni_plane: &UnicaseInfo, wc: u32) -> u32 {
    if wc > uni_plane.maxchar {
        return wc;
    }
    uni_plane.page(wc >> 8).map_or(wc, |page| page.tolower(wc))
}

/// `my_toupper_utf8mb4`
#[inline(always)]
pub(crate) fn my_toupper_unicode(uni_plane: &UnicaseInfo, wc: u32) -> u32 {
    if wc > uni_plane.maxchar {
        return wc;
    }
    uni_plane.page(wc >> 8).map_or(wc, |page| page.toupper(wc))
}

/// `my_caseup_utf8mb4` and its siblings, which work in place unless a letter may become longer: then `s` is replaced. Both stop
/// at the first byte that is no character, and at one for which there is no room. In place, a letter that becomes longer
/// runs over the next bytes before they are read.
pub(crate) fn casefold_utf8<U: Utf8>(u: U, s: &mut Vec<u8>, multiply: u8, fold: impl Fn(u32) -> u32) {
    if multiply == 1 {
        let (mut src, mut dst) = (0, 0);
        while src < s.len() {
            let (srcres, wc) = u.mb_wc(&s[src..]);
            if srcres <= 0 {
                break;
            }
            let dstres = my_wc_mb_utf8(u, fold(wc), &mut s[dst..]);
            if dstres <= 0 {
                break;
            }
            src += srcres as usize;
            dst += dstres as usize;
        }
        s.truncate(dst);
        return;
    }
    let mut to = Vec::with_capacity(s.len() * multiply as usize);
    let mut src = 0;
    while src < s.len() {
        let (srcres, wc) = u.mb_wc(&s[src..]);
        let mut letter = [0; 4];
        let dstres = my_wc_mb_utf8(u, fold(wc), &mut letter);
        if srcres <= 0 || dstres <= 0 {
            break;
        }
        src += srcres as usize;
        to.extend_from_slice(&letter[..dstres as usize]);
    }
    *s = to;
}

/// `my_caseup_str_utf8mb4` and its siblings: up to the first zero, or the end, without a limit for the result.
pub(crate) fn casefold_str_utf8<U: Utf8>(u: U, s: &mut Vec<u8>, fold: impl Fn(u32) -> u32) {
    let len = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    s.truncate(len);
    s.extend([0; 8]);
    casefold_utf8(u, s, 1, fold);
    // The zeros behind the text were letters too.
    s.truncate(s.iter().position(|&c| c == 0).unwrap_or(s.len()));
}

/// `my_hash_sort_utf8mb3`, `my_hash_sort_utf8mb4`
pub(crate) fn my_hash_sort_utf8<U: Utf8>(u: U, cs: &CharsetInfo, s: &[u8], nr1: &mut u64, nr2: &mut u64) {
    let uni_plane = cs.caseinfo();
    let mut s = skip_trailing_space(s);
    loop {
        let (res, wc) = u.mb_wc(s);
        if res <= 0 {
            return;
        }
        let wc = my_tosort_unicode(uni_plane, wc, cs.state) as u64;
        hash_add(nr1, nr2, wc & 0xFF);
        hash_add(nr1, nr2, (wc >> 8) & 0xFF);
        if wc > 0xFFFF {
            hash_add(nr1, nr2, (wc >> 16) & 0xFF);
        }
        s = &s[res as usize..];
    }
}

/// Goes over both strings while they are equal. What is left of them, or the result.
#[inline(always)]
fn compare_utf8<'a, U: Utf8>(u: U, cs: &CharsetInfo, s: &'a [u8], t: &'a [u8]) -> Result<(&'a [u8], &'a [u8]), i32> {
    let uni_plane = cs.caseinfo();
    let (mut i, mut j) = (0, 0);
    while i < s.len() && j < t.len() {
        let (s_res, s_wc) = u.mb_wc(&s[i..]);
        let (t_res, t_wc) = u.mb_wc(&t[j..]);
        if s_res <= 0 || t_res <= 0 {
            // Bytes that are no character are compared as such, with all behind them.
            return Err(s[i..].cmp(&t[j..]) as i32);
        }
        let s_wc = my_tosort_unicode(uni_plane, s_wc, cs.state);
        let t_wc = my_tosort_unicode(uni_plane, t_wc, cs.state);
        if s_wc != t_wc {
            return Err(if s_wc > t_wc { 1 } else { -1 });
        }
        i += s_res as usize;
        j += t_res as usize;
    }
    Ok((&s[i..], &t[j..]))
}

/// `my_strnncoll_utf8mb3`, `my_strnncoll_utf8mb4`
pub(crate) fn my_strnncoll_utf8<U: Utf8>(u: U, cs: &CharsetInfo, s: &[u8], t: &[u8], t_is_prefix: bool) -> i32 {
    match compare_utf8(u, cs, s, t) {
        Err(result) => result,
        Ok((_, t)) if t_is_prefix => -(!t.is_empty() as i32),
        Ok((s, t)) => s.len().cmp(&t.len()) as i32,
    }
}

/// `my_strnncollsp_utf8mb3`, `my_strnncollsp_utf8mb4`
pub(crate) fn my_strnncollsp_utf8<U: Utf8>(u: U, cs: &CharsetInfo, s: &[u8], t: &[u8]) -> i32 {
    match compare_utf8(u, cs, s, t) {
        Err(result) => result,
        // All bytes of longer characters are greater than a space.
        Ok((s, t)) if s.len() < t.len() => compare_with_spaces(t, -1),
        Ok((s, _)) => compare_with_spaces(s, 1),
    }
}

/// `my_strcasecmp_utf8mb3`, `my_strcasecmp_utf8mb4`; `my_strcasecmp_uca` differs from them only in letters of ASCII, which all
/// tables but the Turkish ones have alike.
pub(crate) fn my_strcasecmp_unicode<M: MbWc>(
    m: M,
    ascii: &UnicaseInfo,
    uni_plane: &UnicaseInfo,
    s: &[u8],
    t: &[u8],
) -> i32 {
    let upto_zero = |s: &[u8]| s.iter().position(|&c| c == 0).unwrap_or(s.len());
    let (s, t) = (&s[..upto_zero(s)], &t[..upto_zero(t)]);
    let (mut i, mut j) = (0, 0);
    let next = |text: &[u8], i: &mut usize| {
        let table = if text[*i] < 128 { ascii } else { uni_plane };
        let (res, wc) = m.mb_wc(&text[*i..]);
        if res <= 0 {
            return None;
        }
        *i += res as usize;
        Some(my_tolower_unicode(table, wc))
    };
    while i < s.len() && j < t.len() {
        let Some(s_wc) = next(s, &mut i) else {
            return s[i..].cmp(&t[j..]) as i32;
        };
        let Some(t_wc) = next(t, &mut j) else {
            return s[i..].cmp(&t[j..]) as i32;
        };
        if s_wc != t_wc {
            return s_wc as i32 - t_wc as i32;
        }
    }
    s.get(i).copied().unwrap_or(0) as i32 - t.get(j).copied().unwrap_or(0) as i32
}

/// Compares with a pattern of `LIKE` character by character. `equal` says whether two of them match.
pub(crate) fn my_wildcmp_unicode<M: MbWc, F: Fn(u32, u32) -> bool + Copy>(
    m: M,
    equal: F,
    str: &[u8],
    wild: &[u8],
    (escape, w_one, w_many): (u32, u32, u32),
    recurse_level: i32,
) -> i32 {
    if stack_overrun(recurse_level) {
        return -1;
    }
    let (mut s, mut w) = (0, 0);
    // The character at `i`, which goes behind it; no character ends the comparison.
    let next = |text: &[u8], i: &mut usize| {
        let (len, wc) = m.mb_wc(&text[*i..]);
        *i += len.max(0) as usize;
        (len > 0).then_some(wc)
    };
    if w == wild.len() {
        return (s != str.len()) as i32;
    }
    let mut w_wc;
    loop {
        match next(wild, &mut w) {
            None => return 1,
            Some(wc) => w_wc = wc,
        }
        if w_wc == w_many {
            break;
        }
        let mut escaped = false;
        if w_wc == escape && w < wild.len() {
            match next(wild, &mut w) {
                None => return 1,
                Some(wc) => w_wc = wc,
            }
            escaped = true;
        }
        let Some(s_wc) = next(str, &mut s) else {
            return 1;
        };
        if (escaped || w_wc != w_one) && !equal(s_wc, w_wc) {
            return 1;
        }
        if w == wild.len() {
            return (s != str.len()) as i32;
        }
    }
    // Behind '%': more of them mean nothing, and each '_' is one more character.
    loop {
        if w == wild.len() {
            return 0;
        }
        match next(wild, &mut w) {
            None => return 1,
            Some(wc) => w_wc = wc,
        }
        if w_wc == w_one {
            if next(str, &mut s).is_none() {
                return 1;
            }
        } else if w_wc != w_many {
            break;
        }
    }
    if s == str.len() {
        return -1;
    }
    if w_wc == escape && w < wild.len() {
        match next(wild, &mut w) {
            None => return 1,
            Some(wc) => w_wc = wc,
        }
    }
    loop {
        loop {
            if s == str.len() {
                return -1;
            }
            match next(str, &mut s) {
                None => return 1,
                Some(s_wc) if equal(s_wc, w_wc) => break,
                Some(_) => {}
            }
        }
        let rest = (&str[s..], &wild[w..]);
        let result = my_wildcmp_unicode(m, equal, rest.0, rest.1, (escape, w_one, w_many), recurse_level + 1);
        if result <= 0 {
            return result;
        }
    }
}

/// Writes weights of 16 bits; half of the last one where the room ends. Returns the new place.
#[inline(always)]
pub(crate) fn put_weight(dst: &mut [u8], d: usize, weight: u16) -> usize {
    match &mut dst[d..] {
        [high, low, ..] => {
            [*high, *low] = weight.to_be_bytes();
            d + 2
        }
        [high] => {
            *high = (weight >> 8) as u8;
            d + 1
        }
        [] => d,
    }
}

/// Two bytes for each character: the general_ci collations, and the `_bin` ones without supplementary characters.
pub(crate) fn my_strnxfrm_unicode<M: MbWc>(
    m: M,
    cs: &CharsetInfo,
    dst: &mut [u8],
    mut nweights: u32,
    mut src: &[u8],
    flags: u32,
) -> usize {
    let uni_plane = (!cs.is_binsort()).then(|| cs.caseinfo());
    let mut d = 0;
    while d < dst.len() && nweights != 0 {
        let (res, mut wc) = m.mb_wc(src);
        if res <= 0 {
            break;
        }
        src = &src[res as usize..];
        if let Some(uni_plane) = uni_plane {
            wc = my_tosort_unicode(uni_plane, wc, cs.state);
        }
        d = put_weight(dst, d, wc as u16);
        nweights -= 1;
    }
    while d < dst.len() && (nweights != 0 || flags & MY_STRXFRM_PAD_TO_MAXLEN != 0) {
        d = put_weight(dst, d, 0x20);
        nweights = nweights.saturating_sub(1);
    }
    d
}

/// Three bytes for each character: utf8mb4_bin, utf16_bin, utf32_bin.
pub(crate) fn my_strnxfrm_unicode_full_bin<M: MbWc>(
    m: M,
    dst: &mut [u8],
    mut nweights: u32,
    mut src: &[u8],
    flags: u32,
) -> usize {
    let (mut d, mut room) = (0, !dst.is_empty());
    let mut put = |d: &mut usize, wc: u32| {
        let len = 3.min(dst.len() - *d);
        dst[*d..*d + len].copy_from_slice(&wc.to_be_bytes()[1..1 + len]);
        *d += len;
        *d < dst.len()
    };
    while room && nweights != 0 {
        let (res, wc) = m.mb_wc(src);
        if res <= 0 {
            break;
        }
        src = &src[res as usize..];
        room = put(&mut d, wc);
        nweights -= 1;
    }
    while room && (nweights != 0 || flags & MY_STRXFRM_PAD_TO_MAXLEN != 0) {
        room = put(&mut d, 0x20);
        nweights = nweights.saturating_sub(1);
    }
    d
}
