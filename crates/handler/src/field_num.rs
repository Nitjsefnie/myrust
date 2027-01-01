// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/field.cc (Field_num, Field_tiny to Field_longlong, Field_real, Field_new_decimal, Field_year).

//! Numbers in a record, and what is stored in a column of numbers.

use crate::field::{err_conv, only_end_space, truncated_wrong_value};
use crate::{DECIMAL_NOT_SPECIFIED, Field, FieldKind, MAX_DOUBLE_STR_LENGTH, MAX_FLOAT_STR_LENGTH, Record};
use crate::{TypeConversionStatus, TypeConversionStatus::*};
use mysys::MyDecimal;
use mysys::decimal::*;
use mysys::dtoa::{FLOATING_POINT_BUFFER, GcvtArg, my_fcvt, my_gcvt};
use mysys::my_decimal::*;
use mysys::my_strtoll10::{MY_ERRNO_EDOM, MY_ERRNO_ERANGE};
use mysys::my_time::YY_PART_YEAR;
use session::sql_time::ErrConvString;
use session::{CheckFields, Reported, Severity, Thd};
use std::cmp::Ordering;
use std::sync::LazyLock;
use strings::*;

/// `log_10`
static LOG_10: LazyLock<[f64; 309]> =
    LazyLock::new(|| std::array::from_fn(|n| format!("1e{n}").parse().expect("a number")));

/// The largest numbers of 64 bits that a double can be next to.
const LLONG_MAX_DOUBLE: f64 = 9223372036854774784.0;
const ULLONG_MAX_DOUBLE: f64 = 18446744073709549568.0;

const MIN_YEAR: i64 = 1901;
const MAX_YEAR: i64 = 2155;

/// A double as an integer as C++ makes one on x86, where a number out of range is the smallest.
fn to_longlong(nr: f64) -> i64 {
    if nr >= -(2f64.powi(63)) && nr < 2f64.powi(63) {
        nr as i64
    } else {
        i64::MIN
    }
}

/// `static_cast<longlong>` after the limits have been cut, as the integer types and those of bits take a double.
pub(crate) fn double_to_longlong_cut(nr: f64) -> i64 {
    if nr < i64::MIN as f64 {
        i64::MIN
    } else if nr > LLONG_MAX_DOUBLE {
        i64::MAX
    } else {
        nr as i64
    }
}

pub(crate) fn decimal_err_to_type_conv_status(err: i32) -> TypeConversionStatus {
    if err & E_DEC_OOM != 0 {
        ErrOom
    } else if err & (E_DEC_DIV_ZERO | E_DEC_BAD_NUM) != 0 {
        ErrBadValue
    } else if err & E_DEC_TRUNCATED != 0 {
        NoteTruncated
    } else if err & E_DEC_OVERFLOW != 0 {
        WarnOutOfRange
    } else {
        Ok
    }
}

/// The integer in the first bytes of `ptr`; an unsigned one comes as the bits of a `u64`.
#[inline]
pub(crate) fn int_at(kind: &FieldKind, unsigned: bool, ptr: &[u8]) -> i64 {
    match kind {
        FieldKind::Tiny if unsigned => ptr[0] as i64,
        FieldKind::Tiny => ptr[0] as i8 as i64,
        FieldKind::Year if ptr[0] == 0 => 0,
        FieldKind::Year => ptr[0] as i64 + 1900,
        FieldKind::Short if unsigned => u16::from_le_bytes([ptr[0], ptr[1]]) as i64,
        FieldKind::Short => i16::from_le_bytes([ptr[0], ptr[1]]) as i64,
        FieldKind::Medium if unsigned => u32::from_le_bytes([ptr[0], ptr[1], ptr[2], 0]) as i64,
        FieldKind::Medium => (i32::from_le_bytes([0, ptr[0], ptr[1], ptr[2]]) >> 8) as i64,
        FieldKind::Long if unsigned => u32::from_le_bytes(first(ptr)) as i64,
        FieldKind::Long => i32::from_le_bytes(first(ptr)) as i64,
        _ => i64::from_le_bytes(first(ptr)),
    }
}

#[inline]
pub(crate) fn first<const N: usize>(ptr: &[u8]) -> [u8; N] {
    *ptr.first_chunk().expect("the bytes of a value")
}

/// Storing in a number.
impl Field {
    #[inline]
    fn put(&self, row: &mut Record, bytes: &[u8]) {
        let at = self.offset as usize;
        row.buf[at..at + bytes.len()].copy_from_slice(bytes);
    }

    #[inline]
    fn put_int(&self, row: &mut Record, nr: i64) {
        let length = self.pack_length() as usize;
        self.put(row, &nr.to_le_bytes()[..length]);
    }

    /// The smallest and the largest value of an integer type; the largest unsigned one of 64 bits is -1.
    #[inline]
    fn int_limits(&self) -> (i64, i64) {
        let bits = self.pack_length() * 8;
        if self.is_unsigned() {
            (0, (u64::MAX >> (64 - bits)) as i64)
        } else {
            (i64::MIN >> (64 - bits), i64::MAX >> (64 - bits))
        }
    }

    pub(crate) fn num_store_int(
        &self,
        thd: &mut Thd,
        row: &mut Record,
        nr: i64,
        unsigned: bool,
    ) -> TypeConversionStatus {
        let (min, max) = self.int_limits();
        // A number with the highest bit is negative or very large.
        let huge = nr < 0 && unsigned;
        let (value, fits) = if self.is_unsigned() {
            if nr < 0 && !unsigned {
                (0, false)
            } else if nr as u64 > max as u64 {
                (max, false)
            } else {
                (nr, true)
            }
        } else if huge || nr > max {
            (max, false)
        } else if nr < min {
            (min, false)
        } else {
            (nr, true)
        };
        self.put_int(row, value);
        if fits { Ok } else { self.out_of_range(thd) }
    }

    pub(crate) fn int_store_real(&self, thd: &mut Thd, row: &mut Record, nr: f64) -> TypeConversionStatus {
        let nr = nr.round_ties_even();
        let (min, max) = self.int_limits();
        let long = matches!(self.kind, FieldKind::Longlong);
        let (value, fits) = if self.is_unsigned() {
            if nr < 0.0 {
                (0, false)
            } else if if long { nr >= ULLONG_MAX_DOUBLE } else { nr > max as f64 } {
                (max, false)
            } else {
                (nr as u64 as i64, true)
            }
        } else if long {
            // The nearest double to the limit counts as the limit.
            if nr <= min as f64 {
                (min, nr >= min as f64)
            } else if nr >= LLONG_MAX_DOUBLE {
                (max, nr <= LLONG_MAX_DOUBLE)
            } else {
                (nr as i64, true)
            }
        } else if nr < min as f64 {
            (min, false)
        } else if nr > max as f64 {
            (max, false)
        } else {
            (nr as i64, true)
        };
        self.put_int(row, value);
        if fits {
            return Ok;
        }
        if matches!(self.kind, FieldKind::Long) && self.is_unsigned() && value != 0 {
            // `Field_long::store(double)` says it twice.
            let _ = self.out_of_range(thd);
        }
        self.out_of_range(thd)
    }

    /// `check_int`: the text was no number (`end` is 0), or there is something behind it.
    fn check_int(&self, thd: &mut Thd, s: &[u8], cs: &CharsetInfo, end: usize, error: i32) -> TypeConversionStatus {
        if end == 0 || error == MY_ERRNO_EDOM {
            self.wrong_value(thd, "integer", err_conv(s, cs).as_bytes());
            return ErrBadValue;
        }
        if test_if_important_data(cs, &s[end..]) {
            return self.truncated(thd);
        }
        Ok
    }

    pub(crate) fn int_store_str(
        &self,
        thd: &mut Thd,
        row: &mut Record,
        s: &[u8],
        cs: &CharsetInfo,
    ) -> TypeConversionStatus {
        let unsigned = self.is_unsigned();
        let read = cs.strntoull10rnd(s, unsigned);
        let check = thd.check_for_truncated_fields != CheckFields::Ignore;
        if matches!(self.kind, FieldKind::Longlong) {
            self.put_int(row, read.value as i64);
            if read.error == MY_ERRNO_ERANGE {
                return self.out_of_range(thd);
            }
            if check && self.check_int(thd, s, cs, read.end, read.error) != Ok {
                return WarnOutOfRange;
            }
            return Ok;
        }
        let (min, max) = self.int_limits();
        let nr = read.value as i64;
        let (value, fits) = if unsigned {
            let value = read.value.min(max as u64) as i64;
            (value, value == nr && read.error != MY_ERRNO_ERANGE)
        } else {
            (nr.clamp(min, max), nr >= min && nr <= max)
        };
        self.put_int(row, value);
        if !fits {
            self.out_of_range(thd)
        } else if check {
            self.check_int(thd, s, cs, read.end, read.error)
        } else {
            Ok
        }
    }

    /// `convert_decimal2longlong`, and whether the value did not fit.
    pub(crate) fn convert_decimal2longlong(&self, thd: &mut Thd, val: &MyDecimal, unsigned: bool) -> (i64, bool) {
        if unsigned && val.sign {
            let _ = self.out_of_range(thd);
            return (0, true);
        }
        let mask = E_DEC_ERROR & !E_DEC_OVERFLOW & !E_DEC_TRUNCATED;
        let (err, nr) = my_decimal2int(thd, mask, val, unsigned);
        if self.warn_if_overflow(thd, err) {
            return match (unsigned, val.sign) {
                (true, _) => (-1, true),
                (false, true) => (i64::MIN, true),
                (false, false) => (i64::MAX, true),
            };
        }
        (nr, false)
    }

    pub(crate) fn warn_if_overflow(&self, thd: &mut Thd, op_result: i32) -> bool {
        if op_result == E_DEC_OVERFLOW {
            let _ = self.out_of_range(thd);
            return true;
        }
        if op_result == E_DEC_TRUNCATED {
            self.set_warning(thd, Severity::Note, errors::WARN_DATA_TRUNCATED, 1);
        }
        false
    }

    /// `Field_real::truncate`: the nearest number of the type, and on which side of its range `nr` lies.
    pub fn truncate_real(&self, mut nr: f64) -> (f64, Option<Ordering>) {
        let (mut max_value, not_fixed) = match self.kind {
            FieldKind::Float { not_fixed } => (f32::MAX as f64, not_fixed),
            FieldKind::Double { not_fixed } => (f64::MAX, not_fixed),
            _ => unreachable!("a FLOAT or DOUBLE"),
        };
        if nr.is_nan() {
            return (0.0, Some(Ordering::Greater));
        }
        if self.is_unsigned() && nr < 0.0 {
            return (0.0, Some(Ordering::Less));
        }
        if !not_fixed {
            let dec = self.dec as usize;
            let mut max = 1.0;
            // With more decimals than digits MySQL's 32 bits wrap around, and the range is that of the type.
            let mut order = match (self.field_length as usize).checked_sub(dec) {
                Some(order) => order,
                None => {
                    max = f64::INFINITY;
                    0
                }
            };
            while order > LOG_10.len() - 1 {
                max *= LOG_10[LOG_10.len() - 1];
                order -= LOG_10.len() - 1;
            }
            max = max * LOG_10[order] - 1.0 / LOG_10[dec];
            max_value = max.min(max_value);
            if nr.is_finite() {
                let whole = nr.floor();
                nr = whole + ((nr - whole) * LOG_10[dec]).round_ties_even() / LOG_10[dec];
            }
        }
        if nr < -max_value {
            (-max_value, Some(Ordering::Less))
        } else if nr > max_value {
            (max_value, Some(Ordering::Greater))
        } else {
            (nr, None)
        }
    }

    /// `Field_float::store(double)`, `Field_double::store(double)`
    pub(crate) fn real_store_real(&self, thd: &mut Thd, row: &mut Record, nr: f64) -> TypeConversionStatus {
        if nr.is_nan() {
            self.set_null(thd, row);
        }
        let (nr, cut) = self.truncate_real(nr);
        match self.kind {
            FieldKind::Float { .. } => self.put(row, &(nr as f32).to_le_bytes()),
            _ => self.put(row, &nr.to_le_bytes()),
        }
        if cut.is_some() { self.out_of_range(thd) } else { Ok }
    }

    pub(crate) fn real_store_str(
        &self,
        thd: &mut Thd,
        row: &mut Record,
        s: &[u8],
        cs: &CharsetInfo,
    ) -> TypeConversionStatus {
        let read = cs.strntod(s);
        let mut status = Ok;
        if read.error != 0 {
            status = self.out_of_range(thd);
        } else if read.end == 0
            || (read.end != s.len()
                && !only_end_space(cs, &s[read.end..])
                && thd.check_for_truncated_fields != CheckFields::Ignore)
        {
            let name = if matches!(self.kind, FieldKind::Float { .. }) {
                "FLOAT"
            } else {
                "DOUBLE"
            };
            self.wrong_value(thd, name, err_conv(s, cs).as_bytes());
            thd.num_truncated_fields += 1;
            status = WarnTruncated;
        }
        let _ = self.real_store_real(thd, row, read.value);
        status
    }

    fn decimal_precision(&self) -> i32 {
        match self.kind {
            FieldKind::NewDecimal { precision, .. } => precision.into(),
            _ => unreachable!("a DECIMAL"),
        }
    }

    /// `set_value_on_overflow`: the largest number of the column, or the smallest.
    fn set_value_on_overflow(&self, value: &mut MyDecimal, sign: bool) {
        max_my_decimal(value, self.decimal_precision(), self.dec.into());
        if sign {
            if self.is_unsigned() {
                value.set_zero();
            } else {
                value.sign = true;
            }
        }
    }

    fn decimal2binary(&self, thd: &mut Thd, row: &mut Record, mask: i32, value: &MyDecimal) -> i32 {
        let at = self.offset as usize;
        let ptr = &mut row.buf[at..at + self.pack_length() as usize];
        my_decimal2binary(thd, mask, value, ptr, self.decimal_precision(), self.dec.into())
    }

    /// `Field_new_decimal::store_value`
    pub(crate) fn store_value(&self, thd: &mut Thd, row: &mut Record, value: &MyDecimal) -> TypeConversionStatus {
        let mut status = Ok;
        let mut value = value;
        if self.is_unsigned() && value.sign {
            status = self.out_of_range(thd);
            value = &MyDecimal::ZERO;
        }
        let err = self.decimal2binary(thd, row, E_DEC_FATAL_ERROR & !E_DEC_OVERFLOW, value);
        if self.warn_if_overflow(thd, err) {
            let mut limit = MyDecimal::ZERO;
            self.set_value_on_overflow(&mut limit, value.sign);
            self.decimal2binary(thd, row, E_DEC_FATAL_ERROR, &limit);
        }
        if err != E_DEC_OK {
            decimal_err_to_type_conv_status(err)
        } else {
            status
        }
    }

    pub(crate) fn decimal_store_str(
        &self,
        thd: &mut Thd,
        row: &mut Record,
        s: &[u8],
        cs: &CharsetInfo,
    ) -> TypeConversionStatus {
        let mut value = MyDecimal::ZERO;
        let mask = E_DEC_FATAL_ERROR & !(E_DEC_OVERFLOW | E_DEC_BAD_NUM);
        let err = strings::str2my_decimal(thd, mask, s, cs, &mut value);
        if err == E_DEC_OK {
            return self.store_value(thd, row, &value);
        }
        if !thd.is_ignore && thd.is_strict_mode() {
            self.wrong_value(thd, "decimal", err_conv(s, cs).as_bytes());
            if err == E_DEC_BAD_NUM {
                return self.store_value(thd, row, &value);
            }
            if self.is_virtual_gcol() {
                let _ = self.store_value(thd, row, &value);
            }
            return decimal_err_to_type_conv_status(err);
        }
        match err {
            E_DEC_TRUNCATED => {
                self.set_warning(thd, Severity::Note, errors::WARN_DATA_TRUNCATED, 1);
            }
            E_DEC_OVERFLOW => {
                let _ = self.out_of_range(thd);
                let sign = value.sign;
                self.set_value_on_overflow(&mut value, sign);
            }
            E_DEC_BAD_NUM => {
                self.wrong_value(thd, "decimal", err_conv(s, cs).as_bytes());
                value.set_zero();
            }
            _ => {}
        }
        let status = self.store_value(thd, row, &value);
        if err != E_DEC_BAD_NUM {
            decimal_err_to_type_conv_status(err)
        } else {
            status
        }
    }

    /// `store_internal_with_error_check`: stores what a conversion with the result `err` left.
    pub fn store_internal_with_error_check(
        &self,
        thd: &mut Thd,
        row: &mut Record,
        err: i32,
        value: &mut MyDecimal,
    ) -> TypeConversionStatus {
        let mut status = Ok;
        if err == E_DEC_OVERFLOW {
            let sign = value.sign;
            self.set_value_on_overflow(value, sign);
            status = WarnOutOfRange;
        } else if err == E_DEC_TRUNCATED {
            status = NoteTruncated;
        }
        let conditions = thd.da().conditions.len();
        let stored = self.store_value(thd, row, value);
        if stored != Ok {
            return stored;
        }
        if err != E_DEC_OK && thd.da().conditions.len() == conditions {
            self.warn_if_overflow(thd, err);
        }
        status
    }

    pub(crate) fn decimal_store_real(&self, thd: &mut Thd, row: &mut Record, nr: f64) -> TypeConversionStatus {
        let mut value = MyDecimal::ZERO;
        let err = double2my_decimal(thd, E_DEC_FATAL_ERROR & !E_DEC_OVERFLOW, nr, &mut value);
        self.store_internal_with_error_check(thd, row, err, &mut value)
    }

    fn put_year(&self, row: &mut Record, nr: i64) {
        let nr = if nr < YY_PART_YEAR as i64 {
            nr + 100
        } else if nr > 1900 {
            nr - 1900
        } else {
            nr
        };
        self.put(row, &[nr as u8]);
    }

    fn year_fits(nr: i64) -> bool {
        (0..100).contains(&nr) || (MIN_YEAR..=MAX_YEAR).contains(&nr)
    }

    pub(crate) fn year_store_int(&self, thd: &mut Thd, row: &mut Record, nr: i64) -> TypeConversionStatus {
        if !Self::year_fits(nr) {
            self.put(row, &[0]);
            return self.out_of_range(thd);
        }
        if nr == 0 {
            self.put(row, &[0]);
        } else {
            self.put_year(row, nr);
        }
        Ok
    }

    pub(crate) fn year_store_real(&self, thd: &mut Thd, row: &mut Record, nr: f64) -> TypeConversionStatus {
        let nr = if nr < 0.0 || nr > MAX_YEAR as f64 {
            -1
        } else {
            nr as i64
        };
        self.year_store_int(thd, row, nr)
    }

    pub(crate) fn year_store_str(
        &self,
        thd: &mut Thd,
        row: &mut Record,
        s: &[u8],
        cs: &CharsetInfo,
    ) -> TypeConversionStatus {
        let read = cs.strntoull10rnd(s, false);
        let nr = read.value as i64;
        if !Self::year_fits(nr) || read.error == MY_ERRNO_ERANGE {
            self.put(row, &[0]);
            return self.out_of_range(thd);
        }
        let mut status = if read.error != 0 { ErrBadValue } else { Ok };
        if thd.check_for_truncated_fields != CheckFields::Ignore {
            status = self.check_int(thd, s, cs, read.end, read.error);
        }
        if status == ErrBadValue {
            self.put(row, &[0]);
            return status;
        }
        // "0000" is no year; "0" and "00" are 2000.
        if nr != 0 || s.len() != 4 {
            self.put_year(row, nr);
        } else {
            self.put(row, &[0]);
        }
        if status == Ok { Ok } else { WarnOutOfRange }
    }
}

/// `test_if_important_data`: more than spaces is left.
pub(crate) fn test_if_important_data(cs: &CharsetInfo, s: &[u8]) -> bool {
    let from = if cs == my_charset_bin {
        0
    } else {
        cs.scan(s, Sequence::Spaces)
    };
    from < s.len()
}

/// Reading a number.
impl Field {
    #[inline]
    pub(crate) fn num_val_int(&self, thd: &mut Thd, ptr: &[u8]) -> Result<i64, Reported> {
        match self.kind {
            FieldKind::Float { .. } => {
                Result::Ok(to_longlong((f32::from_le_bytes(first(ptr)) as f64).round_ties_even()))
            }
            FieldKind::Double { .. } => {
                let nr = f64::from_le_bytes(first(ptr));
                let limit = if nr <= i64::MIN as f64 {
                    i64::MIN
                } else if nr >= LLONG_MAX_DOUBLE {
                    i64::MAX
                } else {
                    return Result::Ok(nr.round_ties_even() as i64);
                };
                let mut buf = SqlString::new(my_charset_latin1);
                self.num_val_str(thd, ptr, &mut buf);
                truncated_wrong_value(thd, "INTEGER", ErrConvString::from(&buf).as_bytes())?;
                Result::Ok(limit)
            }
            FieldKind::NewDecimal { .. } => {
                let value = self.num_val_decimal(thd, ptr);
                let (_, nr) = my_decimal2int(thd, E_DEC_FATAL_ERROR, &value, self.is_unsigned());
                thd.check_error()?;
                Result::Ok(nr)
            }
            _ => Result::Ok(int_at(&self.kind, self.is_unsigned(), ptr)),
        }
    }

    #[inline]
    pub(crate) fn num_val_real(&self, thd: &mut Thd, ptr: &[u8]) -> f64 {
        match self.kind {
            FieldKind::Float { .. } => f32::from_le_bytes(first(ptr)) as f64,
            FieldKind::Double { .. } => f64::from_le_bytes(first(ptr)),
            FieldKind::NewDecimal { .. } => my_decimal2double(&self.num_val_decimal(thd, ptr)),
            _ => {
                let nr = int_at(&self.kind, self.is_unsigned(), ptr);
                if self.is_unsigned() {
                    nr as u64 as f64
                } else {
                    nr as f64
                }
            }
        }
    }

    pub(crate) fn num_val_decimal(&self, thd: &mut Thd, ptr: &[u8]) -> MyDecimal {
        let mut value = MyDecimal::ZERO;
        match self.kind {
            FieldKind::NewDecimal {
                precision,
                keep_precision,
            } => {
                let (precision, dec) = (precision.into(), self.dec.into());
                binary2my_decimal(thd, E_DEC_FATAL_ERROR, ptr, &mut value, precision, dec, keep_precision);
            }
            FieldKind::Float { .. } | FieldKind::Double { .. } => {
                let nr = self.num_val_real(thd, ptr);
                double2my_decimal(thd, E_DEC_FATAL_ERROR, nr, &mut value);
            }
            _ => int2my_decimal(
                int_at(&self.kind, self.is_unsigned(), ptr),
                self.is_unsigned(),
                &mut value,
            ),
        }
        value
    }

    pub(crate) fn num_val_str(&self, thd: &mut Thd, ptr: &[u8], out: &mut SqlString) {
        if let FieldKind::NewDecimal { precision, .. } = self.kind {
            let value = self.num_val_decimal(thd, ptr);
            let fixed_precision = if self.is_zerofill() { precision.into() } else { 0 };
            my_decimal2string(thd, E_DEC_FATAL_ERROR, &value, fixed_precision, self.dec.into(), out);
            out.set_charset(my_charset_latin1);
            return;
        }
        out.set_charset(my_charset_latin1);
        let buf = out.clear();
        let fraction = |nr: f64, arg, width: u32, buf: &mut Vec<u8>| {
            let mut text = [0; FLOATING_POINT_BUFFER];
            let (len, _) = if self.dec >= DECIMAL_NOT_SPECIFIED {
                my_gcvt(nr, arg, width as usize, &mut text)
            } else {
                my_fcvt(nr, self.dec.into(), &mut text)
            };
            buf.extend_from_slice(&text[..len]);
        };
        match self.kind {
            FieldKind::Float { .. } => {
                let nr = f32::from_le_bytes(first(ptr)) as f64;
                fraction(nr, GcvtArg::Float, MAX_FLOAT_STR_LENGTH, buf);
            }
            FieldKind::Double { .. } => {
                fraction(
                    f64::from_le_bytes(first(ptr)),
                    GcvtArg::Double,
                    MAX_DOUBLE_STR_LENGTH + 2,
                    buf,
                );
            }
            _ => my_charset_latin1.longlong10_to_str(
                int_at(&self.kind, self.is_unsigned(), ptr),
                self.is_unsigned(),
                buf,
            ),
        }
        let width = self.field_length as usize;
        if self.is_zerofill() && buf.len() < width {
            let zeros = width - buf.len();
            buf.splice(0..0, std::iter::repeat_n(b'0', zeros));
        }
    }
}
