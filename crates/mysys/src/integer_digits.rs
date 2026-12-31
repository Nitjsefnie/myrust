// Copyright (c) 2019, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, include/integer_digits.h.

//! The decimal digits of integers.

static TWO_DIGITS: [[u8; 2]; 100] = {
    let mut t = [[0; 2]; 100];
    let mut i = 0;
    while i < 100 {
        t[i] = [b'0' + (i / 10) as u8, b'0' + (i % 10) as u8];
        i += 1;
    }
    t
};

/// Writes 0 to 99 as two digits; returns 2.
#[inline(always)]
pub fn write_two_digits(value: u32, to: &mut [u8]) -> usize {
    to[..2].copy_from_slice(&TWO_DIGITS[value as usize]);
    2
}

/// The number of digits of `x`; 0 has one.
#[inline(always)]
pub const fn count_digits(x: u64) -> usize {
    match x.checked_ilog10() {
        Some(n) => n as usize + 1,
        None => 1,
    }
}

/// Writes `number` as exactly `digits` digits, zeros in front; returns `digits`.
#[inline]
pub fn write_digits(mut number: u64, digits: usize, to: &mut [u8]) -> usize {
    debug_assert!(digits >= count_digits(number));
    let to = &mut to[..digits];
    let mut pos = digits;
    if !digits.is_multiple_of(2) {
        pos -= 1;
        to[pos] = b'0' + (number % 10) as u8;
        number /= 10;
    }
    while pos > 0 {
        pos -= 2;
        to[pos..pos + 2].copy_from_slice(&TWO_DIGITS[(number % 100) as usize]);
        number /= 100;
    }
    digits
}
