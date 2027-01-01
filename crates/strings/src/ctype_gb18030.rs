// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, strings/ctype-gb18030.cc.

//! `gb18030`: characters of one, two and four bytes, every one of Unicode.
//!
//! The characters of four bytes are numbered from 0x81308130 on (`diff`), and where no table is needed this number and that in
//! Unicode are a constant apart. The Chinese characters are sorted by their pronunciation.

use crate::charset_info::*;
use crate::charset_list::CharsetHandler;
use crate::ctype::{my_strxfrm_pad, stack_overrun};
use crate::ctype_cjk::MbTables;
use crate::ctype_simple::{compare_with_spaces, hash_add, skip_trailing_space};

/// What the table to GB18030 has less for the characters from U+E000 on.
const UNI2_TO_GB4_DIFF: u32 = 7456;
// The tables of letters have the characters of two bytes by their code, and around it those of four by their number.
const UNICASE_4_BYTE_OFFSET: u32 = 0x80;
const MIN_2_BYTE_UNICASE: u32 = 0xA000;
const MAX_2_BYTE_UNICASE: u32 = 0xDFFF;
const MIN_3_BYTE_FROM_UNI: u32 = 0x2E600;
const MAX_3_BYTE_FROM_UNI: u32 = 0x2E6FF;
// Where the Chinese characters of four bytes are.
const PINYIN_4_1: std::ops::RangeInclusive<u32> = 11328..=19072;
const PINYIN_4_2: std::ops::RangeInclusive<u32> = 254536..=301376;
const PINYIN_WEIGHT_BASE: u32 = 0xFFA0_0000;
const COMMON_WEIGHT_BASE: u32 = 0xFF00_0000;

/// Linear parts: numbers of characters of four bytes, and what to add for Unicode. Between them is the table.
const LINEAR: [(u32, u32, u32); 6] = [
    (0x334, 0x1D20, 0x11E),
    (0x2403, 0x2C40, 0x240),
    (0x4A63, 0x82BC, 0x5543),
    (0x830E, 0x93D4, 0x6557),
    (0x94BE, 0x98C3, 0x656C),
    (0x2E248, 0x12E247, 0u32.wrapping_sub(0x1E248)),
];

fn is_odd(c: u8) -> bool {
    (0x81..=0xFE).contains(&c)
}

fn is_even_2(c: u8) -> bool {
    matches!(c, 0x40..=0x7E | 0x80..=0xFE)
}

fn is_even_4(c: u8) -> bool {
    c.is_ascii_digit()
}

fn gb18030_4_chs_to_diff(s: &[u8]) -> u32 {
    let [a, b, c, d] = [s[0], s[1], s[2], s[3]].map(u32::from);
    (a - 0x81) * 12600 + (b - 0x30) * 1260 + (c - 0x81) * 10 + d - 0x30
}

fn diff_to_gb18030_4(diff: u32) -> [u8; 4] {
    let digit = |n: u32, odd: bool| n as u8 + if odd { 0x81 } else { 0x30 };
    [
        digit(diff / 12600, true),
        digit(diff / 1260 % 10, false),
        digit(diff / 10 % 126, true),
        digit(diff % 10, false),
    ]
}

pub(crate) fn my_ismbchar_gb18030(s: &[u8]) -> usize {
    match *s {
        [a, b, ..] if is_odd(a) && is_even_2(b) => 2,
        [a, b, c, d, ..] if is_odd(a) && is_even_4(b) && is_odd(c) && is_even_4(d) => 4,
        _ => 0,
    }
}

/// `c` is one byte, or the first two of a character.
pub(crate) fn my_mbcharlen_gb18030(c: u32) -> u32 {
    match c {
        ..=0xFF => u32::from(!is_odd(c as u8)),
        ..=0xFFFF if is_odd((c >> 8) as u8) && is_even_2(c as u8) => 2,
        ..=0xFFFF if is_odd((c >> 8) as u8) && is_even_4(c as u8) => 4,
        _ => 0,
    }
}

/// Writes a whole character or nothing.
fn put(s: &mut [u8], bytes: &[u8], too_small: i32) -> i32 {
    match s.get_mut(..bytes.len()) {
        None => too_small,
        Some(to) => {
            to.copy_from_slice(bytes);
            bytes.len() as i32
        }
    }
}

pub(crate) fn my_wc_mb_gb18030(tables: &MbTables, wc: u32, s: &mut [u8]) -> i32 {
    if s.is_empty() {
        return MY_CS_TOOSMALL;
    }
    let diff = match wc {
        ..0x80 => return put(s, &[wc as u8], MY_CS_TOOSMALL),
        0xD800..=0xDFFF | 0x11_0000.. => return MY_CS_ILUNI,
        0x9FA6..=0xD7FF => wc - 0x5543,
        0xE865..=0xF92B => wc - 0x6557,
        0x1_0000.. => wc + 0x1E248,
        // A code of two bytes, or the number of a character of four.
        _ => match tables.from_uni.get(wc) {
            code @ 0x8100.. => return put(s, &code.to_be_bytes(), MY_CS_TOOSMALL2),
            diff if wc < 0x9FA6 => diff.into(),
            diff => u32::from(diff) + UNI2_TO_GB4_DIFF,
        },
    };
    put(s, &diff_to_gb18030_4(diff), MY_CS_TOOSMALL4)
}

pub(crate) fn my_mb_wc_gb18030(tables: &MbTables, s: &[u8]) -> (i32, u32) {
    let Some(&head) = s.first() else {
        return (MY_CS_TOOSMALL, 0);
    };
    if head < 0x80 {
        return (1, head.into());
    }
    if !is_odd(head) {
        return (MY_CS_ILSEQ, 0);
    }
    let Some(&second) = s.get(1) else {
        return (MY_CS_TOOSMALL2, 0);
    };
    if is_even_2(second) {
        return match tables.to_uni.get(u32::from(head) << 8 | u32::from(second)) {
            0 => (MY_CS_ILSEQ, 0),
            wc => (2, wc.into()),
        };
    }
    if !is_even_4(second) {
        return (MY_CS_ILSEQ, 0);
    }
    if s.len() < 4 {
        return (MY_CS_TOOSMALL4, 0);
    }
    if my_ismbchar_gb18030(s) == 0 {
        return (MY_CS_ILSEQ, 0);
    }
    (4, unicode_of(tables, gb18030_4_chs_to_diff(s)))
}

fn unicode_of(tables: &MbTables, diff: u32) -> u32 {
    let mut before = 0;
    for (first, last, distance) in LINEAR {
        if diff < first {
            break;
        }
        if diff <= last {
            return diff.wrapping_add(distance);
        }
        before += last - first + 1;
    }
    if diff > 0x99FB {
        return b'?'.into();
    }
    tables.to_uni.get(0x1_0000 + diff - before).into()
}

/// A character of a string: its code, its bytes as one number
fn gb18030_chs_to_code(s: &[u8]) -> u32 {
    s.iter().fold(0, |code, &c| code << 8 | u32::from(c))
}

/// The code of the letter in the other case, or 0 if the character is in no table of letters.
fn get_casefolded_code(cs: &CharsetInfo, s: &[u8], is_upper: bool) -> u32 {
    let own = match s.len() {
        2 => Some(gb18030_chs_to_code(s)).filter(|code| (MIN_2_BYTE_UNICASE..=MAX_2_BYTE_UNICASE).contains(code)),
        _ => match gb18030_4_chs_to_diff(s) {
            diff @ ..0x9F80 => Some(diff + UNICASE_4_BYTE_OFFSET),
            diff @ MIN_3_BYTE_FROM_UNI..=MAX_3_BYTE_FROM_UNI => Some(diff & 0xFFFF),
            _ => None,
        },
    };
    let Some((own, page)) = own.and_then(|own| Some((own, cs.caseinfo?.page(own >> 8)?))) else {
        return 0;
    };
    let code = if is_upper { page.toupper(own) } else { page.tolower(own) };
    let diff = match code {
        ..UNICASE_4_BYTE_OFFSET | MIN_2_BYTE_UNICASE..=MAX_2_BYTE_UNICASE => return code,
        ..MIN_2_BYTE_UNICASE => code - UNICASE_4_BYTE_OFFSET,
        _ => code + (MIN_3_BYTE_FROM_UNI & 0xFF_0000),
    };
    u32::from_be_bytes(diff_to_gb18030_4(diff))
}

/// `code_to_gb18030_chs`: appends the bytes of a code from the first that is not 0.
fn push_code(out: &mut Vec<u8>, code: u32) {
    let bytes = code.to_be_bytes();
    out.extend(bytes.iter().skip_while(|&&b| b == 0));
}

/// `my_casefold_gb18030`; for names only single bytes change, and the string ends before a zero.
pub(crate) fn casefold_gb18030(cs: &CharsetInfo, s: &mut Vec<u8>, map: &[u8; 256], is_upper: bool, is_name: bool) {
    let mut out = Vec::with_capacity(s.len());
    let mut rest = &s[..];
    while let Some(&c) = rest.first() {
        if is_name && c == 0 {
            break;
        }
        let len = my_ismbchar_gb18030(rest);
        let (head, tail) = rest.split_at(len.max(1));
        rest = tail;
        match len {
            0 => out.push(map[c as usize]),
            _ => match if is_name {
                0
            } else {
                get_casefolded_code(cs, head, is_upper)
            } {
                0 => out.extend(head),
                code => push_code(&mut out, code),
            },
        }
    }
    *s = out;
}

/// `my_casedn_gb18030_uca`, `my_caseup_gb18030_uca`: the letters are those of Unicode, and a wrong byte ends the string.
pub(crate) fn casefold_gb18030_uca(cs: &CharsetInfo, s: &mut Vec<u8>, is_upper: bool) {
    let mut out = Vec::with_capacity(s.len());
    let mut rest = &s[..];
    loop {
        let (len, wc) = cs.mb_wc(rest);
        let mut one = [0; 4];
        if len <= 0 {
            break;
        }
        // MySQL looks at the lowest 16 bits only: a character beyond U+FFFF may become a letter of the first pages.
        let info = cs.caseinfo();
        let folded = match info.page((wc >> 8) & 0xFF).filter(|_| wc <= info.maxchar) {
            None => wc,
            Some(page) if is_upper => page.toupper(wc & 0xFFFF),
            Some(page) => page.tolower(wc & 0xFFFF),
        };
        let written = cs.wc_mb(folded, &mut one);
        if written <= 0 {
            break;
        }
        out.extend(&one[..written as usize]);
        rest = &rest[len as usize..];
    }
    *s = out;
}

/// `get_weight_for_mbchar`, for a character of two or four bytes
fn get_weight_for_mbchar(cs: &CharsetInfo, s: &[u8]) -> u32 {
    let code = gb18030_chs_to_code(s);
    if code == 0xFE39_FE39 {
        return u32::MAX;
    }
    let diff_of = |code: u32| gb18030_4_chs_to_diff(&code.to_be_bytes());
    let place = match s.len() {
        2 => Some(code),
        _ => match diff_of(code) {
            diff if PINYIN_4_1.contains(&diff) => Some(0x1_0000 + diff - PINYIN_4_1.start()),
            diff if PINYIN_4_2.contains(&diff) => Some(0x2_0000 + diff - PINYIN_4_2.start()),
            _ => None,
        },
    };
    match place.map_or(0, |place| cs.mb().weights.get(place)) {
        0 => {}
        weight => return PINYIN_WEIGHT_BASE + u32::from(weight),
    }
    match get_casefolded_code(cs, s, true) {
        0 if code <= 0xFFFF => code,
        0 => COMMON_WEIGHT_BASE + diff_of(code),
        upper @ ..=0xFFFF => upper,
        upper => COMMON_WEIGHT_BASE + diff_of(upper),
    }
}

/// How much the first characters of two strings differ, if they do, otherwise what follows them in both.
fn compare_start<'a>(cs: &CharsetInfo, mut s: &'a [u8], mut t: &'a [u8]) -> Result<(&'a [u8], &'a [u8]), i32> {
    let map = cs.sort_order();
    while let (Some(&a), Some(&b)) = (s.first(), t.first()) {
        let (s_len, t_len) = (my_ismbchar_gb18030(s), my_ismbchar_gb18030(t));
        if (s_len == 0) != (t_len == 0) {
            return Err(if s_len == 0 { -1 } else { 1 });
        }
        let (x, y) = match s_len {
            0 => (map[a as usize].into(), map[b as usize].into()),
            _ => (
                get_weight_for_mbchar(cs, &s[..s_len]),
                get_weight_for_mbchar(cs, &t[..t_len]),
            ),
        };
        if x != y {
            return Err(x.cmp(&y) as i32);
        }
        (s, t) = (&s[s_len.max(1)..], &t[t_len.max(1)..]);
    }
    Ok((s, t))
}

pub(crate) fn my_strnncoll_gb18030(cs: &CharsetInfo, s: &[u8], t: &[u8], t_is_prefix: bool) -> i32 {
    match compare_start(cs, s, t) {
        Err(difference) => difference,
        Ok(_) if t_is_prefix && s.len() > t.len() => 0,
        Ok(_) => s.len().cmp(&t.len()) as i32,
    }
}

pub(crate) fn my_strnncollsp_gb18030(cs: &CharsetInfo, s: &[u8], t: &[u8]) -> i32 {
    match compare_start(cs, s, t) {
        Err(difference) => difference,
        Ok((_, t_rest)) if s.len() < t.len() => compare_with_spaces(t_rest, -1),
        Ok((s_rest, _)) => compare_with_spaces(s_rest, 1),
    }
}

pub(crate) fn my_strnxfrm_gb18030(
    cs: &CharsetInfo,
    dst: &mut [u8],
    mut nweights: u32,
    src: &[u8],
    flags: u32,
) -> usize {
    let map = cs.sort_order();
    let (mut s, mut d) = (src, 0);
    while !s.is_empty() && nweights != 0 && d < dst.len() {
        nweights -= 1;
        let len = my_ismbchar_gb18030(s);
        if len == 0 {
            dst[d] = map[s[0] as usize];
            (s, d) = (&s[1..], d + 1);
            continue;
        }
        let bytes = get_weight_for_mbchar(cs, &s[..len]).to_be_bytes();
        let zeros = bytes.iter().take_while(|&&b| b == 0).count();
        let written = (4 - zeros).min(dst.len() - d);
        dst[d..d + written].copy_from_slice(&bytes[zeros..zeros + written]);
        (s, d) = (&s[len..], d + written);
    }
    my_strxfrm_pad(cs, dst, d, nweights, flags)
}

/// `my_strcasecmp_gb18030`
pub(crate) fn my_strcasecmp_gb18030(cs: &CharsetInfo, s: &[u8], t: &[u8]) -> i32 {
    let until_zero = |s: &[u8]| s.iter().position(|&c| c == 0).unwrap_or(s.len());
    my_strnncoll_gb18030(cs, &s[..until_zero(s)], &t[..until_zero(t)], false)
}

/// A character of a pattern or string for LIKE: its code, its weight and its length. `None` where there is none.
fn character(cs: &CharsetInfo, s: &[u8]) -> Option<(u32, u32, usize)> {
    match *s.first()? {
        c @ ..0x80 => Some((c.into(), cs.sort_order()[c as usize].into(), 1)),
        _ => match my_ismbchar_gb18030(s) {
            0 => None,
            len => Some((
                gb18030_chs_to_code(&s[..len]),
                get_weight_for_mbchar(cs, &s[..len]),
                len,
            )),
        },
    }
}

pub(crate) fn my_wildcmp_gb18030(
    cs: &CharsetInfo,
    mut str: &[u8],
    mut wild: &[u8],
    (escape, w_one, w_many): (i32, i32, i32),
    recurse_level: i32,
) -> i32 {
    let (w_one, w_many) = (w_one as u32, w_many as u32);
    let mut escape_bytes = [0; 4];
    let escape_gb = match cs.wc_mb(escape as u32, &mut escape_bytes) {
        len @ 1.. => gb18030_chs_to_code(&escape_bytes[..len as usize]),
        _ => u32::MAX,
    };
    if stack_overrun(recurse_level) {
        return -1;
    }
    if !wild.is_empty() {
        loop {
            let Some((mut w_gb, mut w_weight, len)) = character(cs, wild) else {
                return 1;
            };
            if w_gb == w_many {
                break;
            }
            wild = &wild[len..];
            let mut is_escaped = false;
            if w_gb == escape_gb && !wild.is_empty() {
                let Some((code, weight, len)) = character(cs, wild) else {
                    return 1;
                };
                (w_gb, w_weight, is_escaped) = (code, weight, true);
                wild = &wild[len..];
            }
            let Some((_, s_weight, len)) = character(cs, str) else {
                return 1;
            };
            str = &str[len..];
            if (is_escaped || w_gb != w_one) && s_weight != w_weight {
                return 1;
            }
            if wild.is_empty() {
                return i32::from(!str.is_empty());
            }
        }
        // The pattern goes on with '%'.
        while !wild.is_empty() {
            let Some((w_gb, _, len)) = character(cs, wild) else {
                return 1;
            };
            if w_gb == w_one {
                let Some((_, _, len)) = character(cs, str) else {
                    return 1;
                };
                str = &str[len..];
            } else if w_gb != w_many {
                break;
            }
            wild = &wild[len..];
        }
        if wild.is_empty() {
            return 0;
        }
        if str.is_empty() {
            return -1;
        }
        let Some((w_gb, mut w_weight, len)) = character(cs, wild) else {
            return 1;
        };
        wild = &wild[len..];
        if w_gb == escape_gb && !wild.is_empty() {
            let Some((_, weight, len)) = character(cs, wild) else {
                return 1;
            };
            w_weight = weight;
            wild = &wild[len..];
        }
        loop {
            loop {
                if str.is_empty() {
                    return -1;
                }
                let Some((_, s_weight, len)) = character(cs, str) else {
                    return 1;
                };
                str = &str[len..];
                if s_weight == w_weight {
                    break;
                }
            }
            let wildcards = (escape, w_one as i32, w_many as i32);
            let result = my_wildcmp_gb18030(cs, str, wild, wildcards, recurse_level + 1);
            if result <= 0 {
                return result;
            }
        }
    }
    i32::from(!str.is_empty())
}

pub(crate) fn my_hash_sort_gb18030(cs: &CharsetInfo, key: &[u8], nr1: &mut u64, nr2: &mut u64) {
    let mut rest = skip_trailing_space(key);
    while let Some((_, weight, len)) = character(cs, rest) {
        for byte in weight.to_le_bytes() {
            hash_add(nr1, nr2, byte.into());
        }
        rest = &rest[len..];
    }
}

pub(crate) fn is_gb18030(cset: CharsetHandler) -> bool {
    matches!(cset, CharsetHandler::Gb18030 | CharsetHandler::Gb18030Uca)
}

/// `my_well_formed_len_gb18030`, one character
pub(crate) fn well_formed_gb18030(s: &[u8]) -> Result<usize, bool> {
    match my_ismbchar_gb18030(s) {
        0 if s[0] < 0x80 => Ok(1),
        0 => Err(true),
        len => Ok(len),
    }
}
