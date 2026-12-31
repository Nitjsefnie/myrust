// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/my_fopen.cc (my_freopen).

//! System calls that the standard library does not have: each gets pointers to values that live as long as it runs, and
//! keeps none.

#![allow(unsafe_code)]

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;

/// `localtime_r`: the parts of a time, seconds since 1970, and its distance to UTC in seconds.
pub fn localtime(seconds: i64) -> (libc::tm, i64) {
    // SAFETY: a `tm` is plain data; see the head of the file.
    unsafe {
        let mut tm = std::mem::zeroed();
        libc::localtime_r(&seconds, &mut tm);
        (tm, tm.tm_gmtoff)
    }
}

pub fn gmtime(seconds: i64) -> libc::tm {
    // SAFETY: as in `localtime`.
    unsafe {
        let mut tm = std::mem::zeroed();
        libc::gmtime_r(&seconds, &mut tm);
        tm
    }
}

/// `my_freopen(…, stderr)`: what is written to the descriptor `fd`, 1 or 2, goes to the file from now on. So the message
/// of a crash lands there too.
pub fn redirect(file: &File, fd: i32) -> io::Result<()> {
    // SAFETY: both descriptors are open, and the standard library does not close 1 and 2.
    if unsafe { libc::dup2(file.as_raw_fd(), fd) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
