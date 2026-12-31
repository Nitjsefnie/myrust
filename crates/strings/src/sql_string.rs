// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, include/sql_string.h and sql-common/sql_string.cc.

//! `String` of the server: bytes and a collation.

use mysys::dtoa::{DECIMAL_NOT_SPECIFIED, FLOATING_POINT_BUFFER, GcvtArg, my_fcvt, my_gcvt};

use crate::charset_info::{CharsetInfo, my_charset_same};
use crate::charset_list::{my_charset_bin, my_charset_latin1};
use crate::ctype::copy_and_convert;

/// The width for a double without a fixed number of decimals: DBL_DIG + 7.
const MAX_DOUBLE_STR_LENGTH: usize = 22;

/// Whether text must be changed to go from one character set to another. If not, but the number is not 0, it came from
/// `binary` and has that many bytes too many for whole characters: zeros go before it (`SqlString::copy_aligned`). `None` as `to_cs`
/// is "no conversion" (character_set_results is NULL).
pub fn needs_conversion(arg_length: usize, from_cs: &CharsetInfo, to_cs: Option<&CharsetInfo>) -> (bool, usize) {
    let Some(to_cs) = to_cs else {
        return (false, 0);
    };
    if to_cs == my_charset_bin || from_cs == to_cs || my_charset_same(from_cs, to_cs) {
        return (false, 0);
    }
    if from_cs == my_charset_bin {
        let offset = arg_length % to_cs.mbminlen as usize;
        return (offset != 0, offset);
    }
    (true, 0)
}

/// As `needs_conversion`, but bytes from `binary` that need not be whole characters are to be looked at too.
pub fn needs_conversion_on_storage(arg_length: usize, from_cs: &CharsetInfo, to_cs: &CharsetInfo) -> bool {
    needs_conversion(arg_length, from_cs, Some(to_cs)).0
        || (from_cs == my_charset_bin
            && to_cs != my_charset_bin
            && (to_cs.mbminlen != to_cs.mbmaxlen
                || to_cs.mbminlen > 2
                || !arg_length.is_multiple_of(to_cs.mbmaxlen as usize)))
}

/// Bytes that are owned, or static and only pointed at, and their collation. Its memory is kept when the value changes,
/// so that one can be used again and again as a buffer. The bytes need not be well formed. There is no `==`, because it could mean
/// the bytes (`stringcmp`) or the collation (`sortcmp`).
#[derive(Clone)]
pub struct SqlString {
    /// The value, unless `fixed` is set.
    buf: Vec<u8>,
    fixed: Option<&'static [u8]>,
    charset: &'static CharsetInfo,
}

impl Default for SqlString {
    fn default() -> SqlString {
        SqlString::new(my_charset_bin)
    }
}

impl SqlString {
    pub const fn new(charset: &'static CharsetInfo) -> SqlString {
        SqlString {
            buf: Vec::new(),
            fixed: None,
            charset,
        }
    }

    /// Points at static bytes; they are copied only when the string is changed.
    pub const fn from_static(s: &'static [u8], charset: &'static CharsetInfo) -> SqlString {
        SqlString {
            buf: Vec::new(),
            fixed: Some(s),
            charset,
        }
    }

    pub const fn from_vec(buf: Vec<u8>, charset: &'static CharsetInfo) -> SqlString {
        SqlString {
            buf,
            fixed: None,
            charset,
        }
    }

    /// A copy of `s`.
    pub fn from_bytes(s: &[u8], charset: &'static CharsetInfo) -> SqlString {
        SqlString::from_vec(s.to_vec(), charset)
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        match self.fixed {
            Some(s) => s,
            None => &self.buf,
        }
    }

    pub fn len(&self) -> usize {
        self.as_bytes().len()
    }

    pub fn is_empty(&self) -> bool {
        self.as_bytes().is_empty()
    }

    pub fn charset(&self) -> &'static CharsetInfo {
        self.charset
    }

    /// Changes the collation, not the bytes.
    pub fn set_charset(&mut self, charset: &'static CharsetInfo) {
        self.charset = charset;
    }

    /// The bytes as a vector to change; static ones are copied first.
    #[inline]
    pub fn as_mut_vec(&mut self) -> &mut Vec<u8> {
        if let Some(s) = self.fixed.take() {
            self.buf.clear();
            self.buf.extend_from_slice(s);
        }
        &mut self.buf
    }

    /// Empties the string and gives its memory to fill, without a copy of what it held.
    #[inline]
    pub fn clear(&mut self) -> &mut Vec<u8> {
        self.fixed = None;
        self.buf.clear();
        &mut self.buf
    }

    /// `String::copy`
    pub fn copy_from(&mut self, s: &[u8], charset: &'static CharsetInfo) {
        self.clear().extend_from_slice(s);
        self.charset = charset;
    }

    /// `String::copy` with conversion; returns the number of characters that had to become '?'.
    pub fn copy_converted(&mut self, s: &[u8], from_cs: &CharsetInfo, to_cs: &'static CharsetInfo) -> u32 {
        self.clear();
        self.charset = to_cs;
        self.append_converted(s, from_cs)
    }

    /// `String::append` with the character set of `s`; returns the number of characters that had to become '?'.
    pub fn append_converted(&mut self, s: &[u8], from_cs: &CharsetInfo) -> u32 {
        let to_cs = self.charset;
        let to = self.as_mut_vec();
        match needs_conversion(s.len(), from_cs, Some(to_cs)) {
            (false, _) => to.extend_from_slice(s),
            (true, 0) => return copy_and_convert(to, to_cs, s, from_cs),
            (true, offset) => {
                to.resize(to.len() + to_cs.mbminlen as usize - offset, 0);
                to.extend_from_slice(s);
            }
        }
        0
    }

    /// Appends ASCII in the character set of the string.
    pub fn append_ascii(&mut self, s: &[u8]) {
        if self.charset.mbminlen == 1 {
            self.append(s);
        } else {
            self.append_converted(s, my_charset_latin1);
        }
    }

    /// `String::set_or_copy_aligned`: bytes that become text of `cs`; zeros go before them if the first character is not whole.
    pub fn copy_aligned(&mut self, s: &[u8], cs: &'static CharsetInfo) {
        self.copy_converted(s, my_charset_bin, cs);
    }

    pub fn set_int(&mut self, num: i64, unsigned_flag: bool, cs: &'static CharsetInfo) {
        self.charset = cs;
        cs.longlong10_to_str(num, unsigned_flag, self.clear());
    }

    /// With `DECIMAL_NOT_SPECIFIED` or more as `decimals` as many digits as the number needs.
    pub fn set_real(&mut self, num: f64, decimals: u32, cs: &'static CharsetInfo) {
        let mut buf = [0; FLOATING_POINT_BUFFER];
        let (len, _) = if decimals >= DECIMAL_NOT_SPECIFIED as u32 {
            my_gcvt(num, GcvtArg::Double, MAX_DOUBLE_STR_LENGTH, &mut buf)
        } else {
            my_fcvt(num, decimals as i32, &mut buf)
        };
        self.copy_converted(&buf[..len], my_charset_latin1, cs);
    }

    pub fn needs_conversion(&self, to_cs: Option<&CharsetInfo>) -> bool {
        needs_conversion(self.len(), self.charset, to_cs).0
    }

    pub fn numchars(&self) -> usize {
        self.charset.numchars(self.as_bytes())
    }

    /// Where character number `i` behind the byte `offset` begins, counted from there.
    pub fn charpos(&self, i: usize, offset: usize) -> usize {
        if i == 0 {
            return 0;
        }
        self.charset.charpos(&self.as_bytes()[offset..], i)
    }

    pub fn is_ascii(&self) -> bool {
        self.is_empty() || (self.charset.mbminlen == 1 && self.as_bytes().is_ascii())
    }

    pub fn set_static(&mut self, s: &'static [u8], charset: &'static CharsetInfo) {
        self.fixed = Some(s);
        self.charset = charset;
    }

    pub fn append(&mut self, s: &[u8]) {
        self.as_mut_vec().extend_from_slice(s);
    }

    pub fn push(&mut self, c: u8) {
        self.as_mut_vec().push(c);
    }

    /// Cuts off what is behind `len` bytes.
    pub fn truncate(&mut self, len: usize) {
        match &mut self.fixed {
            Some(s) => *s = &s[..len.min(s.len())],
            None => self.buf.truncate(len),
        }
    }

    pub fn into_vec(mut self) -> Vec<u8> {
        std::mem::take(self.as_mut_vec())
    }
}

impl AsRef<[u8]> for SqlString {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl std::fmt::Debug for SqlString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "_{}\"{}\"", self.charset.csname, self.as_bytes().escape_ascii())
    }
}

/// Compares by a collation, as `CharsetInfo::strnncollsp`.
pub fn sortcmp(s: &SqlString, t: &SqlString, cs: &CharsetInfo) -> i32 {
    cs.strnncollsp(s.as_bytes(), t.as_bytes())
}

/// Compares byte by byte.
pub fn stringcmp(s: &SqlString, t: &SqlString) -> std::cmp::Ordering {
    s.as_bytes().cmp(t.as_bytes())
}
