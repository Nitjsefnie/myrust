// Copyright (c) 2003, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, strings/ctype-ucs2.cc.

//! The character sets whose characters have at least two bytes: `ucs2`, `utf16`, `utf16le`, `utf32`.
//!
//! What reads numbers reads their text in ASCII, as all digits, signs and points are in it.

use crate::charset_info::*;
use crate::charset_list::CharsetHandler;
use crate::ctype::*;
use crate::ctype_utf8::my_tosort_unicode;
use std::cmp::Ordering;

pub(crate) fn mb_wc_wide(cset: CharsetHandler, s: &[u8]) -> (i32, u32) {
    let unit = |at: usize| match cset {
        CharsetHandler::Utf16le => u32::from(s[at]) | u32::from(s[at + 1]) << 8,
        _ => u32::from(s[at]) << 8 | u32::from(s[at + 1]),
    };
    if cset == CharsetHandler::Utf32 {
        if s.len() < 4 {
            return (MY_CS_TOOSMALL4, 0);
        }
        let wc = unit(0) << 16 | unit(2);
        return if wc > 0x10_FFFF { (MY_CS_ILSEQ, 0) } else { (4, wc) };
    }
    if s.len() < 2 {
        return (MY_CS_TOOSMALL2, 0);
    }
    let first = unit(0);
    if cset == CharsetHandler::Ucs2 || first & 0xF800 != 0xD800 {
        return (2, first);
    }
    // `MY_UTF16_HIGH_HEAD`, `MY_UTF16_LOW_HEAD`
    if first & 0xFC00 == 0xDC00 {
        return (MY_CS_ILSEQ, 0);
    }
    if s.len() < 4 {
        return (MY_CS_TOOSMALL4, 0);
    }
    let second = unit(2);
    if second & 0xFC00 != 0xDC00 {
        return (MY_CS_ILSEQ, 0);
    }
    (4, ((first & 0x3FF) << 10 | second & 0x3FF) + 0x1_0000)
}

pub(crate) fn wc_mb_wide(cset: CharsetHandler, wc: u32, s: &mut [u8]) -> i32 {
    if cset == CharsetHandler::Utf32 {
        let Some(to) = s.get_mut(..4) else {
            return MY_CS_TOOSMALL4;
        };
        if wc > 0x10_FFFF {
            return MY_CS_ILUNI;
        }
        to.copy_from_slice(&wc.to_be_bytes());
        return 4;
    }
    let bytes = |unit: u32| match cset {
        CharsetHandler::Utf16le => (unit as u16).to_le_bytes(),
        _ => (unit as u16).to_be_bytes(),
    };
    if wc <= 0xFFFF {
        let Some(to) = s.get_mut(..2) else {
            return MY_CS_TOOSMALL2;
        };
        if cset != CharsetHandler::Ucs2 && wc & 0xF800 == 0xD800 {
            return MY_CS_ILUNI;
        }
        to.copy_from_slice(&bytes(wc));
        return 2;
    }
    if cset == CharsetHandler::Ucs2 || wc > 0x10_FFFF {
        return MY_CS_ILUNI;
    }
    let Some(to) = s.get_mut(..4) else {
        return MY_CS_TOOSMALL4;
    };
    let wc = wc - 0x1_0000;
    to[..2].copy_from_slice(&bytes(0xD800 | wc >> 10));
    to[2..].copy_from_slice(&bytes(0xDC00 | wc & 0x3FF));
    4
}

impl CharsetInfo {
    pub(crate) fn is_wide(&self) -> bool {
        self.mbminlen != 1
    }

    /// `my_lengthsp_mb2`, `my_lengthsp_mb4`
    pub(crate) fn lengthsp_wide(&self, s: &[u8]) -> usize {
        let mut space = [0; 4];
        let len = wc_mb_wide(self.cset, u32::from(b' '), &mut space) as usize;
        let mut end = s.len();
        while end >= len && s[end - len..end] == space[..len] {
            end -= len;
        }
        end
    }

    /// `my_fill_mb2`, `my_fill_utf32`
    pub(crate) fn fill_wide(&self, s: &mut [u8], fill: u32) {
        let mut one = [0; 4];
        let len = wc_mb_wide(self.cset, fill, &mut one).max(1) as usize;
        for to in s.chunks_mut(len) {
            let n = to.len();
            to.copy_from_slice(if n == len { &one[..len] } else { &[0; 4][..n] });
        }
    }

    /// The text in ASCII; what is not in it becomes a byte that no number has. All characters before it have `mbminlen` bytes.
    pub(crate) fn ascii_of_wide(&self, s: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(s.len() / 2);
        let mut rest = s;
        loop {
            let (len, wc) = mb_wc_wide(self.cset, rest);
            if len <= 0 {
                return out;
            }
            out.push(if wc < 0x80 { wc as u8 } else { 0xFF });
            rest = &rest[len as usize..];
        }
    }

    /// Reads a number by the function for ASCII.
    pub(crate) fn number_of_wide<T>(&self, s: &[u8], read: impl FnOnce(&[u8]) -> StrNum<T>) -> StrNum<T> {
        let mut number = read(&self.ascii_of_wide(s));
        number.end *= self.mbminlen as usize;
        number
    }

    /// The weight of a character: itself in the `_bin` collations
    fn weight(&self, wc: u32, is_bin: bool) -> u32 {
        if is_bin {
            wc
        } else {
            my_tosort_unicode(self.caseinfo(), wc, self.state)
        }
    }

    /// `my_strnncoll_ucs2`, `…_utf16`, `…_utf32` and their `_bin`; with `pads` `my_strnncollsp_…`. A character that is none makes it a
    /// comparison of bytes.
    pub(crate) fn strnncoll_wide(&self, s: &[u8], t: &[u8], t_is_prefix: bool, pads: bool, is_bin: bool) -> i32 {
        let cut = |s: &'_ [u8]| if pads { self.lengthsp_wide(s) } else { s.len() };
        let (mut s, mut t) = (&s[..cut(s)], &t[..cut(t)]);
        while !s.is_empty() && !t.is_empty() {
            let ((s_len, s_wc), (t_len, t_wc)) = (mb_wc_wide(self.cset, s), mb_wc_wide(self.cset, t));
            if s_len <= 0 || t_len <= 0 {
                return s.cmp(t) as i32;
            }
            match self.weight(s_wc, is_bin).cmp(&self.weight(t_wc, is_bin)) {
                Ordering::Equal => {}
                other => return other as i32,
            }
            (s, t) = (&s[s_len as usize..], &t[t_len as usize..]);
        }
        if t_is_prefix {
            return -i32::from(!t.is_empty());
        }
        if !pads || s.is_empty() && t.is_empty() {
            return s.len().cmp(&t.len()) as i32;
        }
        let (mut rest, sign) = if s.is_empty() { (t, -1) } else { (s, 1) };
        loop {
            let (len, wc) = mb_wc_wide(self.cset, rest);
            if len <= 0 {
                return 0;
            }
            match self.weight(wc, is_bin).cmp(&u32::from(b' ')) {
                Ordering::Equal => rest = &rest[len as usize..],
                other => return sign * other as i32,
            }
        }
    }

    /// `my_hash_sort_ucs2`, `…_utf16`, `…_utf32`
    pub(crate) fn hash_sort_wide(&self, s: &[u8], nr1: &mut u64, nr2: &mut u64) {
        let mut rest = &s[..self.lengthsp_wide(s)];
        let mut add = |ch: u32| {
            *nr1 ^= ((*nr1 & 63) + *nr2).wrapping_mul(ch.into()).wrapping_add(*nr1 << 8);
            *nr2 = nr2.wrapping_add(3);
        };
        loop {
            let (len, wc) = mb_wc_wide(self.cset, rest);
            if len <= 0 {
                return;
            }
            let wc = self.weight(wc, false);
            if self.cset == CharsetHandler::Utf32 {
                wc.to_be_bytes().into_iter().for_each(|b| add(b.into()));
            } else {
                add(wc & 0xFF);
                add(wc >> 8);
            }
            rest = &rest[len as usize..];
        }
    }
}

/// `my_caseup_ucs2` and its like: as `casefold_utf8` a string ends before the first wrong byte.
pub(crate) fn casefold_wide(cset: CharsetHandler, s: &mut Vec<u8>, up_to_zero: bool, fold: impl Fn(u32) -> u32) {
    let mut out = Vec::with_capacity(s.len());
    let mut rest = &s[..];
    loop {
        let (len, wc) = mb_wc_wide(cset, rest);
        if len <= 0 || up_to_zero && wc == 0 {
            break;
        }
        let mut one = [0; 4];
        let written = wc_mb_wide(cset, fold(wc), &mut one);
        if written != len {
            break;
        }
        out.extend(&one[..len as usize]);
        rest = &rest[len as usize..];
    }
    *s = out;
}
