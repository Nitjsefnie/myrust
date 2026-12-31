// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, include/sql_string.h and sql-common/sql_string.cc.

//! `String` of the server: bytes and a collation. Conversion, comparison and search are not ported yet.

use crate::charset_info::CharsetInfo;
use crate::charset_list::my_charset_bin;

/// Bytes that are owned, or static and only pointed at, and their collation. Its memory is kept when the value changes,
/// so that one can be used again and again as a buffer. The bytes need not be well formed.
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
