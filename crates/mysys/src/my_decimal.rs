// Copyright (c) 2005, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql-common/my_decimal.h and sql-common/my_decimal.cc.

//! `my_decimal`: the decimal type of the server. Every function that can lose digits takes a [`DecimalCheck`], which is
//! where MySQL's `check_result` raises its warnings: a session implements it, and `()` stands for "say nothing".
//!
//! What needs a `String` or a character set (`my_decimal2string`, `str_set_decimal`) is in the crate `strings`.

use std::cmp::Ordering;

use crate::decimal::*;
use crate::dtoa::{DECIMAL_MAX_SCALE, DECIMAL_NOT_SPECIFIED};
use crate::my_time::{MysqlTime, TIME_to_ulonglong_date, TIME_to_ulonglong_datetime, TIME_to_ulonglong_time};

pub const DECIMAL_LONGLONG_DIGITS: usize = 22;
/// The words of a number.
pub const DECIMAL_BUFF_LENGTH: usize = 9;
/// The most digits a number can have.
pub const DECIMAL_MAX_POSSIBLE_PRECISION: usize = DECIMAL_BUFF_LENGTH * 9;
/// The most digits a number can always have, wherever its point stands (it stands between words).
pub const DECIMAL_MAX_PRECISION: usize = DECIMAL_MAX_POSSIBLE_PRECISION - 8 * 2;
/// The longest text of a number: digits, sign, point.
pub const DECIMAL_MAX_STR_LENGTH: usize = DECIMAL_MAX_POSSIBLE_PRECISION + 2;
pub const DECIMAL_MAX_FIELD_SIZE: usize = DECIMAL_MAX_PRECISION;

#[derive(Clone, Copy)]
pub struct MyDecimal {
    /// The number of digits before the point.
    pub intg: i32,
    /// The number of digits behind the point.
    pub frac: i32,
    /// True if negative.
    pub sign: bool,
    /// Nine digits a word, the point between two words. Words behind the digits have no meaning.
    pub buf: [DecimalDigit; DECIMAL_BUFF_LENGTH],
}

impl Default for MyDecimal {
    fn default() -> MyDecimal {
        MyDecimal::ZERO
    }
}

impl MyDecimal {
    pub const ZERO: MyDecimal = MyDecimal {
        intg: 1,
        frac: 0,
        sign: false,
        buf: [0; DECIMAL_BUFF_LENGTH],
    };

    /// `decimal_make_zero`
    #[inline]
    pub fn set_zero(&mut self) {
        self.buf[0] = 0;
        self.intg = 1;
        self.frac = 0;
        self.sign = false;
    }

    pub fn precision(&self) -> u32 {
        (self.intg + self.frac) as u32
    }

    pub fn is_zero(&self) -> bool {
        decimal_is_zero(self)
    }

    /// Reads a number; what is behind it, and what does not fit, is lost.
    pub fn from_ascii(s: &[u8]) -> MyDecimal {
        let mut d = MyDecimal::ZERO;
        string2decimal(s, &mut d);
        d
    }
}

impl From<i64> for MyDecimal {
    fn from(n: i64) -> MyDecimal {
        let mut d = MyDecimal::ZERO;
        longlong2decimal(n, &mut d);
        d
    }
}

impl From<u64> for MyDecimal {
    fn from(n: u64) -> MyDecimal {
        let mut d = MyDecimal::ZERO;
        ulonglong2decimal(n, &mut d);
        d
    }
}

impl std::fmt::Display for MyDecimal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut buf = [0; DECIMAL_MAX_STR_LENGTH + 1];
        let (_, len) = decimal2string(self, &mut buf, 0, 0);
        f.pad(std::str::from_utf8(&buf[..len]).unwrap_or_default())
    }
}

impl std::fmt::Debug for MyDecimal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self} (intg {}, frac {})", self.intg, self.frac)
    }
}

/// Numbers are equal by value: 1.0 = 1.00.
impl PartialEq for MyDecimal {
    fn eq(&self, other: &MyDecimal) -> bool {
        decimal_cmp(self, other) == Ordering::Equal
    }
}

impl Eq for MyDecimal {}

impl PartialOrd for MyDecimal {
    fn partial_cmp(&self, other: &MyDecimal) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for MyDecimal {
    fn cmp(&self, other: &MyDecimal) -> Ordering {
        decimal_cmp(self, other)
    }
}

/// Reports the `E_DEC_` codes of an operation that are in the mask.
pub trait DecimalCheck {
    /// Raises the warning for `result`, which is in the mask; `value` is what the operation left, for the text.
    fn report(&mut self, result: i32, value: &MyDecimal);

    /// `my_decimal::check_result`; returns `result`.
    #[inline(always)]
    fn check_result(&mut self, mask: i32, result: i32, value: &MyDecimal) -> i32 {
        if result & mask != 0 {
            self.report(result, value);
        }
        result
    }
}

impl DecimalCheck for () {
    fn report(&mut self, _: i32, _: &MyDecimal) {}
}

pub fn my_decimal_int_part(precision: u32, decimals: u32) -> i32 {
    precision as i32
        - if decimals == DECIMAL_NOT_SPECIFIED as u32 {
            0
        } else {
            decimals as i32
        }
}

pub fn max_my_decimal(to: &mut MyDecimal, precision: i32, frac: i32) {
    debug_assert!(precision <= DECIMAL_MAX_PRECISION as i32 && frac <= DECIMAL_MAX_SCALE);
    max_decimal(precision, frac, to);
}

pub fn max_internal_decimal(to: &mut MyDecimal) {
    max_my_decimal(to, DECIMAL_MAX_PRECISION as i32, 0);
}

/// After an overflow the value becomes the largest number of its sign.
#[inline]
pub fn check_result_and_overflow(c: &mut impl DecimalCheck, mask: i32, result: i32, val: &mut MyDecimal) -> i32 {
    if c.check_result(mask, result, val) & E_DEC_OVERFLOW != 0 {
        let sign = val.sign;
        max_internal_decimal(val);
        val.sign = sign;
    }
    // Never a negative zero: see decimal_cmp(). After a division by zero the value was not assigned.
    if result != E_DEC_DIV_ZERO && val.sign && decimal_is_zero(val) {
        val.sign = false;
    }
    result
}

pub fn my_decimal_length_to_precision(length: u32, scale: u32, unsigned_flag: bool) -> u32 {
    debug_assert!(length != 0 || scale == 0);
    length.wrapping_sub((scale > 0) as u32 + !(unsigned_flag || length == 0) as u32)
}

pub fn my_decimal_precision_to_length_no_truncation(precision: u32, scale: u8, unsigned_flag: bool) -> u32 {
    debug_assert!(precision != 0 || scale == 0);
    (precision + (scale > 0) as u32 + !(unsigned_flag || precision == 0) as u32).max(1)
}

pub fn my_decimal_precision_to_length(precision: u32, scale: u8, unsigned_flag: bool) -> u32 {
    my_decimal_precision_to_length_no_truncation(precision.min(DECIMAL_MAX_PRECISION as u32), scale, unsigned_flag)
}

pub const fn my_decimal_get_binary_size(precision: u32, scale: u32) -> usize {
    decimal_bin_size(precision as i32, scale as i32) as usize
}

/// Writes the format of a DECIMAL column, `my_decimal_get_binary_size(prec, scale)` bytes, rounded to the scale.
pub fn my_decimal2binary(
    c: &mut impl DecimalCheck,
    mask: i32,
    d: &MyDecimal,
    bin: &mut [u8],
    prec: i32,
    scale: i32,
) -> i32 {
    let mut err1 = E_DEC_OK;
    let mut rounded = *d;
    rounded.frac = decimal_actual_fraction(&rounded);
    if scale < rounded.frac {
        err1 = E_DEC_TRUNCATED;
        decimal_round_in_place(&mut rounded, scale, DecimalRoundMode::HalfUp);
    }
    let mut err2 = decimal2bin(&rounded, bin, prec, scale);
    if err2 == E_DEC_OK {
        err2 = err1;
    }
    c.check_result(mask, err2, d)
}

pub fn binary2my_decimal(
    c: &mut impl DecimalCheck,
    mask: i32,
    bin: &[u8],
    d: &mut MyDecimal,
    prec: i32,
    scale: i32,
    keep_prec: bool,
) -> i32 {
    let result = bin2decimal(bin, d, prec, scale, keep_prec);
    c.check_result(mask, result, d)
}

pub fn my_decimal_round(
    c: &mut impl DecimalCheck,
    mask: i32,
    from: &MyDecimal,
    scale: i32,
    truncate: bool,
    to: &mut MyDecimal,
) -> i32 {
    let mode = if truncate {
        DecimalRoundMode::Truncate
    } else {
        DecimalRoundMode::HalfUp
    };
    c.check_result(mask, decimal_round(from, to, scale, mode), from)
}

pub fn my_decimal_floor(c: &mut impl DecimalCheck, mask: i32, from: &MyDecimal, to: &mut MyDecimal) -> i32 {
    c.check_result(mask, decimal_round(from, to, 0, DecimalRoundMode::Floor), from)
}

pub fn my_decimal_ceiling(c: &mut impl DecimalCheck, mask: i32, from: &MyDecimal, to: &mut MyDecimal) -> i32 {
    c.check_result(mask, decimal_round(from, to, 0, DecimalRoundMode::Ceiling), from)
}

/// Rounds to an integer; an unsigned one comes as the bits of a `u64`.
pub fn my_decimal2int(c: &mut impl DecimalCheck, mask: i32, d: &MyDecimal, unsigned_flag: bool) -> (i32, i64) {
    let mut rounded = MyDecimal::ZERO;
    decimal_round(d, &mut rounded, 0, DecimalRoundMode::HalfUp);
    let (result, n) = if unsigned_flag {
        let (result, n) = decimal2ulonglong(&rounded);
        (result, n as i64)
    } else {
        decimal2longlong(&rounded)
    };
    (c.check_result(mask, result, d), n)
}

pub fn my_decimal2double(d: &MyDecimal) -> f64 {
    decimal2double(d).1
}

pub fn my_decimal2lldiv_t(c: &mut impl DecimalCheck, mask: i32, d: &MyDecimal) -> (i32, LlDiv) {
    let (result, lld) = decimal2lldiv_t(d);
    (c.check_result(mask, result, d), lld)
}

/// Reads a number from the start of a string in a character set that contains ASCII; returns where it ended too.
pub fn str2my_decimal_prefix(c: &mut impl DecimalCheck, mask: i32, from: &[u8], d: &mut MyDecimal) -> (i32, usize) {
    let (err, end) = string2decimal(from, d);
    (check_result_and_overflow(c, mask, err, d), end)
}

/// Reads a whole string as a number; anything but space behind the number is `E_DEC_TRUNCATED`. The character set
/// must contain ASCII; `strings::str2my_decimal` takes any.
pub fn str2my_decimal(c: &mut impl DecimalCheck, mask: i32, from: &[u8], d: &mut MyDecimal) -> i32 {
    let (mut err, end) = string2decimal(from, d);
    if err == E_DEC_OK && !from[end..].iter().all(|&b| is_space_latin1(b)) {
        err = E_DEC_TRUNCATED;
    }
    check_result_and_overflow(c, mask, err, d);
    err
}

pub fn double2my_decimal(c: &mut impl DecimalCheck, mask: i32, val: f64, d: &mut MyDecimal) -> i32 {
    let result = double2decimal(val, d);
    check_result_and_overflow(c, mask, result, d)
}

pub fn int2my_decimal(i: i64, unsigned_flag: bool, d: &mut MyDecimal) {
    if unsigned_flag {
        ulonglong2decimal(i as u64, d);
    } else {
        longlong2decimal(i, d);
    }
}

pub fn my_decimal_neg(arg: &mut MyDecimal) {
    arg.sign = !arg.sign && !decimal_is_zero(arg);
}

pub fn my_decimal_add(c: &mut impl DecimalCheck, mask: i32, res: &mut MyDecimal, a: &MyDecimal, b: &MyDecimal) -> i32 {
    let result = decimal_add(a, b, res);
    check_result_and_overflow(c, mask, result, res)
}

pub fn my_decimal_sub(c: &mut impl DecimalCheck, mask: i32, res: &mut MyDecimal, a: &MyDecimal, b: &MyDecimal) -> i32 {
    let result = decimal_sub(a, b, res);
    check_result_and_overflow(c, mask, result, res)
}

pub fn my_decimal_mul(c: &mut impl DecimalCheck, mask: i32, res: &mut MyDecimal, a: &MyDecimal, b: &MyDecimal) -> i32 {
    let result = decimal_mul(a, b, res);
    check_result_and_overflow(c, mask, result, res)
}

/// `div_scale_inc`: the session's `div_precision_increment`.
pub fn my_decimal_div(
    c: &mut impl DecimalCheck,
    mask: i32,
    res: &mut MyDecimal,
    a: &MyDecimal,
    b: &MyDecimal,
    div_scale_inc: i32,
) -> i32 {
    let result = decimal_div(a, b, res, div_scale_inc);
    check_result_and_overflow(c, mask, result, res)
}

pub fn my_decimal_mod(c: &mut impl DecimalCheck, mask: i32, res: &mut MyDecimal, a: &MyDecimal, b: &MyDecimal) -> i32 {
    let result = decimal_mod(a, b, res);
    check_result_and_overflow(c, mask, result, res)
}

pub fn my_decimal_cmp(a: &MyDecimal, b: &MyDecimal) -> Ordering {
    decimal_cmp(a, b)
}

pub fn my_decimal_intg(a: &MyDecimal) -> i32 {
    decimal_intg(a)
}

fn lldiv_t2my_decimal(lld: LlDiv, neg: bool, dec: &mut MyDecimal) {
    longlong2decimal(lld.quot, dec);
    if lld.rem != 0 {
        dec.buf[((dec.intg - 1) / 9 + 1) as usize] = lld.rem as DecimalDigit;
        dec.frac = 6;
    }
    if neg {
        my_decimal_neg(dec);
    }
}

/// YYYYMMDD
pub fn date_to_decimal(date: &MysqlTime, dec: &mut MyDecimal) {
    lldiv_t2my_decimal(
        LlDiv {
            quot: TIME_to_ulonglong_date(date) as i64,
            rem: 0,
        },
        false,
        dec,
    );
}

/// YYYYMMDDhhmmss.ffffff
pub fn datetime_to_decimal(dt: &MysqlTime, dec: &mut MyDecimal) {
    let quot = TIME_to_ulonglong_datetime(dt) as i64;
    lldiv_t2my_decimal(
        LlDiv {
            quot,
            rem: dt.second_part as i64 * 1000,
        },
        dt.neg,
        dec,
    );
}

/// hhmmss.ffffff
pub fn time_to_decimal(time: &MysqlTime, dec: &mut MyDecimal) {
    let quot = TIME_to_ulonglong_time(time) as i64;
    lldiv_t2my_decimal(
        LlDiv {
            quot,
            rem: time.second_part as i64 * 1000,
        },
        time.neg,
        dec,
    );
}

pub fn timeval_to_decimal(sec: i64, usec: i64, dec: &mut MyDecimal) {
    lldiv_t2my_decimal(
        LlDiv {
            quot: sec,
            rem: usec * 1000,
        },
        false,
        dec,
    );
}

pub fn my_decimal_trim(precision: &mut u32, scale: &mut u32) {
    if *precision == 0 && *scale == 0 {
        *precision = 10;
    }
}
