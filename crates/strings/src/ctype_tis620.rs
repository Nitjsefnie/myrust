// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, strings/ctype-tis620.cc and strings/t_ctype.h.

//! Thai: a vowel written before its consonant is sorted behind it, and the marks of tone after all letters.

use crate::charset_info::CharsetInfo;
use crate::ctype::my_strxfrm_pad;
use crate::ctype_simple::compare_with_spaces;

fn is_consnt(c: u8) -> bool {
    (0xA1..=0xCE).contains(&c)
}

fn is_ldvowel(c: u8) -> bool {
    (0xE0..=0xE4).contains(&c)
}

/// `thai2sortable`: brings the letters into the order in which they are compared.
fn thai2sortable(cs: &CharsetInfo, s: &mut [u8]) {
    let to_lower = cs.to_lower.expect("letters");
    let len = s.len();
    let (mut p, mut tlen, mut l2bias) = (0, len, 248u8);
    while tlen > 0 {
        let c = s[p];
        if c < 128 {
            l2bias = l2bias.wrapping_sub(8);
            s[p] = to_lower[c as usize];
            (p, tlen) = (p + 1, tlen - 1);
            continue;
        }
        if is_consnt(c) {
            l2bias = l2bias.wrapping_sub(8);
        }
        if is_ldvowel(c) && tlen != 1 && is_consnt(s[p + 1]) {
            s.swap(p, p + 1);
            (p, tlen) = (p + 2, tlen - 2);
            continue;
        }
        // `L2_GARAN`, `L2_TYKHU` and the four tones
        let mark = match c {
            0xEC => 1,
            0xE7..=0xEB => c - 0xE7 + 2,
            _ => 0,
        };
        if mark != 0 {
            // MySQL moves what it has not seen yet, and a second mark takes the place of the first one.
            s.copy_within(p + 1..p + tlen, p);
            s[len - 1] = l2bias.wrapping_add(mark);
        } else {
            p += 1;
        }
        tlen -= 1;
    }
}

fn sortable(cs: &CharsetInfo, s: &[u8]) -> Vec<u8> {
    let mut s = s.to_vec();
    thai2sortable(cs, &mut s);
    s
}

/// A zero ends both strings, as MySQL uses `strcmp`.
pub(crate) fn my_strnncoll_tis620(cs: &CharsetInfo, s: &[u8], t: &[u8], t_is_prefix: bool) -> i32 {
    let s = if t_is_prefix { &s[..s.len().min(t.len())] } else { s };
    let (s, t) = (sortable(cs, s), sortable(cs, t));
    let until_zero = |s: &[u8]| s.iter().position(|&c| c == 0).unwrap_or(s.len());
    s[..until_zero(&s)].cmp(&t[..until_zero(&t)]) as i32
}

pub(crate) fn my_strnncollsp_tis620(cs: &CharsetInfo, s: &[u8], t: &[u8]) -> i32 {
    let (s, t) = (sortable(cs, s), sortable(cs, t));
    let len = s.len().min(t.len());
    match s[..len].cmp(&t[..len]) as i32 {
        0 if s.len() < t.len() => compare_with_spaces(&t[len..], -1),
        0 => compare_with_spaces(&s[len..], 1),
        difference => difference,
    }
}

pub(crate) fn my_strnxfrm_tis620(cs: &CharsetInfo, dst: &mut [u8], nweights: u32, src: &[u8], flags: u32) -> usize {
    let room = dst.len().min(src.len());
    let len = src[..room].iter().position(|&c| c == 0).unwrap_or(room);
    dst[..len].copy_from_slice(&src[..len]);
    thai2sortable(cs, &mut dst[..len]);
    let end = dst.len().min(nweights as usize);
    let len = len.min(end);
    let len = my_strxfrm_pad(cs, &mut dst[..end], len, (end - len) as u32, flags);
    my_strxfrm_pad(cs, dst, len, 0, flags)
}
