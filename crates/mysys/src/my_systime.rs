// Copyright (c) 2004, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, include/my_systime.h.

//! The system's time zone, which only the C library knows (`TZ`, `/etc/localtime`).
//!
//! Sound: `localtime_r` reads its first argument and writes its second, both ours, and what it shares between threads
//! (the zone's rules) the library guards itself.
#![allow(unsafe_code)]

/// `struct tm`: years since 1900, months from 0.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tm {
    pub year: i32,
    pub mon: i32,
    pub mday: i32,
    pub hour: i32,
    pub min: i32,
    pub sec: i32,
}

/// The local time of a number of seconds since 1970; all zeros if the year does not fit.
pub fn localtime_r(t: i64) -> Tm {
    // SAFETY: `tm` is plain data for which zeros are valid.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the call.
    unsafe { libc::localtime_r(&t, &mut tm) };
    Tm {
        year: tm.tm_year,
        mon: tm.tm_mon,
        mday: tm.tm_mday,
        hour: tm.tm_hour,
        min: tm.tm_min,
        sec: tm.tm_sec,
    }
}
