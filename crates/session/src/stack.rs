// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/check_stack.cc.

//! How much of its stack a session has used.

use crate::{GLOBAL, Reported, Thd};
use std::cell::Cell;
use std::hint::black_box;

/// `STACK_MIN_SIZE`
pub const STACK_MIN_SIZE: usize = 20000;

/// A level of an expression takes up to this many times the stack that it takes in MySQL. So the thread of a session is given as many times
/// `thread_stack`, and what it uses is counted in MySQL's measure: an expression as deep as MySQL allows has room. Only what is used takes memory.
const SCALE: usize = 16;

/// The stack that the thread of a session is given.
pub fn thread_stack_size() -> usize {
    SCALE * GLOBAL.thread_stack.get() as usize
}

thread_local! {
    /// `THD::thread_stack`: an address in the first call that asked.
    static START: Cell<usize> = const { Cell::new(0) };
}

/// `check_stack_overrun`: the bytes used, in MySQL's measure, if fewer than `margin` are left. The first call of a thread says where its stack begins.
pub fn stack_overrun(margin: usize) -> Option<usize> {
    let here = 0u8;
    let here = std::ptr::from_ref(black_box(&here)).addr();
    if START.get() == 0 {
        START.set(here);
    }
    let used = START.get().abs_diff(here) / SCALE;
    (used + margin >= GLOBAL.thread_stack.get() as usize).then_some(used)
}

impl Thd {
    /// `check_stack_overrun`: an error that ends the statement if fewer than `margin` bytes of the stack are left.
    pub fn check_stack_overrun(&mut self, margin: usize) -> Result<(), Reported> {
        match stack_overrun(margin) {
            None => Ok(()),
            Some(used) => Err(self.report_stack_overrun(used, margin)),
        }
    }

    #[cold]
    fn report_stack_overrun(&mut self, used: usize, margin: usize) -> Reported {
        let args = [
            (used as u64).into(),
            GLOBAL.thread_stack.get().into(),
            (margin as u64).into(),
        ];
        let error = self.my_error(errors::ER_STACK_OVERRUN_NEED_MORE, &args);
        // No handler of a stored program catches it.
        self.is_fatal_error = true;
        error
    }
}
