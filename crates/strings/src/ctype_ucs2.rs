// Copyright (c) 2003, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, strings/ctype-ucs2.cc.

//! The character sets whose characters have at least two bytes: `ucs2`, `utf16`, `utf16le`, `utf32`.
//!
//! What reads numbers with a point reads their text in ASCII, as all digits, signs and points are in it.

use crate::charset_info::*;
use crate::charset_list::CharsetHandler;
use crate::ctype::*;
use crate::ctype_utf8::my_tosort_unicode;
use mysys::my_strtoll10::{MY_ERRNO_EDOM, MY_ERRNO_ERANGE, Strtoll10, my_strtoll10};
use std::cmp::Ordering;

/// `EILSEQ`
const MY_ERRNO_EILSEQ: i32 = 84;

pub(crate) fn mb_wc_wide(cset: CharsetHandler, s: &[u8]) -> (i32, u32) {
    let unit = |at: usize| match cset {
        CharsetHandler::Utf16le => u32::from(s[at]) | u32::from(s[at + 1]) << 8,
        _ => u32::from(s[at]) << 8 | u32::from(s[at + 1]),
    };
    if cset == CharsetHandler::Utf32 {
        if s.len() < 4 {
            return (MY_CS_TOOSMALL4, 0);
        }
        return (4, unit(0) << 16 | unit(2));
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

/// `my_well_formed_len_utf32`: a part of a character at the end makes the whole string wrong.
pub(crate) fn well_formed_len_utf32(s: &[u8], nchars: usize) -> (usize, bool) {
    if !s.len().is_multiple_of(4) {
        return (0, true);
    }
    let mut at = 0;
    for c in s.chunks(4).take(nchars) {
        if !matches!(c, [0, 1..=0x10, ..] | [0, 0, 0..=0xD7 | 0xE0.., _]) {
            return (at, true);
        }
        at += 4;
    }
    (at, false)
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

    /// `my_numchars_ucs2`, `…_utf16`, `…_utf32`: what is no character ends the text.
    pub(crate) fn numchars_wide(&self, s: &[u8]) -> usize {
        match self.mbmaxlen == self.mbminlen {
            true => s.len() / self.mbminlen as usize,
            false => self.charpos_utf16(s, usize::MAX).1,
        }
    }

    /// `my_charpos_ucs2`, `…_utf16`, `…_utf32`
    pub(crate) fn charpos_wide(&self, s: &[u8], pos: usize) -> usize {
        let unit = self.mbminlen as usize;
        let is_outside = match self.cset {
            // So it stands there: characters against bytes.
            CharsetHandler::Ucs2 => pos > s.len(),
            CharsetHandler::Utf32 => pos.saturating_mul(4) > s.len(),
            _ => match self.charpos_utf16(s, pos) {
                (at, found) if found == pos => return at,
                _ => true,
            },
        };
        if is_outside { s.len() + unit } else { pos * unit }
    }

    /// Goes over `pos` characters, or as many as there are: where it ends, and the number.
    fn charpos_utf16(&self, s: &[u8], pos: usize) -> (usize, usize) {
        let (mut at, mut found) = (0, 0);
        while found < pos {
            match mb_wc_wide(self.cset, &s[at..]) {
                (len @ 1.., _) => (at, found) = (at + len as usize, found + 1),
                _ => break,
            }
        }
        (at, found)
    }

    /// The text that a number may be in, in ASCII
    fn ascii_of_wide(&self, s: &[u8]) -> Vec<u8> {
        let mut rest = s;
        let mut out = Vec::with_capacity(rest.len() / 2);
        loop {
            match mb_wc_wide(self.cset, rest) {
                (len @ 1.., wc @ 1..=0x65) => {
                    out.push(wc as u8);
                    rest = &rest[len as usize..];
                }
                _ => return out,
            }
        }
    }

    /// Reads a number with a point by the function for ASCII: `my_strntod_mb2_or_mb4`, `my_strntoull10rnd_mb2_or_mb4`
    pub(crate) fn number_of_wide<T>(&self, s: &[u8], read: impl FnOnce(&[u8]) -> StrNum<T>) -> StrNum<T> {
        // The first 255 bytes, as in MySQL
        let mut number = read(&self.ascii_of_wide(&s[..s.len().min(255)]));
        number.end *= self.mbminlen as usize;
        number
    }

    /// `my_strtoll10_mb2`, `my_strtoll10_utf32`
    pub(crate) fn strtoll10_wide(&self, s: &[u8]) -> Strtoll10 {
        let mut number = my_strtoll10(&self.ascii_of_wide(s));
        number.end *= self.mbminlen as usize;
        number
    }

    /// The common part of `my_strntol_mb2_or_mb4` and the like: whether it is negative, and the number of at most `max`; the error is that of an
    /// overflow, too. `end` is behind the character that ended it.
    pub(crate) fn integer_wide(&self, s: &[u8], base: u32, max: u64) -> (bool, StrNum<u64>) {
        let mut is_negative = false;
        let mut at = 0;
        let fail = |end: usize, len: i32| StrNum {
            value: 0,
            end,
            error: if len == MY_CS_ILSEQ {
                MY_ERRNO_EILSEQ
            } else {
                MY_ERRNO_EDOM
            },
        };
        loop {
            let (len, wc) = mb_wc_wide(self.cset, &s[at..]);
            if len <= 0 {
                return (false, fail(at, len));
            }
            match char::from_u32(wc) {
                Some(' ' | '\t' | '+') => {}
                Some('-') => is_negative = !is_negative,
                _ => break,
            }
            at += len as usize;
        }
        let (start, mut value, mut is_over) = (at, 0u64, false);
        loop {
            let (len, wc) = mb_wc_wide(self.cset, &s[at..]);
            if len == MY_CS_ILSEQ {
                return (false, fail(at, len));
            }
            if len <= 0 {
                break;
            }
            at += len as usize;
            let digit = char::from_u32(wc).filter(char::is_ascii).and_then(|c| c.to_digit(36));
            let Some(digit) = digit.filter(|&digit| digit < base) else {
                break;
            };
            let next = value.checked_mul(base.into()).and_then(|v| v.checked_add(digit.into()));
            match next.filter(|&next| next <= max) {
                Some(next) => value = next,
                None => is_over = true,
            }
        }
        if at == start {
            return (false, fail(at, 0));
        }
        let error = if is_over { MY_ERRNO_ERANGE } else { 0 };
        (is_negative, StrNum { value, end: at, error })
    }

    /// One that has a sign, between `-max - 1` and `max`
    pub(crate) fn signed_wide(&self, s: &[u8], base: u32, max: u64) -> StrNum<i64> {
        let (is_negative, number) = self.integer_wide(s, base, max * 2 + 1);
        let is_over = number.error == MY_ERRNO_ERANGE || number.value > max + u64::from(is_negative);
        let value = match (is_over, is_negative) {
            (true, true) => -(max as i64) - 1,
            (true, false) => max as i64,
            (false, true) => (number.value as i64).wrapping_neg(),
            (false, false) => number.value as i64,
        };
        StrNum {
            value,
            end: number.end,
            error: if is_over { MY_ERRNO_ERANGE } else { number.error },
        }
    }

    pub(crate) fn unsigned_wide(&self, s: &[u8], base: u32, max: u64) -> StrNum<u64> {
        let (is_negative, mut number) = self.integer_wide(s, base, max);
        match number.error {
            MY_ERRNO_ERANGE => number.value = max,
            _ if is_negative => number.value = number.value.wrapping_neg(),
            _ => {}
        }
        number
    }

    /// `my_scan_mb2`, `my_scan_utf32`: only spaces are looked for.
    pub(crate) fn scan_wide(&self, s: &[u8], sq: Sequence) -> usize {
        let mut at = 0;
        while sq == Sequence::Spaces
            && let (len @ 1.., 0x20) = mb_wc_wide(self.cset, &s[at..])
        {
            at += len as usize;
        }
        at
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

/// `my_caseup_ucs2` and its like: from the first character that cannot be changed in its place the string stays as it is; a name ends before its
/// first zero.
pub(crate) fn casefold_wide(cset: CharsetHandler, s: &mut Vec<u8>, up_to_zero: bool, fold: impl Fn(u32) -> u32) {
    let mut at = 0;
    while let (len @ 1.., wc) = mb_wc_wide(cset, &s[at..]) {
        if up_to_zero && wc == 0 {
            s.truncate(at);
            return;
        }
        let mut one = [0; 4];
        if wc_mb_wide(cset, fold(wc), &mut one) != len {
            return;
        }
        let end = at + len as usize;
        s[at..end].copy_from_slice(&one[..len as usize]);
        at = end;
    }
}
