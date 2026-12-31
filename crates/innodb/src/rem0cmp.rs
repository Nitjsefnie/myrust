// Copyright (c) 1994, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/rem/rem0cmp.cc.
//! Comparing keys. Collations are the server's: it hands them in once as a [`Charsets`].

use std::cmp::Ordering;
use std::sync::OnceLock;

/// What InnoDB asks of character sets. `coll` is MySQL's number of a collation.
pub trait Charsets: Send + Sync {
    /// Shortest and longest character in bytes: `innobase_get_cset_width`
    fn cset_width(&self, coll: u32) -> (u8, u8);
    /// Compares two values with trailing spaces as the collation wants: `strnncollsp`
    fn compare(&self, coll: u32, a: &[u8], b: &[u8]) -> Ordering;
    /// Bytes of the first `n_chars` characters of `s`, at most `prefix_len`: `innobase_get_at_most_n_mbchars`
    fn at_most_n_mbchars(&self, coll: u32, n_chars: usize, prefix_len: usize, s: &[u8]) -> usize;
}

/// Used until the server hands in its own: every character set is one byte wide and compared as bytes.
struct BinaryOnly;

impl Charsets for BinaryOnly {
    fn cset_width(&self, _: u32) -> (u8, u8) {
        (1, 1)
    }
    fn compare(&self, _: u32, a: &[u8], b: &[u8]) -> Ordering {
        a.cmp(b)
    }
    fn at_most_n_mbchars(&self, _: u32, _: usize, prefix_len: usize, s: &[u8]) -> usize {
        prefix_len.min(s.len())
    }
}

static CHARSETS: OnceLock<Box<dyn Charsets>> = OnceLock::new();

/// Set once, before the first table is built. False if it was set already.
pub fn charsets_init(c: Box<dyn Charsets>) -> bool {
    CHARSETS.set(c).is_ok()
}

#[inline]
pub fn charsets() -> &'static dyn Charsets {
    match CHARSETS.get() {
        Some(c) => &**c,
        None => &BinaryOnly,
    }
}
