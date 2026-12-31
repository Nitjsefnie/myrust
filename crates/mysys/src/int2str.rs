// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, strings/int2str.cc.

//! Integers to text. Buffers of `MAX_BIGINT_WIDTH + 1` bytes hold any decimal number, of 65 any other.

use crate::integer_digits::{count_digits, write_digits};

/// Writes `val` in base `radix`, read as signed if `radix` is negative; returns the length, or `None` for a radix whose
/// absolute value is not 2 to 36.
pub fn ll2str(val: i64, dst: &mut [u8], radix: i32, upcase: bool) -> Option<usize> {
    let base = radix.unsigned_abs() as u64;
    if !(2..=36).contains(&base) {
        return None;
    }
    let digits: &[u8; 36] = if upcase {
        b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ"
    } else {
        b"0123456789abcdefghijklmnopqrstuvwxyz"
    };
    let negative = radix < 0 && val < 0;
    let mut uval = if negative { val.unsigned_abs() } else { val as u64 };
    let mut buffer = [0; 65];
    let mut p = buffer.len();
    loop {
        p -= 1;
        buffer[p] = digits[(uval % base) as usize];
        uval /= base;
        if uval == 0 {
            break;
        }
    }
    if negative {
        p -= 1;
        buffer[p] = b'-';
    }
    dst[..buffer.len() - p].copy_from_slice(&buffer[p..]);
    Some(buffer.len() - p)
}

/// Writes an unsigned number in decimal; returns the length.
#[inline]
pub fn ullstr(val: u64, dst: &mut [u8]) -> usize {
    write_digits(val, count_digits(val), dst)
}

/// Writes a signed number in decimal; returns the length.
#[inline]
pub fn llstr(val: i64, dst: &mut [u8]) -> usize {
    if val < 0 {
        dst[0] = b'-';
        1 + ullstr(val.unsigned_abs(), &mut dst[1..])
    } else {
        ullstr(val as u64, dst)
    }
}

/// `longlong10_to_str`: decimal, signed or not.
#[inline]
pub fn longlong10_to_str(val: i64, dst: &mut [u8], unsigned_flag: bool) -> usize {
    if unsigned_flag {
        ullstr(val as u64, dst)
    } else {
        llstr(val, dst)
    }
}
