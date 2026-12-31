// Copyright (c) 2007, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, strings/dtoa.cc, which incorporates work covered by the following notice:
//
// The author of this software is David M. Gay.
// Copyright (c) 1991, 2000, 2001 by Lucent Technologies.
// Permission to use, copy, modify, and distribute this software for any purpose without fee is hereby granted, provided
// that this entire notice is included in all copies of any software which is or includes a copy or modification of this
// software and in all copies of the supporting documentation for such software.
// THIS SOFTWARE IS BEING PROVIDED "AS IS", WITHOUT ANY EXPRESS OR IMPLIED WARRANTY. IN PARTICULAR, NEITHER THE AUTHOR
// NOR LUCENT MAKES ANY REPRESENTATION OR WARRANTY OF ANY KIND CONCERNING THE MERCHANTABILITY OF THIS SOFTWARE OR ITS
// FITNESS FOR ANY PARTICULAR PURPOSE.

//! Doubles to text and back, with the digits MySQL prints.
//!
//! Printing is a port: which digits come out depends on the path taken (for the smallest numbers even wrongly rounded
//! ones). Reading takes the digits MySQL takes (not all of a long fraction) and leaves the correct rounding, which both
//! guarantee, to the standard library.

use std::cmp::Ordering;

pub const DECIMAL_MAX_SCALE: i32 = 30;
pub const DECIMAL_NOT_SPECIFIED: i32 = DECIMAL_MAX_SCALE + 1;
/// Enough for any `my_fcvt` with a precision below `DECIMAL_NOT_SPECIFIED`.
pub const FLOATING_POINT_BUFFER: usize = 311 + DECIMAL_NOT_SPECIFIED as usize;
const DBL_DIG: i32 = 15;
const FLT_DIG: i32 = 6;
/// Numbers of more integer digits than this are printed with an exponent.
pub const MAX_DECPT_FOR_F_FORMAT: i32 = DBL_DIG;
/// The widest field that `my_gcvt` needs.
pub const MY_GCVT_MAX_FIELD_WIDTH: usize = (DBL_DIG + 4 + MAX_DECPT_FOR_F_FORMAT) as usize;

/// The type of the number given to `my_gcvt`: a float gets no more digits than it has.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GcvtArg {
    Float,
    Double,
}

/// Appends to a slice, dropping what is behind the end.
struct Out<'a> {
    to: &'a mut [u8],
    len: usize,
}

impl Out<'_> {
    fn put(&mut self, c: u8) {
        if let Some(b) = self.to.get_mut(self.len) {
            *b = c;
            self.len += 1;
        }
    }
}

fn my_fcvt_internal(x: f64, precision: i32, shorten: bool, to: &mut [u8]) -> (usize, bool) {
    debug_assert!((0..DECIMAL_NOT_SPECIFIED).contains(&precision));
    let Some(d) = dtoa(x, true, precision) else {
        to[0] = b'0';
        return (1, true);
    };
    let (len, decpt) = (d.len as i32, d.decpt);
    let mut dst = Out { to, len: 0 };
    if d.sign {
        dst.put(b'-');
    }
    if decpt <= 0 {
        dst.put(b'0');
        dst.put(b'.');
        for _ in decpt..0 {
            dst.put(b'0');
        }
    }
    for (i, &c) in (1..).zip(d.digits()) {
        dst.put(c);
        if i == decpt && i < len {
            dst.put(b'.');
        }
    }
    for _ in len..decpt {
        dst.put(b'0');
    }
    if precision > 0 && !shorten {
        if len <= decpt {
            dst.put(b'.');
        }
        for _ in 0..precision - (len - decpt).max(0) {
            dst.put(b'0');
        }
    }
    (dst.len, false)
}

/// As `sprintf("%.*f")`; returns the length, and true for an infinity or NaN, which is printed as `0`. The buffer has
/// `FLOATING_POINT_BUFFER` bytes.
pub fn my_fcvt(x: f64, precision: i32, to: &mut [u8]) -> (usize, bool) {
    my_fcvt_internal(x, precision, false, to)
}

/// `my_fcvt` without zeros at the end.
pub fn my_fcvt_no_trailing_zero(x: f64, precision: i32, to: &mut [u8]) -> (usize, bool) {
    my_fcvt_internal(x, precision, true, to)
}

/// `my_fcvt` with the fewest digits that read back as `x`.
pub fn my_fcvt_compact(x: f64, to: &mut [u8]) -> (usize, bool) {
    my_fcvt_internal(x, 17, true, to)
}

/// Prints `x` with as many digits as `width` characters allow, with or without an exponent, whichever keeps more.
/// Returns the length, and true if the number is no number (`0` is printed) or did not fit.
pub fn my_gcvt(x: f64, arg: GcvtArg, width: usize, to: &mut [u8]) -> (usize, bool) {
    debug_assert!(width > 0);
    let mut dst = Out {
        to: &mut to[..width],
        len: 0,
    };
    let mut width = width as i32;
    if x < 0.0 {
        width -= 1;
    }
    let Some(mut d) = dtoa(
        x,
        false,
        if arg == GcvtArg::Double {
            width
        } else {
            width.min(FLT_DIG)
        },
    ) else {
        dst.put(b'0');
        return (1, true);
    };
    let mut error = false;
    let len = d.len as i32;
    let mut decpt = d.decpt;

    // The digits of the exponent.
    let exp_len = 1 + (decpt >= 101 || decpt <= -99) as i32 + (decpt >= 11 || decpt <= -9) as i32;
    let have_space = (if decpt <= 0 {
        len - decpt + 2
    } else if decpt < len {
        len + 1
    } else {
        decpt
    }) <= width;
    // Without an exponent no digit would fit, with one it does.
    let force_e_format = decpt <= 0 && width <= 2 - decpt && width >= 3 + exp_len;

    if (have_space
        || (decpt <= width && (decpt >= -1 || decpt == -2 && (len > 1 || !force_e_format))) && !force_e_format)
        && (!have_space || decpt > -MAX_DECPT_FOR_F_FORMAT && (decpt <= MAX_DECPT_FOR_F_FORMAT || len > decpt))
    {
        width -= (decpt < len) as i32 + if decpt <= 0 { 1 - decpt } else { 0 };
        if width < len {
            if width < decpt {
                error = true;
                width = decpt;
            }
            d = dtoa(x, true, width - decpt).unwrap_or(d);
            decpt = d.decpt;
        }
        if d.len == 0 {
            dst.put(b'0');
            return (dst.len, error);
        }
        if d.sign {
            dst.put(b'-');
        }
        if decpt <= 0 {
            dst.put(b'0');
            dst.put(b'.');
            for _ in decpt..0 {
                dst.put(b'0');
            }
            decpt = decpt.min(0);
        }
        let len = d.len as i32;
        for (i, &c) in (1..).zip(d.digits()) {
            dst.put(c);
            if i == decpt && i < len {
                dst.put(b'.');
            }
        }
        for _ in len..decpt {
            dst.put(b'0');
        }
    } else {
        decpt -= 1;
        let decpt_sign = decpt < 0;
        if decpt_sign {
            decpt = -decpt;
            width -= 1;
        }
        width -= 1 + exp_len;
        if len > 1 {
            width -= 1;
        }
        if width <= 0 {
            error = true;
            width = 0;
        }
        if width < len {
            d = dtoa(x, false, width).unwrap_or(d);
            decpt = (d.decpt - 1).abs();
        }
        if d.sign {
            dst.put(b'-');
        }
        dst.put(d.buf[0]);
        if d.len > 1 {
            dst.put(b'.');
            for &c in &d.digits()[1..] {
                dst.put(c);
            }
        }
        dst.put(b'e');
        if decpt_sign {
            dst.put(b'-');
        }
        if decpt >= 100 {
            dst.put(b'0' + (decpt / 100) as u8);
            decpt %= 100;
            dst.put(b'0' + (decpt / 10) as u8);
        } else if decpt >= 10 {
            dst.put(b'0' + (decpt / 10) as u8);
        }
        dst.put(b'0' + (decpt % 10) as u8);
    }
    (dst.len, error)
}

/// What `my_strtod` read.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Strtod {
    /// The number; after an overflow the largest one of its sign.
    pub value: f64,
    /// Where reading stopped; 0 if there was no number.
    pub end: usize,
    /// The number is too large. One that is too small is 0, without an error.
    pub overflow: bool,
}

pub fn my_strtod(str: &[u8]) -> Strtod {
    const NONE: Strtod = Strtod {
        value: 0.0,
        end: 0,
        overflow: false,
    };
    let end = str.len();
    let at = |s: usize| str.get(s).copied().unwrap_or(0);
    let is_digit = |s: usize| at(s).is_ascii_digit();
    let mut s = 0;
    while matches!(at(s), b'\t'..=b'\r' | b' ') {
        s += 1;
    }
    let sign = at(s) == b'-';
    if sign || at(s) == b'+' {
        s += 1;
    }
    if s >= end {
        return NONE;
    }
    let done = |value: f64, end: usize| Strtod {
        value: if sign { -value } else { value },
        end,
        overflow: false,
    };

    let nz0 = at(s) == b'0';
    while at(s) == b'0' {
        s += 1;
    }
    if s >= end {
        return done(0.0, s);
    }
    let mut s0 = s;
    while is_digit(s) {
        s += 1;
    }
    let mut nd = s - s0; // digits taken
    let mut nd0 = nd; // of these, before the point
    let mut nf = 0; // of these, behind it
    let mut nz = 0; // zeros behind the last digit taken
    if at(s) == b'.' {
        s += 1;
        let mut fraction = true;
        if nd == 0 {
            while at(s) == b'0' {
                s += 1;
                nz += 1;
            }
            fraction = is_digit(s);
            if fraction {
                s0 = s;
                nf = nz;
                nz = 0;
            }
        }
        while fraction && is_digit(s) {
            // Later digits do not count, only an exponent behind them does.
            if !(nd > 0 && nz > f64::MAX_10_EXP) && nd < 2 * DBL_DIG as usize {
                nz += 1;
                if at(s) != b'0' {
                    nf += nz;
                    nd += nz as usize;
                    nz = 0;
                }
            }
            s += 1;
        }
    }
    let mut e = 0i32;
    if at(s) | 0x20 == b'e' {
        if nd == 0 && nz == 0 && !nz0 {
            return NONE;
        }
        let s00 = s;
        s += 1;
        let esign = at(s) == b'-';
        if esign || at(s) == b'+' {
            s += 1;
        }
        if is_digit(s) {
            while at(s) == b'0' {
                s += 1;
            }
            // As in MySQL, reading stops where one more digit would not fit in an i32.
            if is_digit(s) {
                let s1 = s;
                let mut l = (at(s) - b'0') as i32;
                s += 1;
                while is_digit(s) && l < (i32::MAX - 255) / 10 {
                    l = 10 * l + (at(s) - b'0') as i32;
                    s += 1;
                }
                e = if s - s1 > 8 || l > 19999 { 19999 } else { l };
                if esign {
                    e = -e;
                }
            }
        } else {
            s = s00;
        }
    }
    if nd == 0 {
        return if nz == 0 && !nz0 { NONE } else { done(0.0, s) };
    }
    e -= nf;
    if nd0 == 0 {
        nd0 = nd;
    }

    let mut stack = [0u8; 80];
    let mut heap = Vec::new();
    let text = if nd <= 64 {
        &mut stack[..]
    } else {
        heap.resize(nd + 16, 0);
        &mut heap[..]
    };
    text[..nd0].copy_from_slice(&str[s0..s0 + nd0]);
    text[nd0..nd].copy_from_slice(&str[s0 + nd0 + (nd > nd0) as usize..][..nd - nd0]);
    text[nd] = b'e';
    let len = nd + 1 + crate::int2str::llstr(e as i64, &mut text[nd + 1..]);
    let value: f64 = std::str::from_utf8(&text[..len])
        .ok()
        .and_then(|t| t.parse().ok())
        .unwrap_or(0.0);
    if value.is_infinite() {
        return Strtod {
            value: if sign { -f64::MAX } else { f64::MAX },
            end: s,
            overflow: true,
        };
    }
    done(value, s)
}

const P: i32 = 53;
const BIAS: i32 = 1023;
const TEN_PMAX: i32 = 22;
const QUICK_MAX: i32 = 14;
const INT_MAX: i32 = 14;
const FRAC_MASK: u64 = (1 << 52) - 1;
static TENS: [f64; 23] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16, 1e17, 1e18, 1e19, 1e20,
    1e21, 1e22,
];
static BIGTENS: [f64; 5] = [1e16, 1e32, 1e64, 1e128, 1e256];

/// The words of a number, least significant first. A double times a power of ten, as `dtoa` forms them, has fewer than
/// 1280 bits, so the length is fixed.
#[derive(Clone, Copy)]
struct Bigint {
    wds: usize,
    x: [u32; Bigint::MAX],
}

/// The powers of five 5^4, 5^8 ... 5^256.
static P5: [&[u32]; 7] = [
    &[625],
    &[390625],
    &[2264035265, 35],
    &[2242703233, 762134875, 1262],
    &[3211403009, 1849224548, 3668416493, 3913284084, 1593091],
    &[
        781532673, 64985353, 253049085, 594863151, 3553621484, 3288652808, 3167596762, 2788392729, 3911132675, 590,
    ],
    &[
        2553183233, 3201533787, 3638140786, 303378311, 1809731782, 3477761648, 3583367183, 649228654, 2915460784,
        487929380, 1011012442, 1677677582, 3428152256, 1710878487, 1438394610, 2161952759, 4100910556, 1608314830,
        349175,
    ],
];

impl Bigint {
    const MAX: usize = 44;

    fn new(i: u32) -> Bigint {
        let mut b = Bigint {
            wds: 1,
            x: [0; Bigint::MAX],
        };
        b.x[0] = i;
        b
    }

    fn words(&self) -> &[u32] {
        &self.x[..self.wds]
    }

    fn is_zero(&self) -> bool {
        self.wds <= 1 && self.x[0] == 0
    }

    fn trim(&mut self) {
        while self.wds > 1 && self.x[self.wds - 1] == 0 {
            self.wds -= 1;
        }
    }

    fn mul_small(&mut self, m: u32) {
        let mut carry = 0;
        for x in &mut self.x[..self.wds] {
            let y = *x as u64 * m as u64 + carry;
            *x = y as u32;
            carry = y >> 32;
        }
        if carry != 0 {
            self.x[self.wds] = carry as u32;
            self.wds += 1;
        }
    }

    fn mult(&self, b: &[u32]) -> Bigint {
        let mut c = Bigint {
            wds: self.wds + b.len(),
            x: [0; Bigint::MAX],
        };
        for (i, &y) in b.iter().enumerate() {
            let mut carry = 0;
            for (xc, &x) in c.x[i..].iter_mut().zip(self.words()) {
                let z = x as u64 * y as u64 + *xc as u64 + carry;
                *xc = z as u32;
                carry = z >> 32;
            }
            c.x[i + self.wds] = carry as u32;
        }
        c.trim();
        c
    }

    /// Times 5^k.
    fn pow5mult(&mut self, k: i32) {
        if k & 3 != 0 {
            self.mul_small([5, 25, 125][(k & 3) as usize - 1]);
        }
        for (i, p5) in P5.iter().enumerate() {
            if (k >> (2 + i)) & 1 != 0 {
                *self = self.mult(p5);
            }
        }
        debug_assert!(k >> 9 == 0);
    }

    fn lshift(&mut self, k: i32) {
        let n = (k >> 5) as usize;
        let k = k & 31;
        let old = self.wds;
        self.wds += n + 1;
        for i in (0..self.wds).rev() {
            let hi = if i >= n && i - n < old { self.x[i - n] } else { 0 };
            let lo = if i > n { self.x[i - n - 1] } else { 0 };
            self.x[i] = if k == 0 { hi } else { hi << k | lo >> (32 - k) };
        }
        self.trim();
    }

    fn cmp(&self, b: &Bigint) -> Ordering {
        self.wds
            .cmp(&b.wds)
            .then_with(|| self.words().iter().rev().cmp(b.words().iter().rev()))
    }

    /// `self -= b * q`; `self` is not smaller.
    fn sub_mul(&mut self, b: &Bigint, q: u32) {
        let mut carry = 0;
        let mut borrow = 0;
        for i in 0..self.wds {
            let ys = if i < b.wds { b.x[i] as u64 * q as u64 } else { 0 } + carry;
            carry = ys >> 32;
            let y = (self.x[i] as u64).wrapping_sub(ys & 0xffff_ffff).wrapping_sub(borrow);
            borrow = y >> 32 & 1;
            self.x[i] = y as u32;
        }
        self.trim();
    }

    /// Divides by `s`, leaves the remainder, and returns the quotient, which is less than 10.
    fn quorem(&mut self, s: &Bigint) -> u8 {
        if self.wds < s.wds {
            return 0;
        }
        let mut q = self.x[s.wds - 1] / (s.x[s.wds - 1].wrapping_add(1));
        if q != 0 {
            self.sub_mul(s, q);
        }
        if self.cmp(s).is_ge() {
            q += 1;
            self.sub_mul(s, 1);
        }
        q as u8
    }
}

/// The digits of a double, and where its point stands behind the first digit.
#[derive(Clone, Copy)]
struct Digits {
    buf: [u8; 24],
    len: usize,
    decpt: i32,
    sign: bool,
}

impl Digits {
    fn digits(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    fn put(&mut self, digit: u8) {
        self.buf[self.len] = b'0' + digit;
        self.len += 1;
    }

    /// Adds one to the last digit. True if all were nines: then the number is a one, one place further left.
    fn bump_up(&mut self) -> bool {
        while self.len > 0 && self.buf[self.len - 1] == b'9' {
            self.len -= 1;
        }
        if self.len == 0 {
            self.put(1);
            return true;
        }
        self.buf[self.len - 1] += 1;
        false
    }

    fn strip_zeros(&mut self) {
        while self.len > 0 && self.buf[self.len - 1] == b'0' {
            self.len -= 1;
        }
    }

    fn at(mut self, k: i32) -> Digits {
        self.decpt = k + 1;
        self
    }
}

/// The fewest digits that read back as `dd`, but no more than `ndigits` digits (mode 4 of the original) or `ndigits`
/// places behind the point (mode 5: `past_point`). None for an infinity or NaN.
fn dtoa(dd: f64, past_point: bool, ndigits: i32) -> Option<Digits> {
    let mut out = Digits {
        buf: [0; 24],
        len: 0,
        decpt: 1,
        sign: dd.is_sign_negative(),
    };
    if !dd.is_finite() {
        return None;
    }
    let d = dd.abs();
    if d == 0.0 {
        out.put(0);
        return Some(out);
    }
    let bits = d.to_bits();
    let odd = bits & 1 != 0;

    // d = b * 2^be, b odd, of bbits bits.
    let de = (bits >> 52) as i32;
    let mantissa = bits & FRAC_MASK | if de != 0 { 1 << 52 } else { 0 };
    let tz = mantissa.trailing_zeros() as i32;
    let m = mantissa >> tz;
    let mut b = Bigint::new(m as u32);
    if m >> 32 != 0 {
        b.x[1] = (m >> 32) as u32;
        b.wds = 2;
    }
    let be = de.max(1) - BIAS - (P - 1) + tz;
    let bbits = 64 - m.leading_zeros() as i32;

    // An estimate of floor(log10(d)) that is never too small.
    let i = bbits + be - 1;
    let d2 = if de != 0 {
        f64::from_bits(bits & FRAC_MASK | (BIAS as u64) << 52)
    } else {
        // As the original does it, from the first 32 bits.
        ((mantissa << mantissa.leading_zeros()) >> 32) as f64 / (1u64 << 31) as f64
    };
    #[allow(clippy::approx_constant)]
    let ds = (d2 - 1.5) * 0.289529654602168 + 0.1760912590558 + i as f64 * 0.301029995663981;
    let mut k = ds.floor() as i32;
    let mut k_check = true;
    if (0..=TEN_PMAX).contains(&k) {
        if d < TENS[k as usize] {
            k -= 1;
        }
        k_check = false;
    }
    let j = bbits - i - 1;
    let (mut b2, mut s2) = if j >= 0 { (0, j) } else { (-j, 0) };
    let (b5, s5) = if k >= 0 {
        s2 += k;
        (0, k)
    } else {
        b2 -= k;
        (-k, 0)
    };

    let (mut ilim, ilim1) = if past_point {
        (ndigits + k + 1, ndigits + k)
    } else {
        (ndigits.max(1), ndigits.max(1))
    };

    if (0..=QUICK_MAX).contains(&ilim) {
        let quick = dtoa_quick(d, k, k_check, ilim, ilim1, ndigits, out);
        if quick.is_some() {
            return quick;
        }
    }

    // A small integer.
    if be >= 0 && k <= INT_MAX {
        let ds = TENS[k as usize];
        let mut u = d;
        let mut i = 1;
        loop {
            let l = (u / ds) as i32;
            u -= l as f64 * ds;
            out.put(l as u8);
            if u == 0.0 {
                break;
            }
            if i == ilim {
                u += u;
                if u > ds || u == ds && l & 1 != 0 {
                    k += out.bump_up() as i32;
                }
                break;
            }
            u *= 10.0;
            i += 1;
        }
        return Some(out.at(k));
    }

    let mut m2 = b2;
    let i = if de == 0 {
        be + (BIAS + (P - 1) - 1 + 1)
    } else {
        1 + P - bbits
    };
    b2 += i;
    s2 += i;
    let mut mhi = Bigint::new(1);
    if m2 > 0 && s2 > 0 {
        let i = m2.min(s2);
        b2 -= i;
        m2 -= i;
        s2 -= i;
    }
    if b5 > 0 {
        mhi.pow5mult(b5);
        b = mhi.mult(b.words());
    }
    let mut s = Bigint::new(1);
    if s5 > 0 {
        s.pow5mult(s5);
    }
    // A power of two: the next smaller double is nearer than the next larger one.
    let spec_case = bits & FRAC_MASK == 0 && de > 1;
    if spec_case {
        b2 += 1;
        s2 += 1;
    }
    // Shift so that the divisor has 4 leading zero bits, as quorem() needs.
    let top = if s5 != 0 {
        32 - s.x[s.wds - 1].leading_zeros() as i32
    } else {
        1
    };
    let mut i = (top + s2) & 31;
    if i != 0 {
        i = 32 - i;
    }
    i = match i {
        5.. => i - 4,
        4 => 0,
        _ => i + 28,
    };
    b2 += i;
    m2 += i;
    s2 += i;
    if b2 > 0 {
        b.lshift(b2);
    }
    if s2 > 0 {
        s.lshift(s2);
    }
    if k_check && b.cmp(&s).is_lt() {
        k -= 1;
        b.mul_small(10);
        mhi.mul_small(10);
        ilim = ilim1;
    }
    if ilim <= 0 && past_point {
        if ilim == 0 {
            s.mul_small(5);
            if b.cmp(&s).is_gt() {
                out.put(1);
                return Some(out.at(k + 1));
            }
        }
        return Some(out.at(-1 - ndigits));
    }
    if m2 > 0 {
        mhi.lshift(m2);
    }
    let mut mlo = mhi;
    if spec_case {
        mhi.lshift(1);
    }
    let mut dig;
    let mut i = 1;
    loop {
        dig = b.quorem(&s);
        // Do these digits read back as d already, as they are (j) or with the last one raised (j1)?
        let j = b.cmp(&mlo);
        let j1 = if s.cmp(&mhi).is_lt() {
            Ordering::Greater
        } else {
            let mut delta = s;
            delta.sub_mul(&mhi, 1);
            b.cmp(&delta)
        };
        if j1.is_eq() && !odd {
            if dig == 9 {
                out.put(9);
                k += out.bump_up() as i32;
            } else {
                out.put(dig + j.is_gt() as u8);
            }
            return Some(out.at(k));
        }
        if j.is_lt() || j.is_eq() && !odd {
            if !b.is_zero() && j1.is_gt() {
                b.lshift(1);
                let j1 = b.cmp(&s);
                if j1.is_gt() || j1.is_eq() && (b'0' + dig) & 1 != 0 {
                    out.put(dig);
                    k += out.bump_up() as i32;
                    return Some(out.at(k));
                }
            }
            out.put(dig);
            return Some(out.at(k));
        }
        out.put(dig);
        if j1.is_gt() {
            k += out.bump_up() as i32;
            return Some(out.at(k));
        }
        if i == ilim {
            break;
        }
        b.mul_small(10);
        mlo.mul_small(10);
        mhi.mul_small(10);
        i += 1;
    }
    // Round off the last digit.
    b.lshift(1);
    let j = b.cmp(&s);
    if j.is_gt() || j.is_eq() && dig & 1 != 0 {
        k += out.bump_up() as i32;
    } else {
        out.strip_zeros();
    }
    Some(out.at(k))
}

/// Tries floating-point arithmetic, for at most 14 digits; None if its error could reach a digit.
fn dtoa_quick(
    d: f64,
    mut k: i32,
    k_check: bool,
    mut ilim: i32,
    ilim1: i32,
    ndigits: i32,
    mut out: Digits,
) -> Option<Digits> {
    let mut u = d;
    let mut ieps = 2;
    if k > 0 {
        let mut ds = TENS[(k & 15) as usize];
        let mut j = k >> 4;
        if j & 16 != 0 {
            j &= 15;
            u /= BIGTENS[4];
            ieps += 1;
        }
        for bigten in BIGTENS {
            if j & 1 != 0 {
                ieps += 1;
                ds *= bigten;
            }
            j >>= 1;
        }
        u /= ds;
    } else if k < 0 {
        u *= TENS[(-k & 15) as usize];
        let mut j = -k >> 4;
        for bigten in BIGTENS {
            if j & 1 != 0 {
                ieps += 1;
                u *= bigten;
            }
            j >>= 1;
        }
    }
    if k_check && u < 1.0 && ilim > 0 {
        if ilim1 <= 0 {
            return None;
        }
        ilim = ilim1;
        k -= 1;
        u *= 10.0;
        ieps += 1;
    }
    let mut eps = (ieps as f64 * u + 7.0) / (1u64 << (P - 1)) as f64;
    if ilim == 0 {
        u -= 5.0;
        if u > eps {
            out.put(1);
            return Some(out.at(k + 1));
        }
        return if u < -eps { Some(out.at(-1 - ndigits)) } else { None };
    }
    eps = 0.5 / TENS[ilim as usize - 1] - eps;
    for _ in 0..ilim {
        let l = u as i32;
        u -= l as f64;
        out.put(l as u8);
        if u < eps {
            return Some(out.at(k));
        }
        if 1.0 - u < eps {
            k += out.bump_up() as i32;
            return Some(out.at(k));
        }
        eps *= 10.0;
        u *= 10.0;
    }
    None
}
