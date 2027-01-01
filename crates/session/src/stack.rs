// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/check_stack.cc.

//! How much of its stack a session has used.

use crate::GLOBAL;
use std::cell::Cell;
use std::hint::black_box;

/// The stack that the thread of a session is given: several times `thread_stack`, since a level of a deep expression takes more of it here than in
/// MySQL, and a stack that overflows ends the server. Only what is used of it takes memory.
pub fn thread_stack_size() -> usize {
    16 * GLOBAL.thread_stack.get() as usize
}

thread_local! {
    /// `THD::thread_stack`: an address in the first call that asked.
    static START: Cell<usize> = const { Cell::new(0) };
}

/// `check_stack_overrun`: the bytes used, if fewer than `margin` are left. The first call of a thread says where its stack begins.
pub fn stack_overrun(margin: usize) -> Option<usize> {
    let here = 0u8;
    let here = std::ptr::from_ref(black_box(&here)).addr();
    if START.get() == 0 {
        START.set(here);
    }
    let used = START.get().abs_diff(here);
    (used + margin >= GLOBAL.thread_stack.get() as usize).then_some(used)
}
