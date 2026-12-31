// Copyright (c) 2000, 2026, Oracle and/or its affiliates.

//! Buffers for values on their way: what MySQL has `String tmp_value` members and buffers on the stack for.

use std::cell::RefCell;
use std::ops::{Deref, DerefMut};
use strings::SqlString;

/// An empty string whose memory was another value's before, and will be the next one's: evaluating a row allocates nothing.
pub struct Buf(SqlString);

/// More than this is given back to the system, as is more memory than this in one buffer.
const KEPT: usize = 32;
const KEPT_BYTES: usize = 64 << 10;

thread_local! {
    static FREE: RefCell<Vec<SqlString>> = const { RefCell::new(Vec::new()) };
}

impl Buf {
    #[inline]
    pub fn new() -> Buf {
        Buf(FREE.with_borrow_mut(Vec::pop).unwrap_or_default())
    }

    /// The string for good.
    pub fn take(mut self) -> SqlString {
        std::mem::take(&mut self.0)
    }
}

impl Default for Buf {
    fn default() -> Buf {
        Buf::new()
    }
}

impl Drop for Buf {
    #[inline]
    fn drop(&mut self) {
        if !(1..=KEPT_BYTES).contains(&self.0.clear().capacity()) {
            return;
        }
        let string = std::mem::take(&mut self.0);
        // At the end of the thread the list may be gone already.
        let _ = FREE.try_with(|free| {
            let mut free = free.borrow_mut();
            if free.len() < KEPT {
                free.push(string);
            }
        });
    }
}

impl Deref for Buf {
    type Target = SqlString;
    #[inline]
    fn deref(&self) -> &SqlString {
        &self.0
    }
}

impl DerefMut for Buf {
    #[inline]
    fn deref_mut(&mut self) -> &mut SqlString {
        &mut self.0
    }
}
