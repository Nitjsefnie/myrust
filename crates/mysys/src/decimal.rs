// Copyright (c) 2004, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/decimal.cc and include/decimal.h.

//! The exact numeric type. Numbers are stored in base 10^9, the point always between two words. MySQL's `decimal_t`
//! has a buffer of any length; the server uses only `my_decimal`, whose length is fixed, so that is the one type here.

use crate::dtoa::{DECIMAL_NOT_SPECIFIED, FLOATING_POINT_BUFFER, GcvtArg, my_gcvt, my_strtod};
use crate::integer_digits::{count_digits, write_digits};
use crate::my_decimal::{DECIMAL_BUFF_LENGTH, MyDecimal};
use crate::my_strtoll10::{Strtoll10, my_strtoll10};

pub type DecimalDigit = i32;

pub const E_DEC_OK: i32 = 0;
pub const E_DEC_TRUNCATED: i32 = 1;
pub const E_DEC_OVERFLOW: i32 = 2;
pub const E_DEC_DIV_ZERO: i32 = 4;
pub const E_DEC_BAD_NUM: i32 = 8;
pub const E_DEC_OOM: i32 = 16;
pub const E_DEC_FATAL_ERROR: i32 = E_DEC_OVERFLOW | E_DEC_DIV_ZERO | E_DEC_BAD_NUM | E_DEC_OOM;
pub const E_DEC_ERROR: i32 = E_DEC_FATAL_ERROR | E_DEC_TRUNCATED;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DecimalRoundMode {
    Truncate,
    HalfEven,
    HalfUp,
    Ceiling,
    Floor,
}

/// `lldiv_t`: an integer part and a fraction in units of 10^-9, both with the sign of the number.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct LlDiv {
    pub quot: i64,
    pub rem: i64,
}

const DIG_PER_DEC1: i32 = 9;
const DIG_MASK: i32 = 100_000_000;
const DIG_BASE: i32 = 1_000_000_000;
const DIG_MAX: i32 = DIG_BASE - 1;
const LEN: i32 = DECIMAL_BUFF_LENGTH as i32;
static POWERS10: [i32; 10] = [
    1,
    10,
    100,
    1000,
    10000,
    100_000,
    1_000_000,
    10_000_000,
    100_000_000,
    1_000_000_000,
];
static DIG2BYTES: [i32; 10] = [0, 1, 1, 2, 2, 3, 3, 4, 4, 4];
static FRAC_MAX: [i32; 8] = [
    900_000_000,
    990_000_000,
    999_000_000,
    999_900_000,
    999_990_000,
    999_999_000,
    999_999_900,
    999_999_990,
];

/// The number of words that hold `x` digits.
#[inline(always)]
const fn round_up(x: i32) -> i32 {
    (x + DIG_PER_DEC1 - 1) / DIG_PER_DEC1
}

/// Bounds the word counts to the buffer, integer part first.
#[inline(always)]
fn fix_intg_frac_error(intg1: &mut i32, frac1: &mut i32) -> i32 {
    if *intg1 + *frac1 > LEN {
        if *intg1 > LEN {
            *intg1 = LEN;
            *frac1 = 0;
            E_DEC_OVERFLOW
        } else {
            *frac1 = LEN - *intg1;
            E_DEC_TRUNCATED
        }
    } else {
        E_DEC_OK
    }
}

#[inline(always)]
fn add(a: i32, b: i32, carry: &mut i32) -> i32 {
    let mut a = a + b + *carry;
    *carry = (a >= DIG_BASE) as i32;
    if *carry != 0 {
        a -= DIG_BASE;
    }
    a
}

#[inline(always)]
fn add2(a: i32, b: i32, carry: &mut i32) -> i32 {
    let mut a = a as i64 + b as i64 + *carry as i64;
    *carry = (a >= DIG_BASE as i64) as i32;
    if *carry != 0 {
        a -= DIG_BASE as i64;
    }
    if a >= DIG_BASE as i64 {
        a -= DIG_BASE as i64;
        *carry += 1;
    }
    a as i32
}

#[inline(always)]
fn sub(a: i32, b: i32, carry: &mut i32) -> i32 {
    let mut a = a - b - *carry;
    *carry = (a < 0) as i32;
    if *carry != 0 {
        a += DIG_BASE;
    }
    a
}

#[inline(always)]
fn sub2(a: i32, b: i32, carry: &mut i32) -> i32 {
    let mut a = a - b - *carry;
    *carry = (a < 0) as i32;
    if *carry != 0 {
        a += DIG_BASE;
    }
    if a < 0 {
        a += DIG_BASE;
        *carry += 1;
    }
    a
}

/// How many zeros stand before the first digit of `val`, seen as a number of `i + 1` digits.
fn count_leading_zeroes(i: i32, val: i32) -> i32 {
    debug_assert!(val > 0);
    (i + 1 - count_digits(val as u64) as i32).max(0)
}

/// How many zeros end `val`, the first `i` places not counted: they are known to be zero.
fn count_trailing_zeroes(i: i32, val: i32) -> i32 {
    debug_assert!(val > 0);
    let mut ret = 0;
    let mut i = i as usize;
    while (val as u32).is_multiple_of(POWERS10[i] as u32) {
        i += 1;
        ret += 1;
    }
    ret
}

/// The largest number of a precision and scale.
pub fn max_decimal(precision: i32, frac: i32, to: &mut MyDecimal) {
    debug_assert!(precision > 0 && precision >= frac);
    let mut buf = 0;
    to.sign = false;
    to.intg = precision - frac;
    if to.intg > 0 {
        let firstdigits = to.intg % DIG_PER_DEC1;
        if firstdigits != 0 {
            to.buf[buf] = POWERS10[firstdigits as usize] - 1;
            buf += 1;
        }
        for _ in 0..to.intg / DIG_PER_DEC1 {
            to.buf[buf] = DIG_MAX;
            buf += 1;
        }
    }
    to.frac = frac;
    if frac > 0 {
        let lastdigits = frac % DIG_PER_DEC1;
        for _ in 0..frac / DIG_PER_DEC1 {
            to.buf[buf] = DIG_MAX;
            buf += 1;
        }
        if lastdigits != 0 {
            to.buf[buf] = FRAC_MAX[lastdigits as usize - 1];
        }
    }
}

/// The first word that is not a leading zero, and the number of integer digits from there on.
#[inline(always)]
fn remove_leading_zeroes(from: &MyDecimal) -> (usize, i32) {
    let mut intg = round_up(from.intg) * DIG_PER_DEC1;
    let mut buf0 = 0;
    while intg > 0 && from.buf[buf0] == 0 {
        buf0 += 1;
        intg -= DIG_PER_DEC1;
    }
    if intg > 0 {
        intg -= DIG_PER_DEC1 - count_digits(from.buf[buf0] as u64) as i32;
    }
    (buf0, intg)
}

/// The number of fraction digits without the zeros at the end.
pub fn decimal_actual_fraction(from: &MyDecimal) -> i32 {
    let mut frac = from.frac;
    if frac == 0 {
        return 0;
    }
    let mut buf0 = round_up(from.intg) + round_up(frac) - 1;
    let mut i = (frac - 1) % DIG_PER_DEC1 + 1;
    while frac > 0 && from.buf[buf0 as usize] == 0 {
        frac -= i;
        i = DIG_PER_DEC1;
        buf0 -= 1;
    }
    if frac > 0 {
        frac -= count_trailing_zeroes(DIG_PER_DEC1 - (frac - 1) % DIG_PER_DEC1, from.buf[buf0 as usize]);
    }
    frac
}

/// The longest string `decimal2string` makes of this number, without a terminating zero.
pub fn decimal_string_size(dec: &MyDecimal) -> usize {
    (if dec.intg != 0 { dec.intg } else { 1 } + dec.frac + (dec.frac > 0) as i32 + 1) as usize
}

/// Writes the number into `to`; returns an `E_DEC_` code and the length. With `fixed_precision` other than 0 it has that
/// many digits, `fixed_decimals` of them after the point (ZEROFILL); without, what does not fit in `to` is cut off.
pub fn decimal2string(from: &MyDecimal, to: &mut [u8], fixed_precision: i32, fixed_decimals: i32) -> (i32, usize) {
    let (mut buf, mut intg) = remove_leading_zeroes(from);
    let fixed_intg = if fixed_precision != 0 {
        fixed_precision - fixed_decimals
    } else {
        0
    };
    let sign = from.sign as i32;
    let mut intg_len = (if fixed_precision != 0 { fixed_intg } else { intg }).max(1);
    let mut frac = from.frac;
    let mut frac_len = if fixed_precision != 0 { fixed_decimals } else { frac };
    let mut len = sign + intg_len + (frac != 0) as i32 + frac_len;
    let mut error = E_DEC_OK;
    if fixed_precision != 0 {
        if frac > fixed_decimals {
            error = E_DEC_TRUNCATED;
            frac = fixed_decimals;
        }
        if intg > fixed_intg {
            error = E_DEC_OVERFLOW;
            intg = fixed_intg;
        }
    } else if len > to.len() as i32 {
        let mut j = len - to.len() as i32;
        error = if frac != 0 && j <= frac + 1 {
            E_DEC_TRUNCATED
        } else {
            E_DEC_OVERFLOW
        };
        // If more places go than the fraction has, the point goes too.
        if frac != 0 && j > frac {
            j -= 1;
        }
        if j > frac {
            intg -= j - frac;
            intg_len = intg;
            frac = 0;
        } else {
            frac -= j;
        }
        frac_len = frac;
        len = sign + intg_len + (frac != 0) as i32 + frac_len;
    }

    let mut pos = 0;
    let mut put = |c: u8| {
        to[pos] = c;
        pos += 1;
    };
    if from.sign {
        put(b'-');
    }
    if fixed_precision != 0 {
        let mut fill = intg_len - intg;
        if intg == 0 {
            fill -= 1; // the 0 before the point
        }
        for _ in 0..fill {
            put(b'0');
        }
    }
    if intg != 0 {
        let partial = intg % DIG_PER_DEC1;
        if partial != 0 {
            let x = from.buf[buf] % POWERS10[partial as usize];
            buf += 1;
            pos += write_digits(x as u64, partial as usize, &mut to[pos..]);
            intg -= partial;
        }
        while intg > 0 {
            pos += write_digits(from.buf[buf] as u64, 9, &mut to[pos..]);
            buf += 1;
            intg -= DIG_PER_DEC1;
        }
    } else {
        put(b'0');
    }
    if frac != 0 {
        let fill = frac_len - frac;
        to[pos] = b'.';
        pos += 1;
        while frac >= DIG_PER_DEC1 {
            pos += write_digits(from.buf[buf] as u64, 9, &mut to[pos..]);
            buf += 1;
            frac -= DIG_PER_DEC1;
        }
        if frac > 0 {
            let x = from.buf[buf] / POWERS10[(DIG_PER_DEC1 - frac) as usize];
            pos += write_digits(x as u64, frac as usize, &mut to[pos..]);
        }
        for _ in 0..fill {
            to[pos] = b'0';
            pos += 1;
        }
    }
    // A fraction of no digits printed with a fixed scale: MySQL counts the places but writes nothing there.
    while pos < len as usize {
        to[pos] = 0;
        pos += 1;
    }
    (error, len as usize)
}

/// The places of the first digit and behind the last digit that is not zero, counted from the start of the buffer.
fn digits_bounds(from: &MyDecimal) -> (i32, i32) {
    let end = round_up(from.intg) + round_up(from.frac);
    let mut buf_beg = 0;
    while buf_beg < end && from.buf[buf_beg as usize] == 0 {
        buf_beg += 1;
    }
    if buf_beg >= end {
        return (0, 0);
    }
    let mut start;
    let mut i;
    if buf_beg == 0 && from.intg != 0 {
        i = (from.intg - 1) % DIG_PER_DEC1 + 1;
        start = DIG_PER_DEC1 - i;
        i -= 1;
    } else {
        i = DIG_PER_DEC1 - 1;
        start = buf_beg * DIG_PER_DEC1;
    }
    start += count_leading_zeroes(i, from.buf[buf_beg as usize]);

    let mut buf_end = end - 1;
    while buf_end > buf_beg && from.buf[buf_end as usize] == 0 {
        buf_end -= 1;
    }
    let mut stop;
    if buf_end == end - 1 && from.frac != 0 {
        i = (from.frac - 1) % DIG_PER_DEC1 + 1;
        stop = buf_end * DIG_PER_DEC1 + i;
        i = DIG_PER_DEC1 - i + 1;
    } else {
        stop = (buf_end + 1) * DIG_PER_DEC1;
        i = 1;
    }
    stop -= count_trailing_zeroes(i, from.buf[buf_end as usize]);
    (start, stop)
}

/// Shifts the digits `beg..last` left by 1 to 8 places, to align them in their words.
fn do_mini_left_shift(dec: &mut MyDecimal, shift: i32, beg: i32, last: i32) {
    let mut from = (round_up(beg + 1) - 1) as usize;
    let end = (round_up(last) - 1) as usize;
    let c_shift = POWERS10[(DIG_PER_DEC1 - shift) as usize];
    let p_shift = POWERS10[shift as usize];
    if beg % DIG_PER_DEC1 < shift {
        dec.buf[from - 1] = dec.buf[from] / c_shift;
    }
    while from < end {
        dec.buf[from] = dec.buf[from] % c_shift * p_shift + dec.buf[from + 1] / c_shift;
        from += 1;
    }
    dec.buf[from] = dec.buf[from] % c_shift * p_shift;
}

/// Shifts the digits `beg..last` right by 1 to 8 places, to align them in their words.
fn do_mini_right_shift(dec: &mut MyDecimal, shift: i32, beg: i32, last: i32) {
    let mut from = (round_up(last) - 1) as usize;
    let end = (round_up(beg + 1) - 1) as usize;
    let c_shift = POWERS10[(DIG_PER_DEC1 - shift) as usize];
    let p_shift = POWERS10[shift as usize];
    if DIG_PER_DEC1 - ((last - 1) % DIG_PER_DEC1 + 1) < shift {
        dec.buf[from + 1] = dec.buf[from] % p_shift * c_shift;
    }
    while from > end {
        dec.buf[from] = dec.buf[from] / p_shift + dec.buf[from - 1] % p_shift * c_shift;
        from -= 1;
    }
    dec.buf[from] /= p_shift;
}

/// Multiplies by 10^`shift`. On `E_DEC_OVERFLOW` the number is untouched; on `E_DEC_TRUNCATED` it was rounded to fit.
pub fn decimal_shift(dec: &mut MyDecimal, mut shift: i32) -> i32 {
    if shift == 0 {
        return E_DEC_OK;
    }
    let point = round_up(dec.intg) * DIG_PER_DEC1;
    let mut new_point = point + shift;
    let mut err = E_DEC_OK;

    let (mut beg, mut end) = digits_bounds(dec);
    if beg == end {
        dec.set_zero();
        return E_DEC_OK;
    }
    let digits_int = (new_point - beg).max(0);
    let mut digits_frac = (end - new_point).max(0);
    let mut new_frac_len = round_up(digits_frac);
    let new_len = round_up(digits_int) + new_frac_len;
    if new_len > LEN {
        let lack = new_len - LEN;
        if new_frac_len < lack {
            return E_DEC_OVERFLOW;
        }
        // Cut off fraction digits so that the number fits.
        err = E_DEC_TRUNCATED;
        new_frac_len -= lack;
        let diff = digits_frac - new_frac_len * DIG_PER_DEC1;
        decimal_round_in_place(dec, end - point - diff, DecimalRoundMode::HalfUp);
        end -= diff;
        digits_frac = new_frac_len * DIG_PER_DEC1;
        if end <= beg {
            dec.set_zero();
            return E_DEC_TRUNCATED;
        }
    }

    if shift % DIG_PER_DEC1 != 0 {
        let (l_mini_shift, r_mini_shift, do_left);
        // Prefer the direction asked for; the check of the length above says that one of the two has room.
        if shift > 0 {
            l_mini_shift = shift % DIG_PER_DEC1;
            r_mini_shift = DIG_PER_DEC1 - l_mini_shift;
            do_left = l_mini_shift <= beg;
        } else {
            r_mini_shift = (-shift) % DIG_PER_DEC1;
            l_mini_shift = DIG_PER_DEC1 - r_mini_shift;
            do_left = LEN * DIG_PER_DEC1 - end < r_mini_shift;
        }
        let mini_shift = if do_left {
            do_mini_left_shift(dec, l_mini_shift, beg, end);
            -l_mini_shift
        } else {
            do_mini_right_shift(dec, r_mini_shift, beg, end);
            r_mini_shift
        };
        new_point += mini_shift;
        shift += mini_shift;
        if shift == 0 && new_point - digits_int < DIG_PER_DEC1 {
            dec.intg = digits_int;
            dec.frac = digits_frac;
            return err;
        }
        beg += mini_shift;
        end += mini_shift;
    }

    let new_front = new_point - digits_int;
    if !(0..DIG_PER_DEC1).contains(&new_front) {
        let mut d_shift;
        if new_front > 0 {
            d_shift = new_front / DIG_PER_DEC1;
            let mut to = round_up(beg + 1) - 1 - d_shift;
            let mut barier = round_up(end) - 1 - d_shift;
            while to <= barier {
                dec.buf[to as usize] = dec.buf[(to + d_shift) as usize];
                to += 1;
            }
            barier += d_shift;
            while to <= barier {
                dec.buf[to as usize] = 0;
                to += 1;
            }
            d_shift = -d_shift;
        } else {
            d_shift = (1 - new_front) / DIG_PER_DEC1;
            let mut to = round_up(end) - 1 + d_shift;
            let mut barier = round_up(beg + 1) - 1 + d_shift;
            while to >= barier {
                dec.buf[to as usize] = dec.buf[(to - d_shift) as usize];
                to -= 1;
            }
            barier -= d_shift;
            while to >= barier {
                dec.buf[to as usize] = 0;
                to -= 1;
            }
        }
        d_shift *= DIG_PER_DEC1;
        beg += d_shift;
        end += d_shift;
        new_point += d_shift;
    }

    // Fill the gap between the digits and the point; at most one of the loops runs.
    beg = round_up(beg + 1) - 1;
    end = round_up(end) - 1;
    if new_point != 0 {
        new_point = round_up(new_point) - 1;
    }
    if new_point > end {
        while new_point > end {
            dec.buf[new_point as usize] = 0;
            new_point -= 1;
        }
    } else {
        while new_point < beg {
            dec.buf[new_point as usize] = 0;
            new_point += 1;
        }
    }
    dec.intg = digits_int;
    dec.frac = digits_frac;
    err
}

/// `my_isspace` in latin1.
#[inline(always)]
pub(crate) fn is_space_latin1(c: u8) -> bool {
    matches!(c, b'\t'..=b'\r' | b' ' | 0xa0)
}

/// Reads a number from the start of `from`; returns an `E_DEC_` code and where reading stopped. After a fatal error the
/// number is zero.
pub fn string2decimal(from: &[u8], to: &mut MyDecimal) -> (i32, usize) {
    let end_of_string = from.len();
    let mut end = end_of_string;
    let mut s = 0;
    while s < end_of_string && is_space_latin1(from[s]) {
        s += 1;
    }
    if s == end_of_string {
        to.set_zero();
        return (E_DEC_BAD_NUM, end);
    }
    while s + 1 < end_of_string && from[s] == b'0' && from[s + 1] == b'0' {
        s += 1;
    }
    to.sign = from[s] == b'-';
    if to.sign || from[s] == b'+' {
        s += 1;
    }
    let mut s1 = s;
    while s < end_of_string && from[s].is_ascii_digit() {
        s += 1;
    }
    let mut intg = (s - s1) as i32;
    let mut frac = 0;
    let mut endp = s;
    if s < end_of_string && from[s] == b'.' {
        endp = s + 1;
        while endp < end_of_string && from[endp].is_ascii_digit() {
            endp += 1;
        }
        frac = (endp - s - 1) as i32;
    }
    end = end.min(endp);
    if frac + intg == 0 {
        to.set_zero();
        return (E_DEC_BAD_NUM, end);
    }

    let mut intg1 = round_up(intg);
    let mut frac1 = round_up(frac);
    let mut error = fix_intg_frac_error(&mut intg1, &mut frac1);
    if error != E_DEC_OK {
        frac = frac1 * DIG_PER_DEC1;
        if error == E_DEC_OVERFLOW {
            intg = intg1 * DIG_PER_DEC1;
        }
    }
    to.intg = intg;
    to.frac = frac;

    let mut buf = intg1 as usize;
    s1 = s;
    let (mut x, mut i) = (0, 0);
    for _ in 0..intg {
        s -= 1;
        x += (from[s] - b'0') as i32 * POWERS10[i];
        i += 1;
        if i == 9 {
            buf -= 1;
            to.buf[buf] = x;
            (x, i) = (0, 0);
        }
    }
    if i != 0 {
        to.buf[buf - 1] = x;
    }
    buf = intg1 as usize;
    (x, i) = (0, 0);
    for _ in 0..frac {
        s1 += 1;
        x = (from[s1] - b'0') as i32 + x * 10;
        i += 1;
        if i == 9 {
            to.buf[buf] = x;
            buf += 1;
            (x, i) = (0, 0);
        }
    }
    if i != 0 {
        to.buf[buf] = x * POWERS10[9 - i];
    }

    if endp + 1 < end_of_string && (from[endp] == b'e' || from[endp] == b'E') {
        let Strtoll10 {
            value: exponent,
            end: used,
            error: str_error,
        } = my_strtoll10(&from[endp + 1..]);
        if used != 0 {
            end = endp + 1 + used;
            let fatal = if str_error > 0 {
                Some(E_DEC_BAD_NUM)
            } else if exponent > (i32::MAX / 2) as i64 || (str_error == 0 && exponent < 0) {
                Some(E_DEC_OVERFLOW)
            } else if exponent < (i32::MIN / 2) as i64 && error != E_DEC_OVERFLOW {
                Some(E_DEC_TRUNCATED)
            } else {
                None
            };
            if let Some(error) = fatal {
                to.set_zero();
                return (error, end);
            }
            if error != E_DEC_OVERFLOW {
                error = decimal_shift(to, exponent as i32);
            }
        }
    }
    // Never return a negative zero: see decimal_cmp().
    if to.sign && decimal_is_zero(to) {
        to.sign = false;
    }
    (error, end)
}

/// Adds zeros behind the point; `new_frac` is not less than the present fraction and fits.
pub fn widen_fraction(new_frac: i32, d: &mut MyDecimal) {
    let intg1 = round_up(d.intg);
    let new_frac1 = round_up(new_frac);
    if new_frac < d.frac || intg1 + new_frac1 > LEN {
        debug_assert!(false);
        return;
    }
    d.buf[(intg1 + round_up(d.frac)) as usize..(intg1 + new_frac1) as usize].fill(0);
    d.frac = new_frac;
}

pub fn decimal2double(from: &MyDecimal) -> (i32, f64) {
    let mut strbuf = [0; 96];
    let (rc, len) = decimal2string(from, &mut strbuf, 0, 0);
    let r = my_strtod(&strbuf[..len]);
    (
        if rc != E_DEC_OK {
            rc
        } else if r.overflow {
            E_DEC_OVERFLOW
        } else {
            E_DEC_OK
        },
        r.value,
    )
}

pub fn double2decimal(from: f64, to: &mut MyDecimal) -> i32 {
    let mut buff = [0; FLOATING_POINT_BUFFER];
    let (len, _) = my_gcvt(from, GcvtArg::Double, FLOATING_POINT_BUFFER - 1, &mut buff);
    string2decimal(&buff[..len], to).0
}

pub fn ulonglong2decimal(from: u64, to: &mut MyDecimal) -> i32 {
    to.sign = false;
    let mut intg1 = 1;
    let mut n = from / DIG_BASE as u64;
    while n != 0 {
        intg1 += 1;
        n /= DIG_BASE as u64;
    }
    to.frac = 0;
    to.intg = intg1 as i32 * DIG_PER_DEC1;
    let mut x = from;
    for word in to.buf[..intg1].iter_mut().rev() {
        *word = (x % DIG_BASE as u64) as i32;
        x /= DIG_BASE as u64;
    }
    E_DEC_OK
}

pub fn longlong2decimal(from: i64, to: &mut MyDecimal) -> i32 {
    ulonglong2decimal(from.unsigned_abs(), to);
    to.sign = from < 0;
    E_DEC_OK
}

/// Tells whether a fraction was cut off by a conversion to an integer.
fn has_fraction(from: &MyDecimal) -> i32 {
    let start = round_up(from.intg) as usize;
    if from.buf[start..start + round_up(from.frac) as usize]
        .iter()
        .any(|&w| w != 0)
    {
        E_DEC_TRUNCATED
    } else {
        E_DEC_OK
    }
}

pub fn decimal2ulonglong(from: &MyDecimal) -> (i32, u64) {
    if from.sign {
        return (E_DEC_OVERFLOW, 0);
    }
    let mut x = 0u64;
    for &word in &from.buf[..round_up(from.intg) as usize] {
        match x.checked_mul(DIG_BASE as u64).and_then(|x| x.checked_add(word as u64)) {
            Some(y) => x = y,
            None => return (E_DEC_OVERFLOW, u64::MAX),
        }
    }
    (has_fraction(from), x)
}

pub fn decimal2longlong(from: &MyDecimal) -> (i32, i64) {
    // Computes -|from|, since |i64::MIN| > i64::MAX.
    let mut x = 0i64;
    for &word in &from.buf[..round_up(from.intg) as usize] {
        match x.checked_mul(DIG_BASE as i64).and_then(|x| x.checked_sub(word as i64)) {
            Some(y) => x = y,
            None => return (E_DEC_OVERFLOW, if from.sign { i64::MIN } else { i64::MAX }),
        }
    }
    if !from.sign && x == i64::MIN {
        return (E_DEC_OVERFLOW, i64::MAX);
    }
    (has_fraction(from), if from.sign { x } else { -x })
}

const LLDIV_MAX: i64 = 1_000_000_000_000_000_000;
const LLDIV_MIN: i64 = -LLDIV_MAX;

pub fn decimal2lldiv_t(from: &MyDecimal) -> (i32, LlDiv) {
    let int_part = round_up(from.intg);
    if int_part > 2 {
        return (
            E_DEC_OVERFLOW,
            LlDiv {
                quot: if from.sign { LLDIV_MIN } else { LLDIV_MAX },
                rem: 0,
            },
        );
    }
    let mut quot = match int_part {
        2 => from.buf[0] as i64 * DIG_BASE as i64 + from.buf[1] as i64,
        1 => from.buf[0] as i64,
        _ => 0,
    };
    let mut rem = if from.frac > 0 {
        from.buf[int_part as usize] as i64
    } else {
        0
    };
    if from.sign {
        quot = -quot;
        rem = -rem;
    }
    (E_DEC_OK, LlDiv { quot, rem })
}

/// Splits a double as `decimal2lldiv_t` splits a decimal.
pub fn double2lldiv_t(nr: f64) -> (i32, LlDiv) {
    if nr > LLDIV_MAX as f64 {
        return (
            E_DEC_OVERFLOW,
            LlDiv {
                quot: LLDIV_MAX,
                rem: 0,
            },
        );
    }
    if nr < LLDIV_MIN as f64 {
        return (
            E_DEC_OVERFLOW,
            LlDiv {
                quot: LLDIV_MIN,
                rem: 0,
            },
        );
    }
    let quot = nr.trunc() as i64;
    // 0.999999999xxx * 10^9 may round up to 10^9, which no caller expects.
    let rem = ((nr - quot as f64) * 1_000_000_000.0).round_ties_even() as i64;
    (
        E_DEC_OK,
        LlDiv {
            quot,
            rem: rem.clamp(-999_999_999, 999_999_999),
        },
    )
}

/// Stores the low `size` bytes of `x`, most significant first.
#[inline(always)]
fn mi_store(to: &mut [u8], x: i32, size: usize) {
    to[..size].copy_from_slice(&x.to_be_bytes()[4 - size..]);
}

/// Reads a signed number of `size` bytes, most significant first.
#[inline(always)]
fn mi_sintkorr(from: &[u8], size: usize) -> i32 {
    let mut b = [if from[0] & 0x80 != 0 { 0xff } else { 0 }; 4];
    b[4 - size..].copy_from_slice(&from[..size]);
    i32::from_be_bytes(b)
}

/// Writes the number in the format of a DECIMAL column, `decimal_bin_size(precision, frac)` bytes that compare as the
/// numbers do: full words as 4 bytes, the outer partial words in as few as hold their digits, all bits inverted if
/// negative, and the first bit inverted.
pub fn decimal2bin(from: &MyDecimal, to: &mut [u8], precision: i32, frac: i32) -> i32 {
    let mut mask = if from.sign { -1 } else { 0 };
    let mut error = E_DEC_OK;
    let mut intg = precision - frac;
    let intg0 = intg / DIG_PER_DEC1;
    let frac0 = frac / DIG_PER_DEC1;
    let intg0x = intg - intg0 * DIG_PER_DEC1;
    let frac0x = frac - frac0 * DIG_PER_DEC1;
    let mut frac1 = from.frac / DIG_PER_DEC1;
    let mut frac1x = from.frac - frac1 * DIG_PER_DEC1;
    let isize0 = intg0 * 4 + DIG2BYTES[intg0x as usize];
    let mut fsize0 = frac0 * 4 + DIG2BYTES[frac0x as usize];
    let fsize1 = frac1 * 4 + DIG2BYTES[frac1x as usize];
    let total = (isize0 + fsize0) as usize;
    let mut pos = 0;

    let (mut buf1, from_intg) = remove_leading_zeroes(from);
    if from_intg + fsize1 == 0 {
        mask = 0;
        intg = 1;
    }
    let mut intg1 = from_intg / DIG_PER_DEC1;
    let mut intg1x = from_intg - intg1 * DIG_PER_DEC1;
    let isize1 = intg1 * 4 + DIG2BYTES[intg1x as usize];
    if intg < from_intg {
        buf1 += (intg1 - intg0 + (intg1x > 0) as i32 - (intg0x > 0) as i32) as usize;
        intg1 = intg0;
        intg1x = intg0x;
        error = E_DEC_OVERFLOW;
    } else {
        while (pos as i32) < isize0 - isize1 {
            to[pos] = mask as u8;
            pos += 1;
        }
    }
    if fsize0 < fsize1 {
        frac1 = frac0;
        frac1x = frac0x;
        error = E_DEC_TRUNCATED;
    } else if fsize0 > fsize1 && frac1x != 0 {
        if frac0 == frac1 {
            frac1x = frac0x;
            fsize0 = fsize1;
        } else {
            frac1 += 1;
            frac1x = 0;
        }
    }

    if intg1x != 0 {
        let i = DIG2BYTES[intg1x as usize] as usize;
        mi_store(&mut to[pos..], (from.buf[buf1] % POWERS10[intg1x as usize]) ^ mask, i);
        buf1 += 1;
        pos += i;
    }
    for _ in 0..intg1 + frac1 {
        mi_store(&mut to[pos..], from.buf[buf1] ^ mask, 4);
        buf1 += 1;
        pos += 4;
    }
    if frac1x != 0 {
        let i = DIG2BYTES[frac1x as usize];
        let lim = if frac1 < frac0 { DIG_PER_DEC1 } else { frac0x };
        while frac1x < lim && DIG2BYTES[frac1x as usize] == i {
            frac1x += 1;
        }
        mi_store(
            &mut to[pos..],
            (from.buf[buf1] / POWERS10[(DIG_PER_DEC1 - frac1x) as usize]) ^ mask,
            i as usize,
        );
        pos += i as usize;
    }
    if fsize0 > fsize1 {
        for _ in 0..fsize0 - fsize1 {
            if pos >= total {
                break;
            }
            to[pos] = mask as u8;
            pos += 1;
        }
    }
    to[0] ^= 0x80;
    debug_assert_eq!(pos, total);
    error
}

/// Reads what `decimal2bin` wrote. `keep_prec`: do not drop leading zeros (used for values of a multi-valued index).
pub fn bin2decimal(from: &[u8], to: &mut MyDecimal, precision: i32, scale: i32, keep_prec: bool) -> i32 {
    let intg = precision - scale;
    let mut intg0 = intg / DIG_PER_DEC1;
    let mut frac0 = scale / DIG_PER_DEC1;
    let mut intg0x = intg - intg0 * DIG_PER_DEC1;
    let mut frac0x = scale - frac0 * DIG_PER_DEC1;
    let mut intg1 = intg0 + (intg0x > 0) as i32;
    let mut frac1 = frac0 + (frac0x > 0) as i32;
    let mask = if from[0] & 0x80 != 0 { 0 } else { -1 };
    let first = from[0] ^ 0x80;
    let mut pos = 0;

    let error = fix_intg_frac_error(&mut intg1, &mut frac1);
    if error != E_DEC_OK {
        if intg1 < intg0 + (intg0x > 0) as i32 {
            pos += (DIG2BYTES[intg0x as usize] + 4 * (intg0 - intg1)) as usize;
            (frac0, frac0x, intg0x) = (0, 0, 0);
            intg0 = intg1;
        } else {
            frac0x = 0;
            frac0 = frac1;
        }
    }
    to.sign = mask != 0;
    to.intg = intg0 * DIG_PER_DEC1 + intg0x;
    to.frac = frac0 * DIG_PER_DEC1 + frac0x;

    let read = |pos: usize, size: usize| {
        let mut b = [0; 4];
        b[..size].copy_from_slice(&from[pos..pos + size]);
        if pos == 0 {
            b[0] = first;
        }
        mi_sintkorr(&b, size) ^ mask
    };
    let mut buf = 0;
    if intg0x != 0 {
        let i = DIG2BYTES[intg0x as usize] as usize;
        to.buf[0] = read(pos, i);
        pos += i;
        if to.buf[0] as i64 as u64 >= POWERS10.get(intg0x as usize + 1).map_or(u64::MAX, |&p| p as u64) {
            to.set_zero();
            return E_DEC_BAD_NUM;
        }
        if to.buf[0] != 0 || keep_prec {
            buf = 1;
        } else {
            to.intg -= intg0x;
        }
    }
    for _ in 0..intg0 {
        let x = read(pos, 4);
        pos += 4;
        to.buf[buf] = x;
        if x as u32 > DIG_MAX as u32 {
            to.set_zero();
            return E_DEC_BAD_NUM;
        }
        if buf > 0 || x != 0 || keep_prec {
            buf += 1;
        } else {
            to.intg -= DIG_PER_DEC1;
        }
    }
    for _ in 0..frac0 {
        let x = read(pos, 4);
        pos += 4;
        to.buf[buf] = x;
        if x as u32 > DIG_MAX as u32 {
            to.set_zero();
            return E_DEC_BAD_NUM;
        }
        buf += 1;
    }
    if frac0x != 0 {
        let x = read(pos, DIG2BYTES[frac0x as usize] as usize).wrapping_mul(POWERS10[(DIG_PER_DEC1 - frac0x) as usize]);
        to.buf[buf] = x;
        if x as u32 > DIG_MAX as u32 {
            to.set_zero();
            return E_DEC_BAD_NUM;
        }
    }
    if to.intg == 0 && to.frac == 0 {
        to.set_zero();
    }
    error
}

/// The number of words that hold a number of this precision and scale.
pub fn decimal_size(precision: i32, scale: i32) -> i32 {
    round_up(precision - scale) + round_up(scale)
}

/// The number of bytes `decimal2bin` writes.
pub const fn decimal_bin_size(precision: i32, scale: i32) -> i32 {
    const BYTES: [i32; 10] = [0, 1, 1, 2, 2, 3, 3, 4, 4, 4];
    let intg = precision - scale;
    intg / DIG_PER_DEC1 * 4
        + BYTES[(intg % DIG_PER_DEC1) as usize]
        + scale / DIG_PER_DEC1 * 4
        + BYTES[(scale % DIG_PER_DEC1) as usize]
}

/// Rounds to `scale` places behind the point, or before it if `scale` is negative.
pub fn decimal_round(from: &MyDecimal, to: &mut MyDecimal, scale: i32, mode: DecimalRoundMode) -> i32 {
    to.buf = from.buf;
    round(to, from.sign, from.intg, from.frac, scale, mode, true)
}

/// `decimal_round` with one decimal as source and result.
pub fn decimal_round_in_place(dec: &mut MyDecimal, scale: i32, mode: DecimalRoundMode) -> i32 {
    let (sign, intg, frac) = (dec.sign, dec.intg, dec.frac);
    round(dec, sign, intg, frac, scale, mode, false)
}

/// `to` holds the words of the number already; `other` tells that `from` is another decimal, whose `intg` is then
/// widened to whole words, which callers can see.
fn round(
    to: &mut MyDecimal,
    from_sign: bool,
    from_intg: i32,
    from_frac: i32,
    mut scale: i32,
    mode: DecimalRoundMode,
    other: bool,
) -> i32 {
    let mut frac0 = if scale > 0 {
        round_up(scale)
    } else {
        (scale + 1) / DIG_PER_DEC1
    };
    let frac1 = round_up(from_frac);
    let intg0 = round_up(from_intg);
    let mut error = E_DEC_OK;
    let round_digit = match mode {
        DecimalRoundMode::HalfUp | DecimalRoundMode::HalfEven => 5,
        DecimalRoundMode::Ceiling if from_sign => 10,
        DecimalRoundMode::Ceiling => 0,
        DecimalRoundMode::Floor if from_sign => 0,
        DecimalRoundMode::Floor | DecimalRoundMode::Truncate => 10,
    };
    if frac0 + intg0 > LEN {
        frac0 = LEN - intg0;
        scale = frac0 * DIG_PER_DEC1;
        error = E_DEC_TRUNCATED;
    }
    if scale + from_intg < 0 {
        to.set_zero();
        return E_DEC_OK;
    }
    if other {
        to.sign = from_sign;
        to.intg = intg0.min(LEN) * DIG_PER_DEC1;
    }
    if frac0 > frac1 {
        to.buf[(intg0 + frac1) as usize..(intg0 + frac0) as usize].fill(0);
        to.frac = scale;
        return error;
    }
    if scale >= from_frac {
        to.frac = scale;
        return error;
    }

    let mut buf1 = intg0 + frac0 - 1;
    if scale == frac0 * DIG_PER_DEC1 {
        let do_inc = match round_digit {
            0 => to.buf[(buf1 + 1) as usize..(buf1 + 1 + frac1 - frac0) as usize]
                .iter()
                .any(|&w| w != 0),
            5 => {
                let x = to.buf[(buf1 + 1) as usize] / DIG_MASK;
                x > 5
                    || x == 5
                        && (mode == DecimalRoundMode::HalfUp || frac0 + intg0 > 0 && to.buf[buf1 as usize] & 1 != 0)
            }
            _ => false,
        };
        if do_inc {
            if frac0 + intg0 > 0 {
                to.buf[buf1 as usize] += 1;
            } else {
                buf1 += 1;
                to.buf[buf1 as usize] = DIG_BASE;
            }
        } else if frac0 + intg0 == 0 {
            to.set_zero();
            return E_DEC_OK;
        }
    } else {
        // As in MySQL, this branch does not work for Ceiling and Floor, whose callers use scale 0 only.
        let pos = (frac0 * DIG_PER_DEC1 - scale - 1) as usize;
        let mut x = to.buf[buf1 as usize] / POWERS10[pos];
        let y = x % 10;
        if y > round_digit || round_digit == 5 && y == 5 && (mode == DecimalRoundMode::HalfUp || (x / 10) & 1 != 0) {
            x += 10;
        }
        to.buf[buf1 as usize] = POWERS10[pos].wrapping_mul(x - y);
    }
    // Rounding 1.5e9 to 2.0e9 has to clear the word behind.
    if frac0 < frac1 {
        let buf = if scale == 0 && intg0 == 0 { 1 } else { intg0 + frac0 };
        to.buf[buf as usize..].fill(0);
    }
    if to.buf[buf1 as usize] >= DIG_BASE {
        let mut carry = 1;
        to.buf[buf1 as usize] -= DIG_BASE;
        while carry != 0 && buf1 > 0 {
            buf1 -= 1;
            to.buf[buf1 as usize] = add(to.buf[buf1 as usize], 0, &mut carry);
        }
        if carry != 0 {
            // One more word is needed in front.
            if frac0 + intg0 >= LEN {
                frac0 -= 1;
                scale = frac0 * DIG_PER_DEC1;
                error = E_DEC_TRUNCATED;
            }
            buf1 = intg0 + frac0.max(0);
            while buf1 > 0 {
                if buf1 < LEN {
                    to.buf[buf1 as usize] = to.buf[buf1 as usize - 1];
                } else {
                    error = E_DEC_OVERFLOW;
                }
                buf1 -= 1;
            }
            to.buf[0] = 1;
            if to.intg < LEN * DIG_PER_DEC1 {
                to.intg += 1;
            } else {
                error = E_DEC_OVERFLOW;
            }
        }
    } else {
        while to.buf[buf1 as usize] == 0 {
            if buf1 == 0 {
                to.intg = 1;
                to.frac = scale.max(0);
                to.sign = false;
                to.buf[..(frac0 + 1).clamp(0, LEN) as usize].fill(0);
                return E_DEC_OK;
            }
            buf1 -= 1;
        }
    }
    // 999.9 -> 1000 has one more integer digit.
    let first_dig = to.intg % DIG_PER_DEC1;
    if first_dig != 0 && to.buf[buf1 as usize] >= POWERS10[first_dig as usize] {
        to.intg += 1;
    }
    to.frac = scale.max(0);
    error
}

fn do_add(from1: &MyDecimal, from2: &MyDecimal, to: &mut MyDecimal) -> i32 {
    let mut intg1 = round_up(from1.intg);
    let mut intg2 = round_up(from2.intg);
    let mut frac1 = round_up(from1.frac);
    let mut frac2 = round_up(from2.frac);
    let mut frac0 = frac1.max(frac2);
    let mut intg0 = intg1.max(intg2);

    // Is one more word needed for a carry?
    let x = match intg1.cmp(&intg2) {
        std::cmp::Ordering::Greater => from1.buf[0],
        std::cmp::Ordering::Less => from2.buf[0],
        std::cmp::Ordering::Equal => from1.buf[0] + from2.buf[0],
    };
    if x > DIG_MAX - 1 {
        intg0 += 1;
        to.buf[0] = 0;
    }
    let error = fix_intg_frac_error(&mut intg0, &mut frac0);
    if error == E_DEC_OVERFLOW {
        max_decimal(LEN * DIG_PER_DEC1, 0, to);
        return error;
    }
    let mut buf0 = (intg0 + frac0) as usize;
    to.sign = from1.sign;
    to.frac = from1.frac.max(from2.frac);
    to.intg = intg0 * DIG_PER_DEC1;
    if error != E_DEC_OK {
        to.frac = to.frac.min(frac0 * DIG_PER_DEC1);
        frac1 = frac1.min(frac0);
        frac2 = frac2.min(frac0);
        intg1 = intg1.min(intg0);
        intg2 = intg2.min(intg0);
    }

    // `a` has the longer fraction.
    let (a, b, intg_a, frac_a, intg_b, frac_b) = if frac1 > frac2 {
        (from1, from2, intg1, frac1, intg2, frac2)
    } else {
        (from2, from1, intg2, frac2, intg1, frac1)
    };
    let mut buf1 = (intg_a + frac_a) as usize;
    let mut buf2 = (intg_b + frac_b) as usize;
    let stop = (intg_a + frac_b) as usize;
    let stop2 = (intg_a - intg_b).max(0) as usize;
    while buf1 > stop {
        buf0 -= 1;
        buf1 -= 1;
        to.buf[buf0] = a.buf[buf1];
    }
    let mut carry = 0;
    while buf1 > stop2 {
        buf0 -= 1;
        buf1 -= 1;
        buf2 -= 1;
        to.buf[buf0] = add(a.buf[buf1], b.buf[buf2], &mut carry);
    }
    let (longer, mut buf1) = if intg1 > intg2 {
        (from1, (intg1 - intg2) as usize)
    } else {
        (from2, (intg2 - intg1) as usize)
    };
    while buf1 > 0 {
        buf0 -= 1;
        buf1 -= 1;
        to.buf[buf0] = add(longer.buf[buf1], 0, &mut carry);
    }
    if carry != 0 {
        to.buf[buf0 - 1] = 1;
    }
    error
}

/// The words of a number between its zeros at both ends, as `do_sub` and `decimal_cmp` see them.
struct Span {
    start: usize,
    intg: i32,
    frac: i32,
}

/// Compares the absolute values. The spans are what the subtraction starts from.
#[inline(always)]
fn compare_abs(from1: &MyDecimal, from2: &MyDecimal) -> (std::cmp::Ordering, Span, Span) {
    let span = |d: &MyDecimal| {
        let mut start = 0;
        let intg = round_up(d.intg) as usize;
        while start < intg && d.buf[start] == 0 {
            start += 1;
        }
        Span {
            start,
            intg: (intg - start) as i32,
            frac: round_up(d.frac),
        }
    };
    let mut s1 = span(from1);
    let mut s2 = span(from2);
    let mut order = s1.intg.cmp(&s2.intg);
    if order.is_eq() {
        fn trim<'a>(d: &'a MyDecimal, s: &mut Span) -> &'a [i32] {
            while s.intg + s.frac > 0 && d.buf[s.start + (s.intg + s.frac) as usize - 1] == 0 {
                s.frac -= 1;
            }
            &d.buf[s.start..s.start + (s.intg + s.frac) as usize]
        }
        // Words are not negative, and at a common start the longer of two equal ones is larger, as slices compare.
        order = trim(from1, &mut s1).cmp(trim(from2, &mut s2));
    }
    (order, s1, s2)
}

fn do_sub(from1: &MyDecimal, from2: &MyDecimal, to: &mut MyDecimal) -> i32 {
    let (order, mut s1, mut s2) = compare_abs(from1, from2);
    let (mut from1, mut from2) = (from1, from2);
    to.sign = from1.sign;
    match order {
        std::cmp::Ordering::Equal => {
            to.set_zero();
            return E_DEC_OK;
        }
        std::cmp::Ordering::Less => {
            std::mem::swap(&mut from1, &mut from2);
            std::mem::swap(&mut s1, &mut s2);
            to.sign = !to.sign;
        }
        std::cmp::Ordering::Greater => {}
    }
    let mut intg1 = s1.intg;
    let mut intg2 = s2.intg;
    let mut frac1 = s1.frac;
    let mut frac2 = s2.frac;
    let mut frac0 = round_up(from1.frac).max(round_up(from2.frac));
    let error = fix_intg_frac_error(&mut intg1, &mut frac0);
    let mut buf0 = (intg1 + frac0) as usize;
    to.frac = from1.frac.max(from2.frac);
    to.intg = intg1 * DIG_PER_DEC1;
    if error != E_DEC_OK {
        to.frac = to.frac.min(frac0 * DIG_PER_DEC1);
        frac1 = frac1.min(frac0);
        frac2 = frac2.min(frac0);
        intg2 = intg2.min(intg1);
    }
    let mut carry = 0;
    let mut buf1 = s1.start + (intg1 + frac1) as usize;
    let mut buf2 = s2.start + (intg2 + frac2) as usize;
    let mut put = |x: i32| {
        buf0 -= 1;
        to.buf[buf0] = x;
    };
    for _ in 0..frac0 - frac1.max(frac2) {
        put(0);
    }
    if frac1 > frac2 {
        for _ in 0..frac1 - frac2 {
            buf1 -= 1;
            put(from1.buf[buf1]);
        }
    } else {
        for _ in 0..frac2 - frac1 {
            buf2 -= 1;
            put(sub(0, from2.buf[buf2], &mut carry));
        }
    }
    while buf2 > s2.start {
        buf1 -= 1;
        buf2 -= 1;
        put(sub(from1.buf[buf1], from2.buf[buf2], &mut carry));
    }
    while carry != 0 && buf1 > s1.start {
        buf1 -= 1;
        put(sub(from1.buf[buf1], 0, &mut carry));
    }
    while buf1 > s1.start {
        buf1 -= 1;
        put(from1.buf[buf1]);
    }
    to.buf[..buf0].fill(0);
    error
}

/// The number of integer digits, leading zeros not counted.
pub fn decimal_intg(from: &MyDecimal) -> i32 {
    remove_leading_zeroes(from).1
}

pub fn decimal_add(from1: &MyDecimal, from2: &MyDecimal, to: &mut MyDecimal) -> i32 {
    if from1.sign == from2.sign {
        do_add(from1, from2, to)
    } else {
        do_sub(from1, from2, to)
    }
}

pub fn decimal_sub(from1: &MyDecimal, from2: &MyDecimal, to: &mut MyDecimal) -> i32 {
    if from1.sign == from2.sign {
        do_sub(from1, from2, to)
    } else {
        do_add(from1, from2, to)
    }
}

pub fn decimal_cmp(from1: &MyDecimal, from2: &MyDecimal) -> std::cmp::Ordering {
    if from1.sign == from2.sign {
        let order = compare_abs(from1, from2).0;
        if from1.sign { order.reverse() } else { order }
    } else {
        // No decimal is a negative zero: see string2decimal().
        from2.sign.cmp(&from1.sign)
    }
}

#[inline]
pub fn decimal_is_zero(from: &MyDecimal) -> bool {
    from.buf[..(round_up(from.intg) + round_up(from.frac)) as usize]
        .iter()
        .all(|&w| w == 0)
}

pub fn decimal_mul(from1: &MyDecimal, from2: &MyDecimal, to: &mut MyDecimal) -> i32 {
    if decimal_is_zero(from1) || decimal_is_zero(from2) {
        to.set_zero();
        return E_DEC_OK;
    }
    let (start_1, digits1) = remove_leading_zeroes(from1);
    let (start_2, digits2) = remove_leading_zeroes(from2);
    let mut intg1 = round_up(digits1);
    let mut intg2 = round_up(digits2);
    let mut frac1 = round_up(from1.frac);
    let mut frac2 = round_up(from2.frac);
    let mut intg0 = round_up(digits1 + digits2);
    let mut frac0 = frac1 + frac2;
    let buf1 = start_1 as i32 + intg1;
    let buf2 = start_2 as i32 + intg2;

    let mut iii = intg0;
    let mut jjj = frac0;
    let error = fix_intg_frac_error(&mut intg0, &mut frac0);
    to.sign = from1.sign != from2.sign;
    to.frac = (from1.frac + from2.frac).min(DECIMAL_NOT_SPECIFIED);
    to.intg = intg0 * DIG_PER_DEC1;
    if error != E_DEC_OK {
        to.frac = to.frac.min(frac0 * DIG_PER_DEC1);
        to.intg = to.intg.min(intg0 * DIG_PER_DEC1);
        if iii > intg0 {
            // The integer part is cut.
            iii -= intg0;
            jjj = iii >> 1;
            intg1 -= jjj;
            intg2 -= iii - jjj;
            frac1 = 0;
            frac2 = 0;
        } else {
            jjj -= frac0;
            iii = jjj >> 1;
            if frac1 <= frac2 {
                frac1 -= iii;
                frac2 -= jjj - iii;
            } else {
                frac2 -= iii;
                frac1 -= jjj - iii;
            }
        }
    }
    let mut start0 = intg0 + frac0 - 1;
    let start2 = buf2 + frac2 - 1;
    let stop1 = buf1 - intg1;
    let stop2 = buf2 - intg2;
    to.buf[..(intg0 + frac0) as usize].fill(0);

    let mut b1 = buf1 + frac1 - 1;
    while b1 >= stop1 {
        let mut carry = 0;
        let mut buf0 = start0;
        let mut b2 = start2;
        let factor = from1.buf[b1 as usize] as i64;
        while b2 >= stop2 {
            let p = factor * from2.buf[b2 as usize] as i64;
            let hi = (p / DIG_BASE as i64) as i32;
            let lo = (p - hi as i64 * DIG_BASE as i64) as i32;
            to.buf[buf0 as usize] = add2(to.buf[buf0 as usize], lo, &mut carry);
            carry += hi;
            b2 -= 1;
            buf0 -= 1;
        }
        if carry != 0 {
            if buf0 < 0 {
                return E_DEC_OVERFLOW;
            }
            to.buf[buf0 as usize] = add2(to.buf[buf0 as usize], 0, &mut carry);
        }
        buf0 -= 1;
        while carry != 0 {
            if buf0 < 0 {
                return E_DEC_OVERFLOW;
            }
            to.buf[buf0 as usize] = add(to.buf[buf0 as usize], 0, &mut carry);
            buf0 -= 1;
        }
        b1 -= 1;
        start0 -= 1;
    }

    // -0.000
    if to.sign && to.buf[..(intg0 + frac0) as usize].iter().all(|&w| w == 0) {
        to.set_zero();
    }
    let mut lead = 0;
    let mut d_to_move = intg0 + round_up(to.frac);
    while to.buf[lead] == 0 && to.intg > DIG_PER_DEC1 {
        lead += 1;
        to.intg -= DIG_PER_DEC1;
        d_to_move -= 1;
    }
    if lead > 0 {
        to.buf
            .copy_within(lead..(lead + d_to_move as usize).min(DECIMAL_BUFF_LENGTH), 0);
    }
    error
}

/// Knuth's algorithm D (4.3.1), without a copy of the divisor: only its first word is normalized, for the guess.
/// `is_mod` asks for the remainder instead of the quotient.
fn do_div_mod(from1: &MyDecimal, from2: &MyDecimal, to: &mut MyDecimal, is_mod: bool, mut scale_incr: i32) -> i32 {
    let frac1 = round_up(from1.frac) * DIG_PER_DEC1;
    let mut prec1 = from1.intg + frac1;
    let frac2 = round_up(from2.frac) * DIG_PER_DEC1;
    let mut prec2 = from2.intg + frac2;
    let mut error = E_DEC_OK;

    let strip = |d: &MyDecimal, prec: &mut i32| {
        let mut buf = 0;
        let mut i = (*prec - 1) % DIG_PER_DEC1 + 1;
        while *prec > 0 && d.buf[buf] == 0 {
            *prec -= i;
            i = DIG_PER_DEC1;
            buf += 1;
        }
        if *prec > 0 {
            *prec -= count_leading_zeroes((*prec - 1) % DIG_PER_DEC1, d.buf[buf]);
        }
        buf
    };
    let buf2 = strip(from2, &mut prec2);
    if prec2 <= 0 {
        return E_DEC_DIV_ZERO;
    }
    let buf1 = strip(from1, &mut prec1);
    if prec1 <= 0 {
        to.set_zero();
        return E_DEC_OK;
    }

    // Widening the fractions to whole words has added some of the places asked for.
    scale_incr = (scale_incr - (frac1 - from1.frac + frac2 - from2.frac)).max(0);

    let mut dintg = (prec1 - frac1) - (prec2 - frac2) + (from1.buf[buf1] >= from2.buf[buf2]) as i32;
    let mut intg0;
    if dintg < 0 {
        dintg /= DIG_PER_DEC1;
        intg0 = 0;
    } else {
        intg0 = round_up(dintg);
    }
    let mut frac0;
    if is_mod {
        to.sign = from1.sign;
        to.frac = from1.frac.max(from2.frac);
        frac0 = 0;
    } else {
        frac0 = round_up(frac1 + frac2 + scale_incr);
        error = fix_intg_frac_error(&mut intg0, &mut frac0);
        to.sign = from1.sign != from2.sign;
        to.intg = intg0 * DIG_PER_DEC1;
        to.frac = frac0 * DIG_PER_DEC1;
    }
    let mut buf0 = 0;
    let stop0 = intg0 + frac0;
    if !is_mod {
        while dintg < 0 && buf0 < LEN {
            to.buf[buf0 as usize] = 0;
            buf0 += 1;
            dintg += 1;
        }
    }

    // Enough for the largest operands and div_precision_increment.
    let mut tmp1 = [0i32; 64];
    let i = round_up(prec1) as usize;
    tmp1[..i].copy_from_slice(&from1.buf[buf1..buf1 + i]);

    let mut start1 = 0usize;
    let mut len2 = round_up(prec2) as usize - 1;
    while from2.buf[buf2 + len2] == 0 {
        len2 -= 1;
    }
    let divisor = &from2.buf[buf2..=buf2 + len2];
    let d0 = divisor[0] as i64;
    let base = DIG_BASE as i64;
    let norm_factor = base / (d0 + 1);
    let mut norm2 = norm_factor * d0;
    if len2 > 0 {
        norm2 += norm_factor * divisor[1] as i64 / base;
    }
    let mut dcarry = 0;
    if tmp1[0] < divisor[0] {
        dcarry = tmp1[0];
        start1 = 1;
    }

    while buf0 < stop0 {
        let mut guess = 0i64;
        if dcarry != 0 || tmp1[start1] >= divisor[0] {
            // D3: make a guess.
            let x = tmp1[start1] as i64 + dcarry as i64 * base;
            let y = tmp1[start1 + 1] as i64;
            guess = ((norm_factor * x + norm_factor * y / base) / norm2).min(base - 1);
            if len2 > 0 {
                let d1 = divisor[1] as i64;
                for _ in 0..2 {
                    if d1 * guess > (x - guess * d0) * base + y {
                        guess -= 1;
                    }
                }
            }
            // D4: multiply and subtract.
            let mut carry = 0;
            for (i, &d) in divisor.iter().enumerate().rev() {
                let x = guess * d as i64;
                let hi = (x / base) as i32;
                let lo = (x - hi as i64 * base) as i32;
                tmp1[start1 + i] = sub2(tmp1[start1 + i], lo, &mut carry);
                carry += hi;
            }
            // D5, D6: check the remainder, correct the guess.
            if dcarry < carry {
                guess -= 1;
                carry = 0;
                for (i, &d) in divisor.iter().enumerate().rev() {
                    tmp1[start1 + i] = add(tmp1[start1 + i], d, &mut carry);
                }
            }
        }
        if !is_mod {
            to.buf[buf0 as usize] = guess as i32;
        }
        dcarry = tmp1[start1];
        start1 += 1;
        buf0 += 1;
    }

    if is_mod {
        // The remainder is in tmp1, without the leading zeros the dividend had.
        if dcarry != 0 {
            start1 -= 1;
            tmp1[start1] = dcarry;
        }
        let mut buf0 = 0usize;
        dintg = (prec1 - frac1) - start1 as i32 * DIG_PER_DEC1;
        intg0 = if dintg < 0 {
            dintg / DIG_PER_DEC1
        } else {
            round_up(dintg)
        };
        frac0 = round_up(to.frac);
        error = E_DEC_OK;
        if frac0 == 0 && intg0 == 0 {
            to.set_zero();
            return E_DEC_OK;
        }
        let mut stop1 = start1 as i32 + frac0 + intg0;
        if intg0 <= 0 {
            if -intg0 >= LEN {
                to.set_zero();
                return E_DEC_TRUNCATED;
            }
            frac0 += intg0;
            to.intg = 0;
            while intg0 < 0 {
                to.buf[buf0] = 0;
                buf0 += 1;
                intg0 += 1;
            }
            intg0 = 1; // the loop of MySQL counts one further
        } else {
            to.intg = (intg0 * DIG_PER_DEC1).min(from2.intg);
        }
        if intg0 + frac0 > LEN {
            stop1 -= frac0 + intg0 - LEN;
            frac0 = LEN - intg0;
            to.frac = frac0 * DIG_PER_DEC1;
            error = E_DEC_TRUNCATED;
        }
        while (start1 as i32) < stop1 {
            to.buf[buf0] = tmp1[start1];
            buf0 += 1;
            start1 += 1;
        }
    }
    if decimal_is_zero(to) {
        to.set_zero(); // "0" rather than "0.000000"
    } else {
        let (start, intg) = remove_leading_zeroes(to);
        to.intg = intg;
        if start != 0 {
            let words = (round_up(to.intg) + round_up(to.frac)) as usize;
            to.buf.copy_within(start..start + words, 0);
        }
    }
    error
}

/// `scale_incr`: how many places behind the point the quotient gets more than the operands have.
pub fn decimal_div(from1: &MyDecimal, from2: &MyDecimal, to: &mut MyDecimal, scale_incr: i32) -> i32 {
    do_div_mod(from1, from2, to, false, scale_incr)
}

/// The remainder has the sign of `from1`; neither operand needs to be an integer.
pub fn decimal_mod(from1: &MyDecimal, from2: &MyDecimal, to: &mut MyDecimal) -> i32 {
    do_div_mod(from1, from2, to, true, 0)
}
