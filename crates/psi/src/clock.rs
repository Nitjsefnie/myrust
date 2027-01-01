// Copyright (c) 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/my_rdtsc.cc (my_timer_nanoseconds).

//! The clock of the measurements. `Instant` costs several times as much, and every row that is written asks twice.
//! The call fills the structure that it is given and cannot fail for this clock.
#![allow(unsafe_code)]

/// Nanoseconds since some moment
#[inline]
pub fn monotonic() -> u64 {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `now` is a valid place for the answer.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}
