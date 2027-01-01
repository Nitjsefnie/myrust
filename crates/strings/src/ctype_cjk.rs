// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, strings/ctype-big5.cc, ctype-cp932.cc, ctype-euc_kr.cc, ctype-eucjpms.cc, ctype-gb2312.cc,
// ctype-gbk.cc, ctype-sjis.cc, ctype-ujis.cc and the functions for letters of strings/ctype-mb.cc.

//! The character sets of East Asia with characters of one or two bytes, three in EUC-JP.
//!
//! The tables are indexed by the code of a character, its bytes as one number. EUC-JP's 0x8F xx yy has the code 0x1xxyy
//! where Unicode is looked up, and xxyy without the highest bit of yy where such a character is the result.

use crate::charset_info::*;
use crate::charset_list::{BIG5_STROKES, CharsetHandler};
use crate::ctype::my_strxfrm_pad;
use crate::ctype_simple::compare_with_spaces;
use crate::tables::words256;

/// Numbers of 16 bits by a larger one: for each 256 the number of a table, whose first one is all 0.
pub(crate) struct Pages(pub(crate) &'static [u16]);

impl Pages {
    #[inline(always)]
    pub(crate) fn get(&self, i: u32) -> u16 {
        match self.0.get((i >> 8) as usize) {
            None => 0,
            Some(&table) => words256(table as usize).get(i as u8),
        }
    }
}

/// The tables of a character set with characters of several bytes, which are known by these bytes as one number; 0 where there is
/// none.
pub(crate) struct MbTables {
    pub(crate) to_uni: Pages,
    pub(crate) from_uni: Pages,
    /// The order of the Chinese characters, where it is not that of the codes.
    pub(crate) weights: Pages,
}

fn is_within(c: u8, ranges: [(u8, u8); 2]) -> bool {
    ranges.iter().any(|&(from, to)| from <= c && c <= to)
}

/// Whether the two bytes are a character: `isbig5code` and its like.
fn is_pair(cset: CharsetHandler, head: u8, tail: u8) -> bool {
    use CharsetHandler as C;
    let (heads, tails) = match cset {
        C::Big5 => ([(0xA1, 0xF9), (1, 0)], [(0x40, 0x7E), (0xA1, 0xFE)]),
        C::Gbk => ([(0x81, 0xFE), (1, 0)], [(0x40, 0x7E), (0x80, 0xFE)]),
        C::Gb2312 => ([(0xA1, 0xF7), (1, 0)], [(0xA1, 0xFE), (1, 0)]),
        C::Euckr => {
            return (0x81..=0xFE).contains(&head) && matches!(tail, 0x41..=0x5A | 0x61..=0x7A | 0x81..=0xFE);
        }
        C::Sjis | C::Cp932 => ([(0x81, 0x9F), (0xE0, 0xFC)], [(0x40, 0x7E), (0x80, 0xFC)]),
        _ if head == 0x8E => return (0xA1..=0xDF).contains(&tail),
        _ => ([(0xA1, 0xFE), (1, 0)], [(0xA1, 0xFE), (1, 0)]),
    };
    is_within(head, heads) && is_within(tail, tails)
}

/// `ismbchar_…`: the number of bytes of the character if it has more than one, otherwise 0.
pub(crate) fn ismbchar_cjk(cset: CharsetHandler, s: &[u8]) -> usize {
    match *s {
        [c, ..] if c < 0x80 => 0,
        [0x8F, b, c, ..] if is_eucjp(cset) => 3 * usize::from(b.min(c) >= 0xA1 && b.max(c) <= 0xFE),
        [b, c, ..] => 2 * usize::from(is_pair(cset, b, c)),
        _ => 0,
    }
}

fn is_eucjp(cset: CharsetHandler) -> bool {
    matches!(cset, CharsetHandler::Ujis | CharsetHandler::Eucjpms)
}

/// A character of one byte beyond ASCII: a half-width katakana
fn is_single(cset: CharsetHandler, c: u8) -> bool {
    c < 0x80 || matches!(cset, CharsetHandler::Sjis | CharsetHandler::Cp932) && (0xA1..=0xDF).contains(&c)
}

pub(crate) fn mbcharlen_cjk(cset: CharsetHandler, c: u8) -> u32 {
    use CharsetHandler as C;
    match cset {
        C::Big5 => 1 + u32::from((0xA1..=0xF9).contains(&c)),
        C::Gbk | C::Euckr => 1 + u32::from((0x81..=0xFE).contains(&c)),
        C::Gb2312 => 1 + u32::from((0xA1..=0xF7).contains(&c)),
        C::Sjis | C::Cp932 => 1 + u32::from(matches!(c, 0x81..=0x9F | 0xE0..=0xFC)),
        _ => match c {
            0x8F => 3,
            0x8E | 0xA1..=0xFE => 2,
            _ => 1,
        },
    }
}

/// `my_mb_wc_…`
pub(crate) fn mb_wc_cjk(cset: CharsetHandler, tables: &MbTables, s: &[u8]) -> (i32, u32) {
    let Some(&head) = s.first() else {
        return (MY_CS_TOOSMALL, 0);
    };
    if head < 0x80 {
        return (1, head.into());
    }
    if is_single(cset, head) {
        return (1, tables.to_uni.get(head.into()).into());
    }
    if is_eucjp(cset) && !matches!(head, 0x8E | 0x8F | 0xA1..=0xFE) {
        return (MY_CS_ILSEQ, 0);
    }
    let Some(&tail) = s.get(1) else {
        return (
            if is_eucjp(cset) && head == 0x8F {
                MY_CS_TOOSMALL3
            } else {
                MY_CS_TOOSMALL2
            },
            0,
        );
    };
    let code = u32::from(head) << 8 | u32::from(tail);
    if is_eucjp(cset) && head == 0x8F {
        let Some(&third) = s.get(2) else {
            return (MY_CS_TOOSMALL3, 0);
        };
        return match tables.to_uni.get(0x1_0000 | u32::from(tail) << 8 | u32::from(third)) {
            0 if ismbchar_cjk(cset, s) == 0 => (MY_CS_ILSEQ, 0),
            0 => (-3, 0),
            wc => (3, wc.into()),
        };
    }
    let has_its_own_check = is_eucjp(cset) || matches!(cset, CharsetHandler::Sjis | CharsetHandler::Cp932);
    match tables.to_uni.get(code) {
        0 if has_its_own_check && !is_pair(cset, head, tail) => (MY_CS_ILSEQ, 0),
        0 => (-2, 0),
        wc => (2, wc.into()),
    }
}

/// `my_wc_mb_…`
pub(crate) fn wc_mb_cjk(cset: CharsetHandler, tables: &MbTables, wc: u32, s: &mut [u8]) -> i32 {
    let code = match wc {
        // The backslash of Shift-JIS is a yen sign: MySQL writes a full-width one.
        0x5C if cset == CharsetHandler::Sjis => 0x815F,
        ..0x80 => wc,
        0x80..0x1_0000 => tables.from_uni.get(wc).into(),
        _ => 0,
    };
    let checks_room_first = !matches!(cset, CharsetHandler::Sjis | CharsetHandler::Cp932) && !is_eucjp(cset);
    if s.is_empty() && checks_room_first {
        return MY_CS_TOOSMALL;
    }
    if code == 0 && wc != 0 {
        return MY_CS_ILUNI;
    }
    let (bytes, len) = bytes_of(cset, code);
    let Some(to) = s.get_mut(..len) else {
        return match len {
            1 => MY_CS_TOOSMALL,
            2 if cset == CharsetHandler::Big5 => MY_CS_TOOSMALL,
            _ => MY_CS_TOOSMALL - len as i32 + 1,
        };
    };
    to.copy_from_slice(&bytes[..len]);
    len as i32
}

/// The bytes of a code that a table has as its result, and their number.
fn bytes_of(cset: CharsetHandler, code: u32) -> ([u8; 3], usize) {
    let (high, low) = ((code >> 8) as u8, code as u8);
    match high {
        0 => ([low, 0, 0], 1),
        _ if is_eucjp(cset) && low < 0x80 => ([0x8F, high, low | 0x80], 3),
        _ => ([high, low, 0], 2),
    }
}

/// `my_well_formed_len_…`, one character: its length, or whether its wrong bytes are an error.
pub(crate) fn well_formed_cjk(cset: CharsetHandler, s: &[u8]) -> Result<usize, bool> {
    match ismbchar_cjk(cset, s) {
        0 if is_single(cset, s[0]) => Ok(1),
        // MySQL lets the byte before the first katakana pass.
        0 if is_eucjp(cset) && s.starts_with(&[0x8E, 0xA0]) => Ok(2),
        0 => Err(cset != CharsetHandler::Eucjpms || s.len() > 1),
        len => Ok(len),
    }
}

/// `my_caseup_mb`, `my_casedn_mb`, `my_caseup_mb_varlen`, `my_casefold_ujis`; for names (`my_caseup_str_mb`) only single bytes change, and
/// the string ends before a zero.
pub(crate) fn casefold_cjk(cs: &CharsetInfo, s: &mut Vec<u8>, map: &[u8; 256], is_upper: bool, is_name: bool) {
    let cset = cs.cset;
    let has_fixed_length = !is_eucjp(cset) && !(cset == CharsetHandler::Euckr && is_upper);
    let mut out = Vec::with_capacity(s.len());
    let mut rest = &s[..];
    while let Some(&c) = rest.first() {
        if is_name && c == 0 {
            break;
        }
        let len = ismbchar_cjk(cset, rest);
        let (head, tail) = rest.split_at(len.max(1));
        rest = tail;
        let page = match len {
            0 => {
                out.push(map[c as usize]);
                continue;
            }
            2 => c.into(),
            _ => 256 + u32::from(head[1]),
        };
        let Some(page) = cs.caseinfo.filter(|_| !is_name).and_then(|info| info.page(page)) else {
            out.extend(head);
            continue;
        };
        let old = u32::from(head[len - 2]) << 8 | u32::from(head[len - 1]);
        let code = if is_upper { page.toupper(old) } else { page.tolower(old) };
        let (bytes, new_len) = match code == old {
            true => {
                out.extend(head);
                continue;
            }
            false if has_fixed_length => ([(code >> 8) as u8, code as u8, 0], 2),
            false => bytes_of(cset, code),
        };
        out.extend(&bytes[..new_len]);
    }
    *s = out;
}

/// `my_strcasecmp_mb`
pub(crate) fn my_strcasecmp_mb(cs: &CharsetInfo, s: &[u8], t: &[u8]) -> i32 {
    let map = cs.to_upper.expect("letters");
    let until_zero = |s: &[u8]| s.iter().position(|&c| c == 0).unwrap_or(s.len());
    let (mut s, mut t) = (&s[..until_zero(s)], &t[..until_zero(t)]);
    while let (Some(&a), Some(&b)) = (s.first(), t.first()) {
        let len = cs.ismbchar(s);
        if len != 0 && !t.starts_with(&s[..len])
            || len == 0 && (cs.mbcharlen(b.into()) != 1 || map[a as usize] != map[b as usize])
        {
            return 1;
        }
        (s, t) = (&s[len.max(1)..], &t[len.max(1)..]);
    }
    i32::from(s.is_empty() != t.is_empty())
}

/// How much the first characters of two strings differ, if they do: `my_strnncoll_gbk_internal`, `…_big5_…`, `…_sjis_…`, `…_cp932_…`. Otherwise
/// what follows them in both.
fn compare_start<'a>(cs: &CharsetInfo, mut s: &'a [u8], mut t: &'a [u8]) -> Result<(&'a [u8], &'a [u8]), i32> {
    let map = cs.sort_order();
    while let (Some(&a), Some(&b)) = (s.first(), t.first()) {
        let is_two = ismbchar_cjk(cs.cset, s) == 2 && ismbchar_cjk(cs.cset, t) == 2;
        let (x, y): (u16, u16) = if is_two {
            let code = |s: &[u8]| u16::from_be_bytes([s[0], s[1]]);
            match cs.cset {
                CharsetHandler::Gbk => (weight(cs, code(s)), weight(cs, code(t))),
                _ => (code(s), code(t)),
            }
        } else {
            (map[a as usize].into(), map[b as usize].into())
        };
        if x != y {
            return Err(i32::from(x) - i32::from(y));
        }
        let len = 1 + usize::from(is_two);
        (s, t) = (&s[len..], &t[len..]);
    }
    Ok((s, t))
}

/// `gbksortorder`, `big5strokexfrm`
fn weight(cs: &CharsetInfo, code: u16) -> u16 {
    if cs.cset == CharsetHandler::Gbk {
        return cs.mb().weights.get(code.into());
    }
    BIG5_STROKES[BIG5_STROKES.partition_point(|&(from, _)| from <= code) - 1].1
}

/// Both strings as far as the comparison goes at first: for GBK and Big5 the length of the shorter one.
fn cut<'a>(cs: &CharsetInfo, s: &'a [u8], t: &'a [u8]) -> (&'a [u8], &'a [u8]) {
    let len = match cs.cset {
        CharsetHandler::Gbk | CharsetHandler::Big5 => s.len().min(t.len()),
        _ => usize::MAX,
    };
    (&s[..len.min(s.len())], &t[..len.min(t.len())])
}

pub(crate) fn my_strnncoll_cjk(cs: &CharsetInfo, s: &[u8], t: &[u8], t_is_prefix: bool) -> i32 {
    let (a, b) = cut(cs, s, t);
    match compare_start(cs, a, b) {
        Err(difference) => difference,
        Ok(_) if t_is_prefix && s.len() > t.len() => 0,
        Ok(_) => s.len().cmp(&t.len()) as i32,
    }
}

pub(crate) fn my_strnncollsp_cjk(cs: &CharsetInfo, s: &[u8], t: &[u8]) -> i32 {
    let (a, b) = cut(cs, s, t);
    let (a_rest, b_rest) = match compare_start(cs, a, b) {
        Err(difference) => return difference,
        Ok(rest) => rest,
    };
    let (s, t) = (&s[a.len() - a_rest.len()..], &t[b.len() - b_rest.len()..]);
    if matches!(cs.cset, CharsetHandler::Gbk | CharsetHandler::Big5) {
        return if s.len() < t.len() {
            compare_with_spaces(t, -1)
        } else {
            compare_with_spaces(s, 1)
        };
    }
    if s.is_empty() {
        compare_with_spaces(t, -1)
    } else {
        compare_with_spaces(s, 1)
    }
}

/// `my_strnxfrm_gbk`, `my_strnxfrm_big5`
pub(crate) fn my_strnxfrm_cjk(cs: &CharsetInfo, dst: &mut [u8], mut nweights: u32, src: &[u8], flags: u32) -> usize {
    let map = cs.sort_order();
    let (mut s, mut d) = (src, 0);
    while !s.is_empty() && nweights != 0 && d < dst.len() {
        nweights -= 1;
        if ismbchar_cjk(cs.cset, s) == 0 {
            dst[d] = map[s[0] as usize];
            (s, d) = (&s[1..], d + 1);
            continue;
        }
        let bytes = weight(cs, u16::from_be_bytes([s[0], s[1]])).to_be_bytes();
        let len = 2.min(dst.len() - d);
        dst[d..d + len].copy_from_slice(&bytes[..len]);
        (s, d) = (&s[2..], d + len);
    }
    my_strxfrm_pad(cs, dst, d, nweights, flags)
}
