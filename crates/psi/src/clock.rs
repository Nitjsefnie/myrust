// Copyright (c) 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/my_rdtsc.cc.

//! `Instant` costs several times as much.
#![allow(unsafe_code)]

#[inline]
pub fn monotonic() -> u64 {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `now` is valid.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}

#[test]
fn it_goes_on_as_instant_does() {
    let (start, clock) = (std::time::Instant::now(), monotonic());
    std::thread::sleep(std::time::Duration::from_millis(5));
    let (ours, theirs) = (monotonic() - clock, start.elapsed().as_nanos() as u64);
    assert!((5_000_000..=theirs).contains(&ours), "{ours} beside {theirs}");
}
