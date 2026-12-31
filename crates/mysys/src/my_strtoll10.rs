// Copyright (c) 2003, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, strings/my_strtoll10.cc.

pub const MY_ERRNO_EDOM: i32 = 33;
pub const MY_ERRNO_ERANGE: i32 = 34;

/// What `my_strtoll10` found.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Strtoll10 {
    /// The number; one above `i64::MAX` is the bits of a `u64`.
    pub value: i64,
    /// Where reading stopped; 0 if there was no number.
    pub end: usize,
    /// -1: a good negative number, 0: a good number, `MY_ERRNO_ERANGE`: out of range, `value` is the nearest one,
    /// `MY_ERRNO_EDOM`: no digits.
    pub error: i32,
}

/// Reads a decimal integer, blanks and tabs before it skipped.
pub fn my_strtoll10(s: &[u8]) -> Strtoll10 {
    const NO_CONV: Strtoll10 = Strtoll10 {
        value: 0,
        end: 0,
        error: MY_ERRNO_EDOM,
    };
    let mut i = 0;
    while i < s.len() && (s[i] == b' ' || s[i] == b'\t') {
        i += 1;
    }
    let negative = s.get(i) == Some(&b'-');
    if negative || s.get(i) == Some(&b'+') {
        i += 1;
    }
    if !s.get(i).is_some_and(u8::is_ascii_digit) {
        return NO_CONV;
    }
    while i < s.len() && s[i] == b'0' {
        i += 1;
    }
    let first = i;
    let mut value = 0u64;
    let mut out_of_range = false;
    while i < s.len() && s[i].is_ascii_digit() {
        let digit = (s[i] - b'0') as u64;
        match i - first {
            0..19 => value = value * 10 + digit,
            // The 20th digit is read, no later one is.
            19 => match value.checked_mul(10).and_then(|v| v.checked_add(digit)) {
                Some(v) => value = v,
                None => out_of_range = true,
            },
            _ => {
                out_of_range = true;
                break;
            }
        }
        i += 1;
    }
    if out_of_range || negative && value > i64::MIN.unsigned_abs() {
        return Strtoll10 {
            value: if negative { i64::MIN } else { -1 },
            end: i,
            error: MY_ERRNO_ERANGE,
        };
    }
    if negative {
        Strtoll10 {
            value: (value as i64).wrapping_neg(),
            end: i,
            error: -1,
        }
    } else {
        Strtoll10 {
            value: value as i64,
            end: i,
            error: 0,
        }
    }
}
