// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, strings/ctype.cc and the handlers of include/mysql/strings/m_ctype.h.

//! The operations of a character set and of a collation, as methods of `CharsetInfo`.

use std::sync::OnceLock;

use mysys::int2str::longlong10_to_str;
use mysys::my_strtoll10::{Strtoll10, my_strtoll10};

use crate::charset_info::*;
use crate::ctype_cjk::*;
use crate::ctype_czech::*;
use crate::ctype_filename::*;
use crate::ctype_gb18030::*;
use crate::ctype_latin1::*;
use crate::ctype_mb::*;
use crate::ctype_simple::*;
use crate::ctype_tis620::*;
use crate::ctype_uca::*;
use crate::ctype_ucs2::{casefold_wide, mb_wc_wide, wc_mb_wide, well_formed_len_utf32};
use crate::ctype_utf8::*;

/// `my_match_t`: where a string was found, in bytes and in characters.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MatchT {
    pub end: usize,
    pub mb_len: usize,
}

/// What `strntoll` and its siblings read.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct StrNum<T> {
    pub value: T,
    /// Where reading stopped; 0 if there was no number.
    pub end: usize,
    /// 0, `MY_ERRNO_ERANGE` (`value` is the nearest number there is) or `MY_ERRNO_EDOM` (no digits).
    pub error: i32,
}

static STACK_GUARD: OnceLock<fn(i32) -> bool> = OnceLock::new();

/// `my_string_stack_guard`: a function of the server that is asked with the depth of the recursion of `LIKE` whether the
/// stack is used up, and reports it. The first one set stays.
pub fn set_my_string_stack_guard(guard: fn(i32) -> bool) {
    let _ = STACK_GUARD.set(guard);
}

pub(crate) fn stack_overrun(recurse_level: i32) -> bool {
    STACK_GUARD.get().is_some_and(|guard| guard(recurse_level))
}

/// Fills up the weights of a string: those of `nweights` more characters, or all of `dst`. Returns the length.
pub(crate) fn my_strxfrm_pad(cs: &CharsetInfo, dst: &mut [u8], mut len: usize, nweights: u32, flags: u32) -> usize {
    if nweights != 0 && len < dst.len() {
        let fill_length = (dst.len() - len).min((nweights * cs.mbminlen) as usize);
        cs.fill(&mut dst[len..len + fill_length], cs.pad_char as u32);
        len += fill_length;
    }
    if flags & MY_STRXFRM_PAD_TO_MAXLEN != 0 && len < dst.len() {
        cs.fill(&mut dst[len..], cs.pad_char as u32);
        len = dst.len();
    }
    len
}

/// Makes the expression for each way to read a character that is worth its own code.
macro_rules! with_mb_wc {
    ($cs:expr, $m:ident => $body:expr) => {
        match $cs.cset {
            CharsetHandler::Utf8mb4 => {
                let $m = Utf8mb4;
                $body
            }
            CharsetHandler::Utf8mb3 => {
                let $m = Utf8mb3;
                $body
            }
            _ => {
                let $m = AnyMbWc($cs);
                $body
            }
        }
    };
}

/// The character set.
impl CharsetInfo {
    /// Whether a character can have more than one byte. If not, there is no `ismbchar`.
    pub fn use_mb(&self) -> bool {
        self.mbmaxlen > 1
    }

    /// The number of bytes of the character at the start of `s` if it has more than one, otherwise 0.
    #[inline(always)]
    pub fn ismbchar(&self, s: &[u8]) -> usize {
        let len = match self.cset {
            CharsetHandler::Utf8mb4 => Utf8mb4.mb_wc(s).0,
            CharsetHandler::Utf8mb3 => Utf8mb3.mb_wc(s).0,
            _ if self.mbmaxlen == 1 => 0,
            _ if self.is_wide() => mb_wc_wide(self.cset, s).0,
            _ if is_gb18030(self.cset) => return my_ismbchar_gb18030(s),
            _ => return ismbchar_cjk(self.cset, s),
        };
        if len > 1 { len as usize } else { 0 }
    }

    /// The number of bytes of a character that begins with the byte `c`; 0 if none does.
    pub fn mbcharlen(&self, c: u32) -> u32 {
        match self.cset {
            CharsetHandler::Utf8mb4 => my_mbcharlen_utf8(Utf8mb4, c),
            CharsetHandler::Utf8mb3 => my_mbcharlen_utf8(Utf8mb3, c),
            _ if self.mbmaxlen == 1 => 1,
            _ if self.is_wide() => self.mbminlen,
            _ if is_gb18030(self.cset) => my_mbcharlen_gb18030(c),
            _ => mbcharlen_cjk(self.cset, c as u8),
        }
    }

    /// The number of characters; a byte that belongs to none is one.
    pub fn numchars(&self, s: &[u8]) -> usize {
        if self.mbmaxlen == 1 {
            return s.len();
        }
        if self.is_wide() {
            return self.numchars_wide(s);
        }
        my_numchars_mb(self, s)
    }

    /// Where character number `pos` begins, from 0; more than the length if the string is shorter.
    pub fn charpos(&self, s: &[u8], pos: usize) -> usize {
        match self.cset {
            CharsetHandler::Utf8mb4 => my_charpos_mb4(s, pos),
            _ if self.mbmaxlen == 1 => pos,
            _ if self.is_wide() => self.charpos_wide(s, pos),
            _ => my_charpos_mb3(self, s, pos),
        }
    }

    /// The length in bytes of the well-formed start of `s`, `nchars` characters at most, and whether a wrong byte ended it.
    pub fn well_formed_len(&self, s: &[u8], nchars: usize) -> (usize, bool) {
        match self.cset {
            CharsetHandler::Ascii => {
                let len = s.iter().position(|&c| c >= 0x80);
                (len.unwrap_or(s.len()), len.is_some())
            }
            _ if self.mbmaxlen == 1 => (s.len().min(nchars), false),
            CharsetHandler::Utf8mb4 => my_well_formed_len_mb(Utf8mb4, s, nchars),
            CharsetHandler::Utf8mb3 => my_well_formed_len_mb(Utf8mb3, s, nchars),
            CharsetHandler::Utf32 => well_formed_len_utf32(s, nchars),
            _ if self.is_wide() => my_well_formed_len_mb(AnyMbWc(self), s, nchars),
            _ => {
                let mut pos = 0;
                for _ in 0..nchars {
                    let rest = &s[pos..];
                    if rest.is_empty() {
                        break;
                    }
                    let one = match is_gb18030(self.cset) {
                        true => well_formed_gb18030(rest),
                        false => well_formed_cjk(self.cset, rest),
                    };
                    match one {
                        Ok(len) => pos += len,
                        Err(is_error) => return (pos, is_error),
                    }
                }
                (pos, false)
            }
        }
    }

    /// The length without the spaces at the end; for `binary` the whole length.
    pub fn lengthsp(&self, s: &[u8]) -> usize {
        match self.cset {
            CharsetHandler::Binary => s.len(),
            _ if self.is_wide() => self.lengthsp_wide(s),
            _ => skip_trailing_space(s).len(),
        }
    }

    /// `validate_string`: `None` for a text of this character set, else the length of its valid start and whether the wrong
    /// character has no length. In a set of one byte each has one.
    pub fn validate_string(&self, s: &[u8]) -> Option<(usize, bool)> {
        if self.mbmaxlen > 1 {
            let (valid, wrong) = self.well_formed_len(s, s.len());
            return wrong.then_some((valid, true));
        }
        let valid = (0..s.len()).find(|&i| self.mb_wc(&s[i..]).0 <= 0)?;
        Some((valid, false))
    }

    /// Reads the character at the start of `s`: its number of bytes, and its number in Unicode. Without one the first is
    /// `MY_CS_ILSEQ`, `MY_CS_TOOSMALL` or less if bytes are missing, or -n for a character of n bytes that Unicode does not have.
    #[inline(always)]
    pub fn mb_wc(&self, s: &[u8]) -> (i32, u32) {
        match self.cset {
            CharsetHandler::Utf8mb4 => Utf8mb4.mb_wc(s),
            CharsetHandler::Utf8mb3 => Utf8mb3.mb_wc(s),
            CharsetHandler::Latin1 | CharsetHandler::Bit8 | CharsetHandler::Ascii | CharsetHandler::Tis620 => {
                my_mb_wc_8bit(self, s)
            }
            CharsetHandler::Binary => my_mb_wc_bin(s),
            CharsetHandler::Filename => my_mb_wc_filename(s),
            CharsetHandler::Ucs2 | CharsetHandler::Utf16 | CharsetHandler::Utf16le | CharsetHandler::Utf32 => {
                mb_wc_wide(self.cset, s)
            }
            CharsetHandler::Gb18030 | CharsetHandler::Gb18030Uca => my_mb_wc_gb18030(self.mb(), s),
            _ => mb_wc_cjk(self.cset, self.mb(), s),
        }
    }

    /// Writes a character of Unicode to the start of `s`: its number of bytes, or `MY_CS_ILUNI` if this character set does not
    /// have it, or `MY_CS_TOOSMALL` or less if there is no room.
    #[inline(always)]
    pub fn wc_mb(&self, wc: u32, s: &mut [u8]) -> i32 {
        match self.cset {
            CharsetHandler::Utf8mb4 => my_wc_mb_utf8(Utf8mb4, wc, s),
            CharsetHandler::Utf8mb3 => my_wc_mb_utf8(Utf8mb3, wc, s),
            CharsetHandler::Latin1 | CharsetHandler::Bit8 | CharsetHandler::Ascii => my_wc_mb_8bit(self, wc, s),
            CharsetHandler::Binary => my_wc_mb_bin(wc, s),
            CharsetHandler::Filename => my_wc_mb_filename(wc, s),
            CharsetHandler::Ucs2 | CharsetHandler::Utf16 | CharsetHandler::Utf16le | CharsetHandler::Utf32 => {
                wc_mb_wide(self.cset, wc, s)
            }
            // MySQL looks at the lowest 16 bits only.
            CharsetHandler::Tis620 => my_wc_mb_8bit(self, if wc.trailing_zeros() >= 16 { wc } else { wc & 0xFFFF }, s),
            CharsetHandler::Gb18030 | CharsetHandler::Gb18030Uca => my_wc_mb_gb18030(self.mb(), wc, s),
            _ => wc_mb_cjk(self.cset, self.mb(), wc, s),
        }
    }

    /// `ctype` of the handler: the length as from `mb_wc`, and the `MY_CHAR_` bits of the character.
    pub fn mb_ctype(&self, s: &[u8]) -> (i32, u8) {
        if self.mbmaxlen == 1 {
            return match s.first() {
                None => (MY_CS_TOOSMALL, 0),
                Some(&c) => (1, self.ctype(c)),
            };
        }
        my_mb_ctype_mb(AnyMbWc(self), s)
    }

    fn casefold(&self, s: &mut Vec<u8>, upper: bool, up_to_zero: bool) {
        let multiply = if upper {
            self.caseup_multiply
        } else {
            self.casedn_multiply
        };
        let info = self.caseinfo;
        let letter = |wc: u32| match (info, upper) {
            (None, _) => wc,
            (Some(info), true) => my_toupper_unicode(info, wc),
            (Some(info), false) => my_tolower_unicode(info, wc),
        };
        match self.cset {
            CharsetHandler::Binary => {}
            CharsetHandler::Utf8mb4 if up_to_zero => casefold_str_utf8(Utf8mb4, s, letter),
            CharsetHandler::Utf8mb3 if up_to_zero => casefold_str_utf8(Utf8mb3, s, letter),
            CharsetHandler::Utf8mb4 => casefold_utf8(Utf8mb4, s, multiply, letter),
            CharsetHandler::Utf8mb3 => casefold_utf8(Utf8mb3, s, multiply, letter),
            _ if self.is_wide() => casefold_wide(self.cset, s, up_to_zero, letter),
            _ if self.mbmaxlen == 1 => {
                let map = if upper { self.to_upper } else { self.to_lower };
                let map = map.expect("letters of an 8-bit character set");
                if up_to_zero {
                    s.truncate(s.iter().position(|&c| c == 0).unwrap_or(s.len()));
                }
                s.iter_mut().for_each(|c| *c = map[*c as usize]);
            }
            CharsetHandler::Gb18030Uca if !up_to_zero => casefold_gb18030_uca(self, s, upper),
            _ => {
                let map = if upper { self.to_upper } else { self.to_lower };
                let map = map.expect("letters of the single bytes");
                match is_gb18030(self.cset) {
                    true => casefold_gb18030(self, s, map, upper, up_to_zero),
                    false => casefold_cjk(self, s, map, upper, up_to_zero),
                }
            }
        }
    }

    /// Changes `s` to upper case. As in MySQL a string that is not well formed ends before the first wrong byte.
    pub fn caseup(&self, s: &mut Vec<u8>) {
        self.casefold(s, true, false)
    }

    /// Changes `s` to lower case, as `caseup`.
    pub fn casedn(&self, s: &mut Vec<u8>) {
        self.casefold(s, false, false)
    }

    /// `caseup` of a name, which also ends before the first zero.
    pub fn caseup_str(&self, s: &mut Vec<u8>) {
        self.casefold(s, true, true)
    }

    /// `casedn` of a name, which also ends before the first zero.
    pub fn casedn_str(&self, s: &mut Vec<u8>) {
        self.casefold(s, false, true)
    }

    /// Fills `s` with a character.
    pub fn fill(&self, s: &mut [u8], fill: u32) {
        if self.is_wide() {
            return self.fill_wide(s, fill);
        }
        s.fill(fill as u8);
    }

    /// `longlong10_to_str`: appends the digits of a number. With `unsigned_flag` the bits of `val` are a `u64`.
    pub fn longlong10_to_str(&self, val: i64, unsigned_flag: bool, to: &mut Vec<u8>) {
        let mut buf = [0; 24];
        let len = longlong10_to_str(val, &mut buf, unsigned_flag);
        if self.is_wide() {
            let at = to.len();
            to.resize(at + len * self.mbminlen as usize, 0);
            for (to, &digit) in to[at..].chunks_mut(self.mbminlen as usize).zip(&buf[..len]) {
                wc_mb_wide(self.cset, digit.into(), to);
            }
            return;
        }
        to.extend_from_slice(&buf[..len]);
    }

    /// Reads an integer of 32 bits in a base up to 36, blanks and a sign before it.
    pub fn strntol(&self, s: &[u8], base: u32) -> StrNum<i64> {
        if self.is_wide() {
            return self.signed_wide(s, base, i32::MAX as u64);
        }
        my_strntol_8bit(self, s, base)
    }

    pub fn strntoul(&self, s: &[u8], base: u32) -> StrNum<u64> {
        if self.is_wide() {
            return self.unsigned_wide(s, base, u32::MAX.into());
        }
        my_strntoul_8bit(self, s, base)
    }

    pub fn strntoll(&self, s: &[u8], base: u32) -> StrNum<i64> {
        if self.is_wide() {
            return self.signed_wide(s, base, i64::MAX as u64);
        }
        my_strntoll_8bit(self, s, base)
    }

    pub fn strntoull(&self, s: &[u8], base: u32) -> StrNum<u64> {
        if self.is_wide() {
            return self.unsigned_wide(s, base, u64::MAX);
        }
        my_strntoull_8bit(self, s, base)
    }

    pub fn strntod(&self, s: &[u8]) -> StrNum<f64> {
        if self.is_wide() {
            return self.number_of_wide(s, my_strntod_8bit);
        }
        my_strntod_8bit(s)
    }

    pub fn strtoll10(&self, s: &[u8]) -> Strtoll10 {
        if self.is_wide() {
            return self.strtoll10_wide(s);
        }
        my_strtoll10(s)
    }

    /// Reads a decimal number with point and exponent and rounds it to an integer.
    pub fn strntoull10rnd(&self, s: &[u8], unsigned_flag: bool) -> StrNum<u64> {
        if self.is_wide() {
            return self.number_of_wide(s, |s| my_strntoull10rnd_8bit(s, unsigned_flag));
        }
        my_strntoull10rnd_8bit(s, unsigned_flag)
    }

    /// The length of the blanks at the start, or of a point with zeros behind it.
    pub fn scan(&self, s: &[u8], sq: Sequence) -> usize {
        if self.is_wide() {
            return self.scan_wide(s, sq);
        }
        my_scan_8bit(self, s, sq)
    }
}

/// The collation.
impl CharsetInfo {
    /// Compares two strings, spaces at the end included: less than 0, 0, more than 0. With `t_is_prefix` only as much of `s` as `t` has
    /// weights counts.
    #[inline]
    pub fn strnncoll(&self, s: &[u8], t: &[u8], t_is_prefix: bool) -> i32 {
        use CollationHandler as C;
        match self.coll {
            C::Uca900 => with_mb_wc!(self, m => my_strnncoll_uca_900(m, self, s, t, t_is_prefix)),
            C::Binary | C::Bit8Bin | C::MbBin | C::Utf8mb4Bin | C::Utf8mb3Bin | C::Utf8mb40900Bin => {
                my_strnncoll_mb_bin(s, t, t_is_prefix)
            }
            C::Bit8SimpleCi | C::UjisCi | C::EucjpmsCi | C::EuckrCi | C::Gb2312Ci => {
                my_strnncoll_simple(self.sort_order(), s, t, t_is_prefix)
            }
            C::Utf8mb4GeneralCi => my_strnncoll_utf8(Utf8mb4, self, s, t, t_is_prefix),
            C::Utf8mb3GeneralCi | C::Filename => my_strnncoll_utf8(Utf8mb3, self, s, t, t_is_prefix),
            C::AnyUca | C::Ucs2Uca | C::Utf16Uca | C::Utf32Uca | C::Gb18030Uca => {
                with_mb_wc!(self, m => my_strnncoll_any_uca(m, self, s, t, t_is_prefix))
            }
            C::German2Ci => my_strnncoll_latin1_de(self, s, t, t_is_prefix),
            C::Ucs2GeneralCi | C::Utf16GeneralCi | C::Utf32GeneralCi => {
                self.strnncoll_wide(s, t, t_is_prefix, false, false)
            }
            C::Ucs2Bin | C::Utf16Bin | C::Utf32Bin => self.strnncoll_wide(s, t, t_is_prefix, false, true),
            C::GbkCi | C::Big5ChineseCi | C::SjisCi | C::Cp932Ci => my_strnncoll_cjk(self, s, t, t_is_prefix),
            C::Gb18030Ci => my_strnncoll_gb18030(self, s, t, t_is_prefix),
            C::Tis620Ci => my_strnncoll_tis620(self, s, t, t_is_prefix),
            C::Latin2CzechCi | C::CzechCi => my_strnncoll_czech(self, s, t, t_is_prefix),
        }
    }

    /// Compares two strings by the rules of the collation: with PAD SPACE as if spaces followed them without end.
    #[inline]
    pub fn strnncollsp(&self, s: &[u8], t: &[u8]) -> i32 {
        use CollationHandler as C;
        match self.coll {
            C::Uca900 | C::Binary | C::Utf8mb40900Bin => self.strnncoll(s, t, false),
            C::Bit8Bin | C::MbBin | C::Utf8mb4Bin | C::Utf8mb3Bin => my_strnncollsp_mb_bin(s, t),
            C::Bit8SimpleCi | C::UjisCi | C::EucjpmsCi | C::EuckrCi | C::Gb2312Ci => {
                my_strnncollsp_simple(self.sort_order(), s, t)
            }
            C::Utf8mb4GeneralCi => my_strnncollsp_utf8(Utf8mb4, self, s, t),
            C::Utf8mb3GeneralCi | C::Filename => my_strnncollsp_utf8(Utf8mb3, self, s, t),
            C::AnyUca | C::Ucs2Uca | C::Utf16Uca | C::Utf32Uca | C::Gb18030Uca => {
                with_mb_wc!(self, m => my_strnncollsp_any_uca(m, self, s, t))
            }
            C::German2Ci => my_strnncollsp_latin1_de(self, s, t),
            C::Ucs2GeneralCi | C::Utf16GeneralCi | C::Utf32GeneralCi => self.strnncoll_wide(s, t, false, true, false),
            C::Ucs2Bin | C::Utf16Bin | C::Utf32Bin => self.strnncoll_wide(s, t, false, true, true),
            C::GbkCi | C::Big5ChineseCi | C::SjisCi | C::Cp932Ci => my_strnncollsp_cjk(self, s, t),
            C::Gb18030Ci => my_strnncollsp_gb18030(self, s, t),
            C::Tis620Ci => my_strnncollsp_tis620(self, s, t),
            C::Latin2CzechCi | C::CzechCi => my_strnncollsp_czech(self, s, t),
        }
    }

    /// Writes the weights of `src` to `dst`, so that these compare byte by byte as the strings do; returns their length. `nweights` is
    /// the number of characters of the type, CHAR(nweights): with PAD SPACE a shorter string is filled up to it, with
    /// `MY_STRXFRM_PAD_TO_MAXLEN` in `flags` all of `dst` is. A longer string must not be given.
    pub fn strnxfrm(&self, dst: &mut [u8], nweights: u32, src: &[u8], flags: u32) -> usize {
        use CollationHandler as C;
        match self.coll {
            C::Uca900 => with_mb_wc!(self, m => my_strnxfrm_uca_900(m, self, dst, src, flags)),
            C::Binary => {
                let len = src.len().min(dst.len()).min(nweights as usize);
                dst[..len].copy_from_slice(&src[..len]);
                my_strxfrm_pad(self, dst, len, 0, flags)
            }
            C::Bit8Bin => {
                let len = src.len().min(dst.len()).min(nweights as usize);
                dst[..len].copy_from_slice(&src[..len]);
                my_strxfrm_pad(self, dst, len, nweights - len as u32, flags)
            }
            C::Bit8SimpleCi => my_strnxfrm_simple(self, dst, nweights, src, flags),
            C::Utf8mb4GeneralCi | C::Utf8mb3GeneralCi | C::Utf8mb3Bin | C::Filename => {
                with_mb_wc!(self, m => my_strnxfrm_unicode(m, self, dst, nweights, src, flags))
            }
            C::Utf8mb4Bin => my_strnxfrm_unicode_full_bin(Utf8mb4, dst, nweights, src, flags),
            C::Utf8mb40900Bin => my_strnxfrm_utf8mb4_0900_bin(dst, src, flags),
            C::MbBin | C::UjisCi | C::EucjpmsCi | C::EuckrCi | C::Gb2312Ci | C::SjisCi | C::Cp932Ci => {
                my_strnxfrm_mb(self, dst, nweights, src, flags)
            }
            C::AnyUca | C::Ucs2Uca | C::Utf16Uca | C::Utf32Uca | C::Gb18030Uca => {
                with_mb_wc!(self, m => my_strnxfrm_any_uca(m, self, dst, nweights, src, flags))
            }
            C::German2Ci => my_strnxfrm_latin1_de(self, dst, nweights, src, flags),
            C::Ucs2GeneralCi | C::Utf16GeneralCi | C::Utf32GeneralCi | C::Ucs2Bin => {
                my_strnxfrm_unicode(AnyMbWc(self), self, dst, nweights, src, flags)
            }
            C::Utf16Bin | C::Utf32Bin => my_strnxfrm_unicode_full_bin(AnyMbWc(self), dst, nweights, src, flags),
            C::GbkCi | C::Big5ChineseCi => my_strnxfrm_cjk(self, dst, nweights, src, flags),
            C::Gb18030Ci => my_strnxfrm_gb18030(self, dst, nweights, src, flags),
            C::Tis620Ci => my_strnxfrm_tis620(self, dst, nweights, src, flags),
            C::Latin2CzechCi | C::CzechCi => my_strnxfrm_czech(self, dst, src, flags),
        }
    }

    /// Appends the same bytes to `out` for strings that the collation takes for equal, however many characters they have: their
    /// weights without the spaces at the end. In `big5_chinese_ci` others have the same weights, too.
    pub fn append_weights(&self, src: &[u8], out: &mut Vec<u8>) {
        let pads = self.pad_attribute == Pad::PadSpace;
        let src = if pads { &src[..self.lengthsp(src)] } else { src };
        let start = out.len();
        out.resize(start + self.strnxfrmlen(src.len().max(1) * self.mbmaxlen as usize), 0);
        // Only where spaces count is the key filled up to that many weights. One character can have two in German.
        let nweights = match self.coll {
            CollationHandler::German2Ci => 2 * src.len(),
            _ if pads => self.numchars(src),
            _ => src.len(),
        };
        let length = self.strnxfrm(&mut out[start..], nweights as u32, src, 0);
        out.truncate(start + length);
        if pads && !matches!(self.coll, CollationHandler::Latin2CzechCi | CollationHandler::CzechCi) {
            // Characters can weigh as much as a space, or nothing.
            let mut space = [0; 8];
            let length = self.strnxfrm(&mut space, 1, &[], 0);
            while length > 0 && out[start..].ends_with(&space[..length]) {
                out.truncate(out.len() - length);
            }
        }
    }

    /// The same, with other bytes for strings that are not equal.
    pub fn append_distinct_key(&self, src: &[u8], out: &mut Vec<u8>) {
        self.append_weights(src, out);
        if self.coll == CollationHandler::Big5ChineseCi {
            let mut rest = src;
            while !rest.is_empty() {
                let len = self.ismbchar(rest);
                out.extend(&rest[..len]);
                rest = &rest[len.max(1)..];
            }
        }
    }

    /// The most bytes that `strnxfrm` can write for a string of `len` bytes, `len` being a whole number of times `mbmaxlen`.
    pub fn strnxfrmlen(&self, len: usize) -> usize {
        use CollationHandler as C;
        match self.coll {
            C::Uca900 => my_strnxfrmlen_uca_900(self, len),
            C::Utf8mb4GeneralCi => len.div_ceil(4) * 2,
            C::Utf8mb3GeneralCi | C::Utf8mb3Bin | C::Filename => len.div_ceil(3) * 2,
            C::Utf8mb4Bin | C::Utf16Bin | C::Utf32Bin => (len + 3) / self.mbmaxlen as usize * 3,
            C::Utf32GeneralCi => len / 2,
            C::Latin2CzechCi => len * 4 + 4,
            _ => len * self.strxfrm_multiply.max(1) as usize,
        }
    }

    /// The smallest and the largest string that `LIKE ptr` can match, written to `min_str` and `max_str`, which are of the same
    /// length and are filled up. Returns the lengths that count, or `None` if no range can be told.
    pub fn like_range(
        &self,
        ptr: &[u8],
        escape: u8,
        w_one: u8,
        w_many: u8,
        min_str: &mut [u8],
        max_str: &mut [u8],
    ) -> Option<(usize, usize)> {
        let wildcards = (escape, w_one, w_many);
        match self.coll {
            _ if self.is_wide() => my_like_range_generic(self, ptr, wildcards, min_str, max_str),
            CollationHandler::Latin2CzechCi | CollationHandler::CzechCi => {
                my_like_range_czech(self, ptr, wildcards, min_str, max_str)
            }
            _ if self.mbmaxlen == 1 => my_like_range_simple(self, ptr, wildcards, min_str, max_str),
            _ => my_like_range_mb(self, ptr, wildcards, min_str, max_str),
        }
    }

    /// `LIKE`: 0 if `str` matches the pattern, -1 if it does not and no longer start of the pattern could, 1 otherwise. A wildcard is
    /// -1 where there is none.
    pub fn wildcmp(&self, str: &[u8], wildstr: &[u8], escape: i32, w_one: i32, w_many: i32) -> i32 {
        use CollationHandler as C;
        let wildcards = (escape, w_one, w_many);
        let wide = (escape as u32, w_one as u32, w_many as u32);
        match self.coll {
            C::Binary | C::Bit8Bin | C::Latin2CzechCi => my_wildcmp_8bit(|c| c, true, str, wildstr, wildcards, 1),
            C::Bit8SimpleCi | C::German2Ci | C::Tis620Ci | C::CzechCi => {
                let map = self.sort_order();
                my_wildcmp_8bit(|c| map[c as usize], false, str, wildstr, wildcards, 1)
            }
            C::MbBin | C::Utf8mb4Bin | C::Utf8mb3Bin | C::Utf8mb40900Bin => {
                my_wildcmp_mb(self, |c| c, str, wildstr, wildcards, 1)
            }
            C::UjisCi
            | C::EucjpmsCi
            | C::EuckrCi
            | C::Gb2312Ci
            | C::SjisCi
            | C::Cp932Ci
            | C::GbkCi
            | C::Big5ChineseCi => {
                let map = self.sort_order();
                my_wildcmp_mb(self, |c| map[c as usize], str, wildstr, wildcards, 1)
            }
            C::Ucs2Bin | C::Utf16Bin | C::Utf32Bin => {
                my_wildcmp_unicode(AnyMbWc(self), |a, b| a == b, str, wildstr, wide, 1)
            }
            C::Ucs2GeneralCi
            | C::Utf16GeneralCi
            | C::Utf32GeneralCi
            | C::Utf8mb4GeneralCi
            | C::Utf8mb3GeneralCi
            | C::Filename => {
                let info = self.caseinfo();
                let equal = |a, b| my_tosort_unicode(info, a, self.state) == my_tosort_unicode(info, b, self.state);
                with_mb_wc!(self, m => my_wildcmp_unicode(m, equal, str, wildstr, wide, 1))
            }
            C::Uca900 | C::AnyUca | C::Ucs2Uca | C::Utf16Uca | C::Utf32Uca | C::Gb18030Uca => {
                let equal = |a, b| my_uca_equal(self, a, b);
                with_mb_wc!(self, m => my_wildcmp_unicode(m, equal, str, wildstr, wide, 1))
            }
            C::Gb18030Ci => my_wildcmp_gb18030(self, str, wildstr, wildcards, 1),
        }
    }

    /// Compares two names, each up to its first zero if there is one. Whether letters differ in case only is decided by the
    /// character set, except in the `_bin` collations.
    pub fn strcasecmp(&self, s: &[u8], t: &[u8]) -> i32 {
        use CollationHandler as C;
        let ascii = crate::my_charset_utf8mb4_general_ci.caseinfo();
        match self.coll {
            C::Binary | C::Bit8Bin | C::MbBin | C::Utf8mb4Bin | C::Utf8mb3Bin | C::Utf8mb40900Bin => {
                my_strcasecmp_bin(s, t)
            }
            C::Utf8mb4GeneralCi => my_strcasecmp_unicode(Utf8mb4, ascii, self.caseinfo(), s, t),
            C::Utf8mb3GeneralCi | C::Filename => my_strcasecmp_unicode(Utf8mb3, ascii, self.caseinfo(), s, t),
            C::AnyUca | C::Uca900 => {
                with_mb_wc!(self, m => my_strcasecmp_unicode(m, self.caseinfo(), self.caseinfo(), s, t))
            }
            _ if self.is_wide() => my_strcasecmp_unicode(AnyMbWc(self), ascii, self.caseinfo.unwrap_or(ascii), s, t),
            _ if self.mbmaxlen == 1 || matches!(self.coll, C::SjisCi | C::Cp932Ci) => {
                my_strcasecmp_8bit(self.to_upper.expect("letters"), s, t)
            }
            C::Gb18030Ci => my_strcasecmp_gb18030(self, s, t),
            C::Gb18030Uca => my_strcasecmp_unicode(AnyMbWc(self), self.caseinfo(), self.caseinfo(), s, t),
            _ => my_strcasecmp_mb(self, s, t),
        }
    }

    /// `strstr`, called instr: the first place of `s` in `b`.
    pub fn strstr(&self, b: &[u8], s: &[u8]) -> Option<MatchT> {
        use CollationHandler as C;
        match self.coll {
            C::Binary | C::Bit8Bin => my_instr_8bit(|c| c, b, s),
            C::Bit8SimpleCi | C::German2Ci | C::Tis620Ci | C::Latin2CzechCi | C::CzechCi => {
                let map = self.sort_order();
                my_instr_8bit(|c| map[c as usize], b, s)
            }
            _ => my_instr_mb(self, b, s),
        }
    }

    /// Adds a string to the hash `nr1`; equal strings give equal numbers. `nr2` is what the hash has to remember between two calls.
    /// Partitioning by KEY depends on these numbers: they are those of MySQL.
    #[inline]
    pub fn hash_sort(&self, key: &[u8], nr1: &mut u64, nr2: &mut u64) {
        use CollationHandler as C;
        match self.coll {
            C::Uca900 => with_mb_wc!(self, m => my_hash_sort_uca_900(m, self, key, nr1)),
            C::Binary => my_hash_sort_bin(key, nr1, nr2),
            C::Bit8Bin | C::MbBin | C::Utf8mb4Bin | C::Utf8mb3Bin | C::Utf8mb40900Bin => {
                my_hash_sort_mb_bin(key, nr1, nr2)
            }
            C::Bit8SimpleCi
            | C::UjisCi
            | C::EucjpmsCi
            | C::EuckrCi
            | C::Gb2312Ci
            | C::SjisCi
            | C::Cp932Ci
            | C::GbkCi
            | C::Big5ChineseCi
            | C::Tis620Ci
            | C::Latin2CzechCi
            | C::CzechCi => my_hash_sort_simple(self.sort_order(), key, nr1, nr2),
            C::Utf8mb4GeneralCi => my_hash_sort_utf8(Utf8mb4, self, key, nr1, nr2),
            C::Utf8mb3GeneralCi | C::Filename => my_hash_sort_utf8(Utf8mb3, self, key, nr1, nr2),
            C::AnyUca | C::Ucs2Uca | C::Utf16Uca | C::Utf32Uca | C::Gb18030Uca => {
                with_mb_wc!(self, m => my_hash_sort_any_uca(m, self, key, nr1, nr2))
            }
            C::German2Ci => my_hash_sort_latin1_de(self, key, nr1, nr2),
            C::Ucs2GeneralCi | C::Utf16GeneralCi | C::Utf32GeneralCi | C::Utf32Bin => {
                self.hash_sort_wide(key, nr1, nr2)
            }
            C::Ucs2Bin | C::Utf16Bin => my_hash_sort_bin(&key[..self.lengthsp_wide(key)], nr1, nr2),
            C::Gb18030Ci => my_hash_sort_gb18030(self, key, nr1, nr2),
        }
    }

    /// Whether the optimizer may put a constant in the place of a column that is equal to it.
    pub fn propagate(&self) -> bool {
        use CollationHandler as C;
        match self.coll {
            C::Uca900 => self.uca().contractions.is_none(),
            C::Utf8mb4GeneralCi | C::Utf8mb3GeneralCi | C::Filename | C::AnyUca | C::Ucs2Uca | C::Utf16Uca => false,
            C::Utf32Uca | C::Gb18030Uca | C::German2Ci => false,
            _ => true,
        }
    }
}

/// Copies `from` to `to` in another character set; returns the number of bytes and of characters that had to become '?'. It ends
/// where `to` is full: `from.len() * to_cs.mbmaxlen` is always enough.
pub fn my_convert(to: &mut [u8], to_cs: &CharsetInfo, from: &[u8], from_cs: &CharsetInfo) -> (usize, u32) {
    let mut copied = 0;
    if (to_cs.state | from_cs.state) & MY_CS_NONASCII == 0 {
        let length = to.len().min(from.len());
        copied = from[..length].iter().position(|&c| c >= 0x80).unwrap_or(length);
        to[..copied].copy_from_slice(&from[..copied]);
        if copied == length {
            return (copied, 0);
        }
    }
    let (length, errors) = my_convert_internal(&mut to[copied..], to_cs, &from[copied..], from_cs);
    (copied + length, errors)
}

fn my_convert_internal(to: &mut [u8], to_cs: &CharsetInfo, from: &[u8], from_cs: &CharsetInfo) -> (usize, u32) {
    let (mut f, mut t, mut errors) = (0, 0, 0);
    loop {
        let (len, mut wc) = from_cs.mb_wc(&from[f..]);
        if len > 0 {
            f += len as usize;
        } else if len > MY_CS_TOOSMALL {
            // A wrong byte, or a character that Unicode does not have.
            errors += 1;
            f += len.unsigned_abs().max(1) as usize;
            wc = b'?' as u32;
        } else {
            return (t, errors);
        }
        let mut len = to_cs.wc_mb(wc, &mut to[t..]);
        if len == MY_CS_ILUNI && wc != b'?' as u32 {
            errors += 1;
            len = to_cs.wc_mb(b'?' as u32, &mut to[t..]);
        }
        if len <= 0 {
            return (t, errors);
        }
        t += len as usize;
    }
}

/// `my_convert` into a vector, behind what it holds; returns the number of errors.
pub fn copy_and_convert(to: &mut Vec<u8>, to_cs: &CharsetInfo, from: &[u8], from_cs: &CharsetInfo) -> u32 {
    let start = to.len();
    to.resize(start + from.len() * to_cs.mbmaxlen as usize, 0);
    let (length, errors) = my_convert(&mut to[start..], to_cs, from, from_cs);
    to.truncate(start + length);
    errors
}

/// `my_string_repertoire`: whether a string has characters beyond ASCII.
pub fn my_string_repertoire(cs: &CharsetInfo, s: &[u8]) -> u32 {
    let ascii = if cs.mbminlen == 1 {
        s.is_ascii()
    } else {
        let mut pos = 0;
        loop {
            match cs.mb_wc(&s[pos..]) {
                (len, _) if len <= 0 => break true,
                (_, wc) if wc > 0x7F => break false,
                (len, _) => pos += len as usize,
            }
        }
    };
    if ascii {
        MY_REPERTOIRE_ASCII
    } else {
        MY_REPERTOIRE_UNICODE30
    }
}

/// `my_charset_repertoire`
pub fn my_charset_repertoire(cs: &CharsetInfo) -> u32 {
    if cs.state & MY_CS_PUREASCII != 0 {
        MY_REPERTOIRE_ASCII
    } else {
        MY_REPERTOIRE_UNICODE30
    }
}

/// Whether `LIKE` with this pattern can be answered from an index on a prefix: '%' stands only at the end, or nowhere. Gives the
/// number of characters before it too, and whether it is there.
pub fn my_is_prefixidx_cand(cs: &CharsetInfo, wildstr: &[u8], escape: i32, w_many: i32) -> (bool, usize, bool) {
    let (mut pos, mut prefix_len) = (0, 0);
    let mut many = false;
    while pos < wildstr.len() {
        let (res, mut wc) = cs.mb_wc(&wildstr[pos..]);
        if res <= 0 {
            return (res != MY_CS_ILSEQ, prefix_len, many);
        }
        if many && wc != w_many as u32 {
            return (false, prefix_len, many);
        }
        pos += res as usize;
        if many || wc == w_many as u32 {
            many = true;
            continue;
        }
        if wc == escape as u32 {
            let res;
            (res, wc) = cs.mb_wc(&wildstr[pos..]);
            let _ = wc;
            if res == MY_CS_ILSEQ {
                return (false, prefix_len, false);
            }
            prefix_len += 1;
            if res < 0 {
                return (true, prefix_len, false);
            }
            pos += res as usize;
            continue;
        }
        prefix_len += 1;
    }
    (true, prefix_len, many)
}
