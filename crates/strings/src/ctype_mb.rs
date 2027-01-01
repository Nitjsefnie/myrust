// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, strings/ctype-mb.cc.

//! What the character sets with characters of several bytes have in common.

use crate::charset_info::*;
use crate::charset_list::UNI_CTYPE;
use crate::ctype::{MatchT, my_strxfrm_pad, stack_overrun};
use crate::ctype_simple::{compare_with_spaces, my_hash_sort_bin, skip_trailing_space};
use crate::tables::{MY_UCA_CNT_HEAD, MY_UCA_CNT_TAIL, bytes256};

/// How to read the character at the start of a string: `mb_wc`. The loops over a string are made for each kind.
pub(crate) trait MbWc: Copy {
    fn mb_wc(self, s: &[u8]) -> (i32, u32);
}

/// `Mb_wc_through_function_pointer`: any character set.
#[derive(Clone, Copy)]
pub(crate) struct AnyMbWc<'a>(pub(crate) &'a CharsetInfo);

impl MbWc for AnyMbWc<'_> {
    fn mb_wc(self, s: &[u8]) -> (i32, u32) {
        self.0.mb_wc(s)
    }
}

/// How many bytes to go for one character, or one byte that is none.
#[inline(always)]
fn step(cs: &CharsetInfo, s: &[u8]) -> usize {
    cs.ismbchar(s).max(1)
}

pub(crate) fn my_numchars_mb(cs: &CharsetInfo, s: &[u8]) -> usize {
    let (mut pos, mut count) = (0, 0);
    while pos < s.len() {
        pos += step(cs, &s[pos..]);
        count += 1;
    }
    count
}

pub(crate) fn my_charpos_mb3(cs: &CharsetInfo, s: &[u8], mut length: usize) -> usize {
    let mut pos = 0;
    while length != 0 && pos < s.len() {
        pos += step(cs, &s[pos..]);
        length -= 1;
    }
    if length != 0 { s.len() + 2 } else { pos }
}

pub(crate) fn my_well_formed_len_mb<M: MbWc>(m: M, s: &[u8], nchars: usize) -> (usize, bool) {
    let mut pos = 0;
    for _ in 0..nchars {
        let (len, _) = m.mb_wc(&s[pos..]);
        if len <= 0 {
            return (pos, pos < s.len());
        }
        pos += len as usize;
    }
    (pos, false)
}

/// `my_wildcmp_mb` with `conv` = the sort order, `my_wildcmp_mb_bin` with the byte itself.
pub(crate) fn my_wildcmp_mb<F: Fn(u8) -> u8 + Copy>(
    cs: &CharsetInfo,
    conv: F,
    str: &[u8],
    wild: &[u8],
    (escape, w_one, w_many): (i32, i32, i32),
    recurse_level: i32,
) -> i32 {
    let mut result = -1; // not found, using wildcards
    if stack_overrun(recurse_level) {
        return -1;
    }
    let (mut s, mut w) = (0, 0);
    while w != wild.len() {
        while wild[w] as i32 != w_many && wild[w] as i32 != w_one {
            if wild[w] as i32 == escape && w + 1 != wild.len() {
                w += 1;
            }
            let l = cs.ismbchar(&wild[w..]);
            if l != 0 {
                if !str[s..].starts_with(&wild[w..w + l]) {
                    return 1;
                }
                s += l;
                w += l;
            } else {
                if s == str.len() || conv(wild[w]) != conv(str[s]) {
                    return 1;
                }
                s += 1;
                w += 1;
            }
            if w == wild.len() {
                return (s != str.len()) as i32;
            }
            result = 1; // found an anchor character
        }
        if wild[w] as i32 == w_one {
            loop {
                if s == str.len() {
                    return result;
                }
                s += step(cs, &str[s..]);
                w += 1;
                if w >= wild.len() || wild[w] as i32 != w_one {
                    break;
                }
            }
            if w == wild.len() {
                break;
            }
        }
        if wild[w] as i32 == w_many {
            w += 1;
            while w != wild.len() {
                if wild[w] as i32 == w_one {
                    if s == str.len() {
                        return -1;
                    }
                    s += step(cs, &str[s..]);
                } else if wild[w] as i32 != w_many {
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
            let mb_len = cs.ismbchar(&wild[w..]);
            let mb = &wild[w..w + mb_len.max(1)];
            w += mb.len();
            loop {
                loop {
                    if s >= str.len() {
                        return -1;
                    }
                    if mb_len > 0 {
                        if str[s..].starts_with(mb) {
                            s += mb_len;
                            break;
                        }
                    } else if cs.ismbchar(&str[s..]) == 0 && conv(str[s]) == conv(mb[0]) {
                        s += 1;
                        break;
                    }
                    s += step(cs, &str[s..]);
                }
                let tmp = my_wildcmp_mb(
                    cs,
                    conv,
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

pub(crate) fn my_instr_mb(cs: &CharsetInfo, b: &[u8], s: &[u8]) -> Option<MatchT> {
    if s.is_empty() {
        return Some(MatchT { end: 0, mb_len: 0 });
    }
    let (mut pos, mut chars) = (0, 0);
    while pos < b.len() {
        if cs.strnncoll(&b[pos..], s, true) == 0 {
            return Some(MatchT {
                end: pos,
                mb_len: chars,
            });
        }
        pos += step(cs, &b[pos..]);
        chars += 1;
    }
    None
}

/// `my_strnncoll_mb_bin`, `my_strnncoll_binary`, `my_strnncoll_8bit_bin`. MySQL returns the difference of the lengths.
#[inline]
pub(crate) fn my_strnncoll_mb_bin(s: &[u8], t: &[u8], t_is_prefix: bool) -> i32 {
    let s = if t_is_prefix { &s[..s.len().min(t.len())] } else { s };
    s.cmp(t) as i32
}

/// `my_strnncollsp_mb_bin`, `my_strnncollsp_8bit_bin`
pub(crate) fn my_strnncollsp_mb_bin(a: &[u8], b: &[u8]) -> i32 {
    let length = a.len().min(b.len());
    match a[..length].cmp(&b[..length]) as i32 {
        0 if a.len() < b.len() => compare_with_spaces(&b[length..], -1),
        0 => compare_with_spaces(&a[length..], 1),
        difference => difference,
    }
}

/// `my_hash_sort_mb_bin`, `my_hash_sort_8bit_bin`
pub(crate) fn my_hash_sort_mb_bin(key: &[u8], nr1: &mut u64, nr2: &mut u64) {
    my_hash_sort_bin(skip_trailing_space(key), nr1, nr2)
}

/// For character sets whose characters of several bytes are their own weights.
pub(crate) fn my_strnxfrm_mb(cs: &CharsetInfo, dst: &mut [u8], mut nweights: u32, src: &[u8], flags: u32) -> usize {
    let (mut s, mut d) = (0, 0);
    while s < src.len() && nweights != 0 && d < dst.len() {
        nweights -= 1;
        let chlen = if src[s] < 128 { 0 } else { cs.ismbchar(&src[s..]) };
        if chlen == 0 {
            dst[d] = match cs.sort_order {
                Some(map) => map[src[s] as usize],
                None => src[s],
            };
            // MySQL leaves the sort order out for these if the string is sure to fit; it maps them to themselves.
            s += 1;
            d += 1;
        } else {
            let len = chlen.min(dst.len() - d);
            dst[d..d + len].copy_from_slice(&src[s..s + len]);
            s += len;
            d += len;
        }
    }
    my_strxfrm_pad(cs, dst, d, nweights, flags)
}

fn pad_max_char(cs: &CharsetInfo, str: &mut [u8]) {
    let mut buf = [0u8; 10];
    let max = cs.max_sort_char;
    let buflen = if cs.state & MY_CS_UNICODE != 0 {
        cs.wc_mb(max, &mut buf) as usize
    } else {
        // GB18030 is the only one with a largest character of four bytes.
        let len = if max <= 0xFF {
            1
        } else if max <= 0xFFFF {
            2
        } else {
            4
        };
        buf[..len].copy_from_slice(&max.to_be_bytes()[4 - len..]);
        len
    };
    let mut chunks = str.chunks_exact_mut(buflen);
    for chunk in &mut chunks {
        chunk.copy_from_slice(&buf[..buflen]);
    }
    chunks.into_remainder().fill(b' ');
}

/// Fills `min_str` and `max_str` to their ends and returns the lengths of the two bounds.
pub(crate) fn my_like_range_mb(
    cs: &CharsetInfo,
    ptr: &[u8],
    (escape, w_one, w_many): (u8, u8, u8),
    min_str: &mut [u8],
    max_str: &mut [u8],
) -> Option<(usize, usize)> {
    let res_length = min_str.len();
    let mut maxcharlen = res_length / cs.mbmaxlen as usize;
    let (mut p, mut out) = (0, 0);
    let contractions = cs.uca.and_then(|uca| Some((uca.version, uca.contractions.as_ref()?)));
    let fill_max_and_min = |min_str: &mut [u8], max_str: &mut [u8], out: usize| {
        pad_max_char(cs, &mut max_str[out..]);
        if cs.is_binsort() || cs.pad_attribute == Pad::NoPad {
            // Spaces, because for CHAR the length is not looked at.
            min_str[out..].fill(b' ');
            Some((out, res_length))
        } else {
            min_str[out..].fill(cs.min_sort_char as u8);
            Some((res_length, res_length))
        }
    };
    while p != ptr.len() && out != res_length && maxcharlen != 0 {
        if ptr[p] == escape && p + 1 != ptr.len() {
            p += 1;
        } else if ptr[p] == w_one || ptr[p] == w_many {
            return fill_max_and_min(min_str, max_str, out);
        }
        let mut len = cs.ismbchar(&ptr[p..]);
        if len > 1 {
            if out + len > res_length {
                break;
            }
        } else {
            len = 1;
            // Of 'abc%' in Czech, 'c' can be a letter or the start of the letter 'ch', which is sorted elsewhere: the range
            // is then that of 'ab%'. Letters that are a contraction are put together.
            if let Some((version, contractions)) = contractions
                && p + 1 < ptr.len()
                && contractions.flags(ptr[p] as u32) & MY_UCA_CNT_HEAD != 0
            {
                if ptr[p + 1] == w_one || ptr[p + 1] == w_many {
                    return fill_max_and_min(min_str, max_str, out);
                }
                // MySQL looks for the second one as a signed byte.
                if contractions.flags(ptr[p + 1] as u32) & MY_UCA_CNT_TAIL != 0
                    && contractions
                        .contraction2(version, ptr[p] as u32, ptr[p + 1] as i8 as i32 as u32)
                        .is_some()
                {
                    if maxcharlen == 1 || out + 1 >= res_length {
                        return fill_max_and_min(min_str, max_str, out);
                    }
                    len = 2;
                    maxcharlen -= 1;
                }
            }
        }
        min_str[out..out + len].copy_from_slice(&ptr[p..p + len]);
        max_str[out..out + len].copy_from_slice(&ptr[p..p + len]);
        out += len;
        p += len;
        maxcharlen -= 1;
    }
    min_str[out..].fill(b' ');
    max_str[out..].fill(b' ');
    Some((out, out))
}

/// `my_like_range_generic`, for the character sets with at least two bytes for each character.
pub(crate) fn my_like_range_generic(
    cs: &CharsetInfo,
    ptr: &[u8],
    (escape, w_one, w_many): (u8, u8, u8),
    min_str: &mut [u8],
    max_str: &mut [u8],
) -> Option<(usize, usize)> {
    let res_length = min_str.len();
    let mut charlen = res_length / cs.mbmaxlen as usize;
    let (mut p, mut min_len, mut max_len) = (0, 0, 0);
    let contractions = cs.uca.and_then(|uca| Some((uca.version, uca.contractions.as_ref()?)));
    // Writes one character to each bound; `false` if one has no room for it.
    let mut put = |low: u32, high: u32, min_len: &mut usize, max_len: &mut usize| {
        for (wc, to, len) in [(low, &mut *min_str, min_len), (high, &mut *max_str, max_len)] {
            match cs.wc_mb(wc, &mut to[*len..]) {
                written @ 1.. => *len += written as usize,
                _ => return false,
            }
        }
        true
    };
    let mut lengths = None;
    while charlen > 0 {
        charlen -= 1;
        let (len, mut wc) = cs.mb_wc(&ptr[p..]);
        match len {
            MY_CS_ILSEQ => return None,
            ..=0 => break,
            _ => p += len as usize,
        }
        let (mut low, mut high) = (wc, wc);
        if wc == escape.into() {
            // An escape at the end stands for itself.
            match cs.mb_wc(&ptr[p..]) {
                (MY_CS_ILSEQ, _) => return None,
                (len @ 1.., escaped) => (p, low, high) = (p + len as usize, escaped, escaped),
                _ => {}
            }
        } else if wc == w_one.into() {
            (low, high) = (cs.min_sort_char, cs.max_sort_char);
        } else if wc == w_many.into() {
            lengths = Some((if cs.is_binsort() { min_len } else { res_length }, res_length));
            break;
        } else if let Some((version, contractions)) = contractions
            && contractions.flags(wc) & MY_UCA_CNT_HEAD != 0
            && let (len @ 1.., tail) = cs.mb_wc(&ptr[p..])
        {
            let is_contraction = contractions.flags(tail) & MY_UCA_CNT_TAIL != 0
                && contractions
                    .contraction2(version, wc, tail)
                    .is_some_and(|weight| weight != 0);
            if tail == w_one.into() || tail == w_many.into() || is_contraction && charlen == 0 {
                lengths = Some((res_length, res_length));
                break;
            }
            if is_contraction {
                p += len as usize;
                charlen -= 1;
                if !put(wc, wc, &mut min_len, &mut max_len) {
                    break;
                }
                wc = tail;
                (low, high) = (wc, wc);
            }
        }
        if !put(low, high, &mut min_len, &mut max_len) {
            break;
        }
    }
    cs.fill(&mut min_str[min_len..], cs.min_sort_char);
    cs.fill(&mut max_str[max_len..], cs.max_sort_char);
    Some(lengths.unwrap_or((min_len, max_len)))
}

/// `my_mb_ctype_mb`: the length of the character and its `MY_CHAR_` bits.
pub(crate) fn my_mb_ctype_mb<M: MbWc>(m: M, s: &[u8]) -> (i32, u8) {
    let (res, wc) = m.mb_wc(s);
    if res <= 0 || wc > 0xFFFF {
        return (res, 0);
    }
    let ctype = match UNI_CTYPE[(wc >> 8) as usize] {
        page if page < 256 => page as u8,
        page => bytes256(page as usize - 256)[wc as usize & 0xFF],
    };
    (res, ctype)
}
