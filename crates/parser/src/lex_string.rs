// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, include/lex_string.h.

//! `LexString`: the bytes of a name or a literal, owned.

use std::ops::Deref;

/// How many bytes fit without an allocation.
const INLINE: usize = 22;

/// `LEX_STRING` and `LEX_CSTRING`. Up to 22 bytes lie in the value itself, so that a usual name costs no allocation.
#[derive(Clone)]
pub struct LexString(Repr);

#[derive(Clone)]
enum Repr {
    Inline(u8, [u8; INLINE]),
    Heap(Box<[u8]>),
}

impl LexString {
    pub fn new(s: &[u8]) -> LexString {
        if s.len() <= INLINE {
            let mut bytes = [0; INLINE];
            bytes[..s.len()].copy_from_slice(s);
            LexString(Repr::Inline(s.len() as u8, bytes))
        } else {
            LexString(Repr::Heap(s.into()))
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        match &self.0 {
            Repr::Inline(len, bytes) => &bytes[..*len as usize],
            Repr::Heap(bytes) => bytes,
        }
    }
}

impl Default for LexString {
    fn default() -> Self {
        LexString(Repr::Inline(0, [0; INLINE]))
    }
}

impl Deref for LexString {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl From<&[u8]> for LexString {
    fn from(s: &[u8]) -> Self {
        LexString::new(s)
    }
}

impl From<&str> for LexString {
    fn from(s: &str) -> Self {
        LexString::new(s.as_bytes())
    }
}

impl From<Vec<u8>> for LexString {
    fn from(s: Vec<u8>) -> Self {
        if s.len() <= INLINE {
            LexString::new(&s)
        } else {
            LexString(Repr::Heap(s.into()))
        }
    }
}

impl PartialEq for LexString {
    fn eq(&self, other: &LexString) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl Eq for LexString {}

impl std::fmt::Debug for LexString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", String::from_utf8_lossy(self))
    }
}
