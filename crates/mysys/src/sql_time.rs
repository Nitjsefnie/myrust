// Copyright (c) 2007, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_time.cc and sql/sql_time.h: what needs no session and no character set.

//! Numbers to dates and times and back. What warns is in the crate `session`.

use crate::decimal::*;
use crate::my_decimal::*;
use crate::my_temporal::{DateVal, TimeVal};
use crate::my_time::*;
use crate::tztime::TimeZone;

/// The names of `IntervalType`, in its order.
pub const interval_type_to_name: [&str; 20] = [
    "YEAR",
    "QUARTER",
    "MONTH",
    "WEEK",
    "DAY",
    "HOUR",
    "MINUTE",
    "SECOND",
    "MICROSECOND",
    "YEAR_MONTH",
    "DAY_HOUR",
    "DAY_MINUTE",
    "DAY_SECOND",
    "HOUR_MINUTE",
    "HOUR_SECOND",
    "MINUTE_SECOND",
    "DAY_MICROSECOND",
    "HOUR_MICROSECOND",
    "MINUTE_MICROSECOND",
    "SECOND_MICROSECOND",
];

/// YYYYMMDDhhmmss.nnnnnnnnn to a datetime or date.
pub fn lldiv_t_to_datetime(lld: LlDiv, ltime: &mut MysqlTime, flags: MyTimeFlags, warnings: &mut i32) -> bool {
    // The fraction is negative for -0.1, whose integer part is 0.
    if lld.rem < 0 || int_to_datetime(lld.quot, ltime, flags, warnings) == -1 {
        set_zero_time(ltime, TimestampType::Error);
        if *warnings == 0 {
            *warnings = MYSQL_TIME_WARN_TRUNCATED;
        }
        return true;
    }
    if ltime.time_type == TimestampType::Date {
        // 20011231.1234 as a date.
        if lld.rem != 0 && flags & TIME_NO_DATE_FRAC_WARN == 0 {
            *warnings |= MYSQL_TIME_WARN_TRUNCATED;
        }
        return false;
    }
    ltime.second_part = (lld.rem / 1000) as u32;
    datetime_add_nanoseconds_adjust_frac(
        ltime,
        (lld.rem % 1000) as u32,
        warnings,
        flags & TIME_FRAC_TRUNCATE != 0,
    )
}

/// `decimal_to_datetime`: without a warning.
pub fn decimal_to_datetime(decimal: &MyDecimal, flags: MyTimeFlags) -> Option<MysqlTime> {
    let (err, lld) = my_decimal2lldiv_t(&mut (), 0, decimal);
    lld_to_datetime(err, lld, flags)
}

/// `double_to_datetime`: without a warning.
pub fn double_to_datetime(nr: f64, flags: MyTimeFlags) -> Option<MysqlTime> {
    let (err, lld) = double2lldiv_t(nr);
    lld_to_datetime(err, lld, flags)
}

fn lld_to_datetime(err: i32, lld: LlDiv, flags: MyTimeFlags) -> Option<MysqlTime> {
    let mut dt = MysqlTime::ZERO_DATETIME;
    (err == E_DEC_OK && !lldiv_t_to_datetime(lld, &mut dt, flags, &mut 0)).then_some(dt)
}

/// The fraction is cut off.
pub fn decimal_to_date(
    c: &mut impl DecimalCheck,
    decimal: &MyDecimal,
    flags: MyTimeFlags,
    warnings: &mut i32,
) -> Option<DateVal> {
    let mut truncated = MyDecimal::ZERO;
    decimal_round(decimal, &mut truncated, 0, DecimalRoundMode::Truncate);
    let (err, n) = my_decimal2int(c, E_DEC_FATAL_ERROR, &truncated, false);
    if err != E_DEC_OK {
        *warnings |= MYSQL_TIME_WARN_TRUNCATED;
        return None;
    }
    int_to_date(n, flags, warnings)
}

/// hhmmss.nnnnnnnnn to a time, or to a datetime if it is too large. `truncate`: the mode TIME_TRUNCATE_FRACTIONAL.
pub fn lldiv_t_to_time(lld: LlDiv, ltime: &mut MysqlTime, warnings: &mut i32, truncate: bool) -> bool {
    if int_to_time(lld.quot, ltime, warnings) {
        return true;
    }
    ltime.neg |= lld.rem < 0;
    let rem = lld.rem.abs();
    ltime.second_part = (rem / 1000) as u32;
    if lld.quot.abs() == TIME_MAX_VALUE && ltime.second_part != 0 {
        *warnings |= MYSQL_TIME_WARN_OUT_OF_RANGE;
        return true;
    }
    if time_add_nanoseconds_adjust_frac(ltime, (rem % 1000) as u32, warnings, truncate) {
        return true;
    }
    if ltime.neg && !non_zero_time(ltime) {
        ltime.neg = false;
    }
    false
}

/// The time of what `lldiv_t_to_time` or `int_to_time` gave.
pub fn time_of(t: &MysqlTime) -> TimeVal {
    TimeVal::strip_date(t)
}

/// `decimal_to_time`: without a warning.
pub fn decimal_to_time(decimal: &MyDecimal, truncate: bool) -> Option<TimeVal> {
    let (err, lld) = my_decimal2lldiv_t(&mut (), 0, decimal);
    let mut t = MysqlTime::default();
    (err == E_DEC_OK && !lldiv_t_to_time(lld, &mut t, &mut 0, truncate)).then(|| time_of(&t))
}

/// `double_to_time`: without a warning. The time is set, to the nearest one, when it fails for the range (true).
pub fn double_to_time(nr: f64, truncate: bool) -> Option<(TimeVal, bool)> {
    let (err, lld) = double2lldiv_t(nr);
    if err != E_DEC_OK {
        return None;
    }
    let mut t = MysqlTime::default();
    let failed = lldiv_t_to_time(lld, &mut t, &mut 0, truncate);
    Some((
        TimeVal::make_time(t.neg, t.hour, t.minute, t.second, t.second_part).unwrap_or(TimeVal::extreme_value(t.neg)),
        failed,
    ))
}

/// A datetime without zeros in its date, or a zero one, to seconds since 1970; 0 for the zero datetime.
pub fn datetime_with_no_zero_in_date_to_timeval(t: &MysqlTime, tz: &TimeZone, warnings: &mut i32) -> Option<MyTimeval> {
    if t.month == 0 {
        // '0000-00-00 10:20:30' is no point in time.
        if non_zero_time(t) {
            *warnings |= MYSQL_TIME_WARN_TRUNCATED;
            return None;
        }
        return Some(MyTimeval::default());
    }
    let (tv_sec, in_dst_time_gap) = tz.TIME_to_gmt_sec(t);
    if tv_sec == 0 {
        *warnings |= MYSQL_TIME_WARN_OUT_OF_RANGE;
        return None;
    }
    if in_dst_time_gap {
        // The time is the first one behind the gap then.
        *warnings |= MYSQL_TIME_WARN_INVALID_TIMESTAMP;
    }
    Some(MyTimeval {
        tv_sec,
        tv_usec: t.second_part as i64,
    })
}

pub fn datetime_to_timeval(t: &MysqlTime, tz: &TimeZone, warnings: &mut i32) -> Option<MyTimeval> {
    if check_date(t, non_zero_date(t), TIME_NO_ZERO_IN_DATE, warnings) {
        return None;
    }
    datetime_with_no_zero_in_date_to_timeval(t, tz, warnings)
}

/// YYYYMMDDhhmmss.ffffff of a packed DATETIME or TIMESTAMP.
pub fn my_decimal_from_datetime_packed(dec: &mut MyDecimal, packed_value: i64) {
    datetime_to_decimal(&TIME_from_longlong_datetime_packed(packed_value), dec);
}

/// The digits of the fraction up to the last that is not 0.
pub fn actual_decimals(t: &MysqlTime) -> u32 {
    (1..=DATETIME_MAX_DECIMALS)
        .find(|&i| !(t.second_part as u64).is_multiple_of(log_10_int[i as usize]))
        .map_or(0, |i| DATETIME_MAX_DECIMALS + 1 - i)
}

/// The largest fraction with so many digits, in microseconds.
pub fn max_fraction(decimals: u32) -> u32 {
    1000000 - log_10_int[(DATETIME_MAX_DECIMALS - decimals.min(6)) as usize] as u32
}
