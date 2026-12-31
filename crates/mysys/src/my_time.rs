// Copyright (c) 2004, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/my_time.cc, include/my_time.h and include/mysql_time.h.

//! Dates and times: parsing, formatting, the packed and stored formats, arithmetic and rounding.
//!
//! A function that returns `bool` returns true for a failure, as in MySQL; warnings are added to a vector of `MYSQL_TIME_WARN_` bits.

use crate::integer_digits::{count_digits, write_digits, write_two_digits};
use crate::my_systime::{Tm, localtime_r};
use crate::my_temporal::DateVal;
use std::sync::OnceLock;

/// `enum_mysql_timestamp_type`
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
#[repr(i8)]
pub enum TimestampType {
    #[default]
    None = -2,
    Error = -1,
    /// Year, month and day.
    Date = 0,
    /// All parts; in UTC for TIMESTAMP, in the session's zone for DATETIME.
    Datetime = 1,
    /// Hour, minute, second and microsecond.
    Time = 2,
    /// A datetime with a time zone that is not reckoned in yet.
    DatetimeTz = 3,
}

/// `MYSQL_TIME`. The parts are in their ranges; only the hours of a TIME go beyond 23.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct MysqlTime {
    pub year: u32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    /// Microseconds.
    pub second_part: u32,
    pub neg: bool,
    pub time_type: TimestampType,
    /// Seconds east of UTC, for `DatetimeTz`.
    pub time_zone_displacement: i32,
}

impl MysqlTime {
    /// A new `Datetime_val`: in MySQL a subclass, here the same type.
    pub const ZERO_DATETIME: MysqlTime = MysqlTime::datetime(0, 0, 0, 0, 0, 0, 0);

    pub const fn datetime(
        year: u32,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        second: u32,
        second_part: u32,
    ) -> MysqlTime {
        MysqlTime {
            year,
            month,
            day,
            hour,
            minute,
            second,
            second_part,
            neg: false,
            time_type: TimestampType::Datetime,
            time_zone_displacement: 0,
        }
    }
}

/// `my_timeval`
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub struct MyTimeval {
    pub tv_sec: i64,
    pub tv_usec: i64,
}

pub const log_10_int: [u64; 20] = {
    let mut t = [1; 20];
    let mut i = 1;
    while i < 20 {
        t[i] = t[i - 1] * 10;
        i += 1;
    }
    t
};

/// Day number with 1970-01-01 as base.
pub const DAYS_AT_TIMESTART: i64 = 719528;
pub const days_in_month: [u8; 13] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31, 0];

pub const MYTIME_MAX_YEAR: u32 = 9999;
/// Two-digit years below it are 20XX, the others 19XX.
pub const YY_PART_YEAR: u32 = 70;
pub const MYTIME_MIN_YEAR: u32 = 1900 + YY_PART_YEAR - 1;
/// 3001-01-18 23:59:59 UTC, which is as far as one of the systems goes.
pub const MYTIME_MAX_VALUE: i64 = 32536771199;
pub const MYTIME_MIN_VALUE: i64 = 0;
pub const TYPE_TIMESTAMP_MAX_VALUE: i64 = i32::MAX as i64;
pub const TYPE_TIMESTAMP_MIN_VALUE: i64 = 1;

/// `my_time_flags_t`: bits of `TIME_…`.
pub type MyTimeFlags = u32;
/// Only full datetimes.
pub const TIME_DATETIME_ONLY: MyTimeFlags = 0x01;
/// Fractions are cut, not rounded.
pub const TIME_FRAC_TRUNCATE: MyTimeFlags = 0x02;
/// No warning when a date loses a fraction.
pub const TIME_NO_DATE_FRAC_WARN: MyTimeFlags = 0x04;
pub const TIME_NO_ZERO_IN_DATE: MyTimeFlags = 0x08;
pub const TIME_NO_ZERO_DATE: MyTimeFlags = 0x10;
/// No dates such as 2000-02-31.
pub const TIME_NO_INVALID_DATES: MyTimeFlags = 0x20;
pub const TIME_ONLY_VALID_DATES: MyTimeFlags = TIME_NO_ZERO_IN_DATE | TIME_NO_ZERO_DATE | TIME_NO_INVALID_DATES;
/// Only HH:MM:SS and MM:SS.
pub const TIME_STRICT_COLON: MyTimeFlags = 0x40;
/// Only dates whose time is 00:00:00.
pub const TIME_EXACT_DATE_ONLY: MyTimeFlags = 0x80;

pub const MYSQL_TIME_WARN_TRUNCATED: i32 = 1;
pub const MYSQL_TIME_WARN_OUT_OF_RANGE: i32 = 2;
pub const MYSQL_TIME_WARN_INVALID_TIMESTAMP: i32 = 4;
pub const MYSQL_TIME_WARN_ZERO_DATE: i32 = 8;
pub const MYSQL_TIME_NOTE_TRUNCATED: i32 = 16;
pub const MYSQL_TIME_WARN_ZERO_IN_DATE: i32 = 32;
pub const MYSQL_TIME_WARN_DATETIME_OVERFLOW: i32 = 64;

pub const SECONDS_IN_24H: i64 = 86400;
pub const TIME_MAX_HOUR: u32 = 838;
pub const TIME_MAX_MINUTE: u32 = 59;
pub const TIME_MAX_SECOND: u32 = 59;
pub const TIME_MAX_VALUE: i64 = 8385959;
pub const TIME_MAX_VALUE_SECONDS: i64 = 838 * 3600 + 59 * 60 + 59;
pub const DATETIME_MAX_DECIMALS: u32 = 6;
pub const MAX_TIME_ZONE_HOURS: i64 = 14;

pub const WEEK_MONDAY_FIRST: u32 = 1;
pub const WEEK_YEAR: u32 = 2;
pub const WEEK_FIRST_WEEKDAY: u32 = 4;

/// The day number of 9999-12-31.
pub const MAX_DAY_NUMBER: i64 = 3652424;

/// `MYSQL_TIME_STATUS::DEPRECATION::DEPR_KIND`
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum DeprecationKind {
    #[default]
    None,
    /// A delimiter in the right place, but the wrong one.
    WrongKind,
    /// A space that is not U+0020.
    WrongSpace,
    Superfluous,
}

/// The first doubtful delimiter of a text.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TimeDeprecation {
    pub kind: DeprecationKind,
    pub delim_seen: u8,
    /// For `WrongKind`: `:` was expected, else `-`.
    pub colon: bool,
    /// Where it stands in the text.
    pub position: i32,
    arg: [u8; 39],
    arg_len: u8,
}

impl Default for TimeDeprecation {
    fn default() -> TimeDeprecation {
        TimeDeprecation {
            kind: DeprecationKind::None,
            delim_seen: 0,
            colon: false,
            position: 0,
            arg: [0; 39],
            arg_len: 0,
        }
    }
}

impl TimeDeprecation {
    /// The start of the text it was found in.
    pub fn arg(&self) -> &[u8] {
        &self.arg[..self.arg_len as usize]
    }
}

/// `MYSQL_TIME_STATUS`
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct MysqlTimeStatus {
    pub warnings: i32,
    pub fractional_digits: u32,
    pub nanoseconds: u32,
    pub deprecation: TimeDeprecation,
}

impl MysqlTimeStatus {
    /// Notes the delimiter at `delim` of `arg`, if it is the first of this value.
    fn set_deprecation(&mut self, kind: DeprecationKind, arg: &[u8], delim: usize, colon: bool) {
        let d = &mut self.deprecation;
        if d.kind == DeprecationKind::None {
            d.kind = kind;
            d.delim_seen = arg.get(delim).copied().unwrap_or(0);
            d.colon = colon;
            let len = arg.iter().position(|&b| b == 0).unwrap_or(arg.len()).min(d.arg.len());
            d.arg[..len].copy_from_slice(&arg[..len]);
            d.arg_len = len as u8;
            d.position = delim as i32;
        }
    }

    /// `operator=`: a deprecation that is there already stays.
    fn assign(&mut self, b: &MysqlTimeStatus) {
        let old = self.deprecation;
        *self = *b;
        if old.kind != DeprecationKind::None {
            self.deprecation = old;
        }
    }

    pub fn squelch_deprecation(&mut self) {
        self.deprecation.kind = DeprecationKind::None;
    }
}

/// `Interval`: a duration in the parts it was given in.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Interval {
    pub year: u64,
    pub month: u64,
    pub day: u64,
    pub hour: u64,
    pub minute: u64,
    pub second: u64,
    pub second_part: u64,
    pub neg: bool,
}

/// `interval_type`. The order is that of MySQL: simple ones first, the larger before the smaller.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
#[repr(u8)]
pub enum IntervalType {
    Year,
    Quarter,
    Month,
    Week,
    Day,
    Hour,
    Minute,
    Second,
    Microsecond,
    YearMonth,
    DayHour,
    DayMinute,
    DaySecond,
    HourMinute,
    HourSecond,
    MinuteSecond,
    DayMicrosecond,
    HourMicrosecond,
    MinuteMicrosecond,
    SecondMicrosecond,
}

/// `isspace` of the C locale.
pub(crate) fn isspace_char(c: u8) -> bool {
    matches!(c, b'\t'..=b'\r' | b' ')
}

const fn my_packed_time_get_int_part(i: i64) -> i64 {
    i >> 24
}

/// The microseconds of a packed value.
pub const fn my_packed_time_get_frac_part(i: i64) -> i64 {
    i % (1 << 24)
}

const fn my_packed_time_make(i: i64, f: i64) -> i64 {
    (i << 24).wrapping_add(f)
}

pub fn calc_days_in_year(year: u32) -> u32 {
    if year & 3 == 0 && (!year.is_multiple_of(100) || (year.is_multiple_of(400) && year != 0)) {
        366
    } else {
        365
    }
}

pub fn set_zero_time(tm: &mut MysqlTime, time_type: TimestampType) {
    *tm = MysqlTime {
        time_type,
        ..MysqlTime::default()
    };
}

pub fn set_max_hhmmss(tm: &mut MysqlTime) {
    tm.hour = TIME_MAX_HOUR;
    tm.minute = TIME_MAX_MINUTE;
    tm.second = TIME_MAX_SECOND;
}

pub fn set_max_time(tm: &mut MysqlTime, neg: bool) {
    set_zero_time(tm, TimestampType::Time);
    set_max_hhmmss(tm);
    tm.neg = neg;
}

/// Checks a date whose year and month are in range. The warning is set, not added, and only for a refused date.
pub fn check_date(t: &MysqlTime, not_zero_date: bool, flags: MyTimeFlags, was_cut: &mut i32) -> bool {
    if not_zero_date {
        if flags & TIME_NO_ZERO_IN_DATE != 0 && (t.month == 0 || t.day == 0) {
            *was_cut = MYSQL_TIME_WARN_ZERO_IN_DATE;
            return true;
        }
        if flags & TIME_NO_INVALID_DATES != 0
            && t.month != 0
            && t.day > days_in_month[t.month as usize - 1] as u32
            && (t.month != 2 || calc_days_in_year(t.year) != 366 || t.day != 29)
        {
            *was_cut = MYSQL_TIME_WARN_OUT_OF_RANGE;
            return true;
        }
    } else if flags & TIME_NO_ZERO_DATE != 0 {
        *was_cut = MYSQL_TIME_WARN_ZERO_DATE;
        return true;
    }
    false
}

/// True if the value cannot be made valid by cutting it to the range of TIME.
pub fn check_time_mmssff_range(t: &MysqlTime) -> bool {
    t.minute >= 60 || t.second >= 60 || t.second_part > 999999
}

/// True if a TIME is out of range; its days count as hours.
pub fn check_time_range_quick(t: &MysqlTime) -> bool {
    let hour = t.hour as i64 + 24 * t.day as i64;
    debug_assert!(!check_time_mmssff_range(t));
    !(hour <= TIME_MAX_HOUR as i64
        && (hour != TIME_MAX_HOUR as i64
            || t.minute != TIME_MAX_MINUTE
            || t.second != TIME_MAX_SECOND
            || t.second_part == 0))
}

/// True if a part is out of the range of its kind.
pub fn check_datetime_range(t: &MysqlTime) -> bool {
    debug_assert!(t.time_type >= TimestampType::Date);
    let max_hour = if t.time_type == TimestampType::Time {
        TIME_MAX_HOUR
    } else {
        23
    };
    t.year > 9999
        || t.month > 12
        || t.day > 31
        || t.minute > 59
        || t.second > 59
        || t.second_part > 999999
        || t.hour > max_hour
}

/// Reads `{+-}HH:MM` as seconds; what follows must be space.
pub fn time_zone_displacement_to_seconds(s: &[u8]) -> Option<i32> {
    let &[sign, h1, h2, b':', m1, m2, ref rest @ ..] = s else {
        return None;
    };
    let digits = [h1, h2, m1, m2];
    if !matches!(sign, b'+' | b'-') || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let [h1, h2, m1, m2] = digits.map(|d| (d - b'0') as i32);
    let (hours, minutes) = (h1 * 10 + h2, m1 * 10 + m2);
    if minutes >= 60 {
        return None;
    }
    let seconds = hours * 3600 + minutes * 60;
    // The SQL standard forbids -00:00.
    if seconds as i64 > MAX_TIME_ZONE_HOURS * 3600 || (sign == b'-' && seconds == 0) {
        return None;
    }
    if !rest.iter().all(|&c| isspace_char(c)) {
        return None;
    }
    Some(if sign == b'-' { -seconds } else { seconds })
}

const MAX_DATE_PARTS: usize = 8;

/// Reads a datetime or a date: YYMMDD, YYYYMMDD, YYMMDDhhmmss, YYYYMMDDhhmmss, YY-MM-DD, YYYY-MM-DD hh.mm.ss.ffffff and the like,
/// perhaps with a time zone behind it. `status` must be new.
///
/// The type of the result says more than the return value: `None` if the text is no datetime at all, `Error` if its values are wrong.
pub fn str_to_datetime(text: &[u8], l_time: &mut MysqlTime, flags: MyTimeFlags, status: &mut MysqlTimeStatus) -> bool {
    use DeprecationKind::{Superfluous, WrongKind, WrongSpace};
    // What may stand behind field i without a remark: a hyphen after year and month, a colon after hour and minute, space after
    // the day and the fraction.
    const ALLOW_HYPHEN: u32 = 1 << 0 | 1 << 1;
    const ALLOW_COLON: u32 = 1 << 3 | 1 << 4;
    const ALLOW_SPACE: u32 = 1 << 2 | 1 << 6;
    debug_assert!(status.warnings == 0 && status.fractional_digits == 0 && status.nanoseconds == 0);

    let end = text.len();
    let at = |i: usize| text.get(i).copied();
    let is_digit = |i: usize| text.get(i).is_some_and(u8::is_ascii_digit);
    let not_a_datetime = |l_time: &mut MysqlTime, status: &mut MysqlTimeStatus| {
        status.warnings = MYSQL_TIME_WARN_TRUNCATED;
        l_time.time_type = TimestampType::None;
        true
    };

    let mut str = 0;
    while str < end && isspace_char(text[str]) {
        status.set_deprecation(Superfluous, text, str, false);
        str += 1;
    }
    if !is_digit(str) {
        return not_a_datetime(l_time, status);
    }

    // The digits of the first part tell the format: 8 or at least 14 of them, or 4, have a year of 4 digits.
    let mut pos = str;
    while pos < end && (text[pos].is_ascii_digit() || text[pos] == b'T') {
        pos += 1;
    }
    let digits = pos - str;
    let is_internal_format = pos == end || text[pos] == b'.';
    let mut year_length = 0;
    let mut field_length = 4;
    if is_internal_format {
        year_length = if digits == 4 || digits == 8 || digits >= 14 {
            4
        } else {
            2
        };
        field_length = year_length;
    }

    let mut date = [0u32; MAX_DATE_PARTS];
    let mut date_len = [0u32; MAX_DATE_PARTS];
    let mut not_zero_date = false;
    let mut last_field_pos = 0;
    let mut found_delimiter = false;
    let mut found_space = false;
    let mut displacement = None;
    let mut i = 0;
    while i < MAX_DATE_PARTS - 1 && is_digit(str) {
        let start = str;
        let mut tmp_value = (text[str] - b'0') as u32;
        str += 1;
        // Without delimiters every field has its width. Else the digits go on to a delimiter; but of a fraction at most six are read.
        let scan_until_delim = !is_internal_format && i != 6;
        while is_digit(str)
            && (scan_until_delim || {
                field_length -= 1;
                field_length != 0
            })
        {
            tmp_value = tmp_value * 10 + (text[str] - b'0') as u32;
            str += 1;
            if tmp_value > 999999 {
                return not_a_datetime(l_time, status);
            }
        }
        date_len[i] = (str - start) as u32;
        date[i] = tmp_value;
        not_zero_date |= tmp_value != 0;
        field_length = 2;

        last_field_pos = str;
        if str == end {
            i += 1;
            break;
        }
        // ISO 8601: YYYYMMDDThhmmss
        if i == 2 && text[str] == b'T' {
            str += 1;
            i += 1;
            continue;
        }
        if i == 5 {
            match text[str] {
                b'.' => {
                    // '2001-01-01 00:00:00.' is valid.
                    str += 1;
                    last_field_pos = str;
                    field_length = 6;
                }
                b'0'..=b'9' => {
                    i += 1;
                    break;
                }
                b'+' | b'-' => {
                    displacement = time_zone_displacement_to_seconds(&text[str..]);
                    if displacement.is_none() {
                        return not_a_datetime(l_time, status);
                    }
                    str = end;
                    last_field_pos = str;
                }
                _ => {}
            }
            i += 1;
            continue;
        }
        if i == 6 && matches!(text[str], b'+' | b'-') {
            displacement = time_zone_displacement_to_seconds(&text[str..]);
            if displacement.is_none() {
                return not_a_datetime(l_time, status);
            }
            str = end;
        }

        let mut one_delim_seen = false;
        while let Some(c) = at(str).filter(|&c| c.is_ascii_punctuation() || isspace_char(c)) {
            if one_delim_seen {
                status.set_deprecation(Superfluous, text, str, false);
            }
            if isspace_char(c) {
                if ALLOW_SPACE & 1 << i == 0 {
                    return not_a_datetime(l_time, status);
                }
                if i == 6 {
                    status.set_deprecation(Superfluous, text, str, false);
                }
                found_space = true;
                if c != b' ' {
                    status.set_deprecation(WrongSpace, text, str, false);
                }
            } else if !((c == b'-' && ALLOW_HYPHEN & 1 << i != 0) || (c == b':' && ALLOW_COLON & 1 << i != 0)) && i != 2
            {
                // Not for a year such as in 4.12.3: 4-12-3 would be another year.
                if !(is_internal_format && year_length == 2 && date_len[0] == 1) {
                    status.set_deprecation(WrongKind, text, str, i > 1);
                }
            } else if i == 2 && (c != b'.' || !is_internal_format) {
                // Not for the fraction of a number compared with a date (10101.5), which is dropped.
                status.set_deprecation(WrongSpace, text, str, false);
            }
            str += 1;
            one_delim_seen = true;
            found_delimiter = true;
        }
        // The part of AM/PM.
        if i == 6 {
            i += 1;
        }
        last_field_pos = str;
        i += 1;
    }
    if found_delimiter {
        if found_space && i == 3 && str == end {
            status.set_deprecation(Superfluous, text, str - 1, false);
        } else if !found_space && flags & TIME_DATETIME_ONLY != 0 {
            return not_a_datetime(l_time, status);
        }
    }

    let mut str = last_field_pos;
    let number_of_fields = i;
    if i < MAX_DATE_PARTS {
        date_len[i..].fill(0);
        date[i..].fill(0);
    }
    if !is_internal_format {
        year_length = date_len[0];
    }
    if date_len[6] < 6 {
        date[6] *= log_10_int[(DATETIME_MAX_DECIMALS - date_len[6]) as usize] as u32;
    }
    status.fractional_digits = date_len[6];
    *l_time = MysqlTime {
        year: date[0],
        month: date[1],
        day: date[2],
        hour: date[3],
        minute: date[4],
        second: date[5],
        second_part: date[6],
        neg: false,
        time_type: match (number_of_fields, displacement) {
            (..=3, _) => TimestampType::Date,
            (_, Some(_)) => TimestampType::DatetimeTz,
            _ => TimestampType::Datetime,
        },
        time_zone_displacement: displacement.unwrap_or(0),
    };
    if year_length == 2 && not_zero_date {
        l_time.year += if l_time.year < YY_PART_YEAR { 2000 } else { 1900 };
    }

    if number_of_fields < 3 || check_datetime_range(l_time) {
        // A zero date with garbage behind it is no zero date.
        not_zero_date |= !text[str..].iter().all(|&c| isspace_char(c));
        status.warnings |= if not_zero_date {
            MYSQL_TIME_WARN_TRUNCATED
        } else {
            MYSQL_TIME_WARN_ZERO_DATE
        };
        set_zero_time(l_time, TimestampType::Error);
        return true;
    }
    if check_date(l_time, not_zero_date, flags, &mut status.warnings) {
        set_zero_time(l_time, TimestampType::Error);
        return true;
    }

    // The first digit behind the microseconds is enough for rounding.
    if status.fractional_digits == 6 && is_digit(str) {
        status.nanoseconds = 100 * (text[str] - b'0') as u32;
        while is_digit(str) {
            str += 1;
        }
    }

    if matches!(at(str), Some(b'+' | b'-')) {
        let Some(displacement) = time_zone_displacement_to_seconds(&text[str..]) else {
            return not_a_datetime(l_time, status);
        };
        l_time.time_type = TimestampType::DatetimeTz;
        l_time.time_zone_displacement = displacement;
        return false;
    }

    while str < end {
        if !isspace_char(text[str]) {
            status.warnings = MYSQL_TIME_WARN_TRUNCATED;
            break;
        }
        status.set_deprecation(Superfluous, text, str, false);
        str += 1;
    }
    false
}

/// Reads a time: `[-] DAYS [H]H:MM:SS`, `[H]H:MM:SS`, `[M]M:SS`, `[H]HMMSS`, `[M]MSS`, `[S]S`, or a datetime. `status` must be new.
pub fn str_to_time(text: &[u8], l_time: &mut MysqlTime, status: &mut MysqlTimeStatus, flags: MyTimeFlags) -> bool {
    use DeprecationKind::Superfluous;
    debug_assert!(status.warnings == 0 && status.fractional_digits == 0 && status.nanoseconds == 0);
    let end = text.len();
    let is_digit = |i: usize| text.get(i).is_some_and(u8::is_ascii_digit);
    let number = |str: &mut usize| {
        let mut value = 0u64;
        while is_digit(*str) {
            value = value.wrapping_mul(10).wrapping_add((text[*str] - b'0') as u64);
            *str += 1;
        }
        value
    };

    l_time.time_type = TimestampType::None;
    let mut str = 0;
    while str < end && isspace_char(text[str]) {
        status.set_deprecation(Superfluous, text, str, false);
        str += 1;
    }
    let negated = text.get(str) == Some(&b'-');
    if negated {
        str += 1;
    }
    if str == end {
        return true;
    }
    let start = str;

    if end - str >= 12 {
        // Probably a full datetime.
        let mut tmpstatus = MysqlTimeStatus::default();
        str_to_datetime(&text[str..], l_time, TIME_DATETIME_ONLY, &mut tmpstatus);
        if negated && l_time.time_type >= TimestampType::Date {
            l_time.time_type = TimestampType::Error;
            tmpstatus.warnings = MYSQL_TIME_WARN_TRUNCATED;
        }
        if l_time.time_type >= TimestampType::Error {
            status.assign(&tmpstatus);
            let error = l_time.time_type == TimestampType::Error;
            if error {
                status.squelch_deprecation();
            }
            return error;
        }
    }

    // Not a datetime. Try days to seconds.
    let value = number(&mut str);
    if value > u32::MAX as u64 {
        return true;
    }
    let end_of_days = str;
    while str < end && isspace_char(text[str]) {
        str += 1;
    }
    let spaces = str - end_of_days;
    if spaces > 1 || (spaces == 1 && str == end) {
        status.set_deprecation(Superfluous, text, end_of_days, false);
    }

    // Days, hours, minutes, seconds, microseconds.
    let mut date = [0u64; 5];
    let mut seen_colon = false;
    let mut state = if end - str > 1 && str != end_of_days && is_digit(str) {
        date[0] = value;
        1
    } else if end - str > 1 && text[str] == b':' && is_digit(str + 1) {
        date[1] = value;
        str += 1;
        seen_colon = true;
        2
    } else {
        // One number: hhmmss.
        date[1] = value / 10000;
        date[2] = value / 100 % 100;
        date[3] = value % 100;
        4
    };
    while state < 4 {
        date[state] = number(&mut str);
        state += 1;
        if state == 4 || end - str < 2 || text[str] != b':' || !is_digit(str + 1) {
            break;
        }
        str += 1;
        seen_colon = true;
    }

    if end - str >= 2 && text[str] == b'.' && is_digit(str + 1) {
        let mut field_length = 5i32;
        str += 1;
        let mut value = (text[str] - b'0') as u64;
        str += 1;
        while is_digit(str) {
            if field_length > 0 {
                value = value * 10 + (text[str] - b'0') as u64;
            }
            field_length -= 1;
            str += 1;
        }
        if field_length >= 0 {
            status.fractional_digits = DATETIME_MAX_DECIMALS - field_length as u32;
            value *= log_10_int[field_length as usize];
        } else {
            status.fractional_digits = 6;
            status.nanoseconds = 100 * (text[str - 1] - b'0') as u32;
        }
        date[4] = value;
    } else if end - str == 1 && text[str] == b'.' {
        str += 1;
    }

    // An exponent may be there when a number was printed with %g.
    if end - str > 1
        && matches!(text[str], b'e' | b'E')
        && (is_digit(str + 1) || (matches!(text[str + 1], b'-' | b'+') && end - str > 2 && is_digit(str + 2)))
    {
        return true;
    }
    if date.iter().any(|&d| d > u32::MAX as u64) {
        return true;
    }
    if !seen_colon && flags & TIME_STRICT_COLON != 0 {
        // MySQL clears the structure whole, which leaves a DATE of zeros.
        set_zero_time(l_time, TimestampType::Date);
        status.warnings |= MYSQL_TIME_WARN_OUT_OF_RANGE;
        return true;
    }

    *l_time = MysqlTime {
        hour: date[1].wrapping_add(date[0] * 24) as u32,
        minute: date[2] as u32,
        second: date[3] as u32,
        second_part: date[4] as u32,
        neg: negated,
        time_type: TimestampType::Time,
        ..MysqlTime::default()
    };
    if check_time_mmssff_range(l_time) {
        status.warnings |= MYSQL_TIME_WARN_OUT_OF_RANGE;
        set_zero_time(l_time, TimestampType::Error);
        return true;
    }
    adjust_time_range(l_time, &mut status.warnings);

    while str < end {
        if !isspace_char(text[str]) {
            status.warnings |= MYSQL_TIME_WARN_TRUNCATED;
            // Not one character was used.
            if str == start {
                l_time.time_type = TimestampType::None;
                return true;
            }
            break;
        }
        status.set_deprecation(Superfluous, text, str, false);
        str += 1;
    }
    false
}

/// Reads hhmmss, or a datetime if the number is too large for a time.
pub fn int_to_time(mut nr: i64, ltime: &mut MysqlTime, warnings: &mut i32) -> bool {
    if nr > TIME_MAX_VALUE {
        if nr >= 10000000000 {
            // '0001-00-00 00-00-00'
            let warnings_backup = *warnings;
            if int_to_datetime(nr, ltime, 0, warnings) != -1 {
                return false;
            }
            *warnings = warnings_backup;
        }
        set_max_time(ltime, false);
        *warnings |= MYSQL_TIME_WARN_OUT_OF_RANGE;
        return true;
    }
    if nr < -TIME_MAX_VALUE {
        set_max_time(ltime, true);
        *warnings |= MYSQL_TIME_WARN_OUT_OF_RANGE;
        return true;
    }
    let neg = nr < 0;
    nr = nr.abs();
    set_zero_time(ltime, TimestampType::Time);
    if nr % 100 >= 60 || nr / 100 % 100 >= 60 {
        *warnings |= MYSQL_TIME_WARN_OUT_OF_RANGE;
        return true;
    }
    ltime.neg = neg;
    TIME_set_hhmmss(ltime, nr as u32);
    false
}

pub fn int_to_date(mut nr: i64, flags: MyTimeFlags, warnings: &mut i32) -> Option<DateVal> {
    let date = if nr < 0 {
        None
    } else {
        // Of a datetime the time is cut off.
        if nr >= 100000000 {
            nr /= 1000000;
        }
        let mut year = (nr / 10000) as u32;
        if year < YY_PART_YEAR {
            year += 2000;
        } else if year < 100 {
            year += 1900;
        }
        DateVal::make_date(year, (nr / 100 % 100) as u32, (nr % 100) as u32, flags).ok()
    };
    if date.is_none() {
        *warnings = MYSQL_TIME_WARN_TRUNCATED;
    }
    date
}

/// Cuts a time to the range of TIME.
pub fn adjust_time_range(t: &mut MysqlTime, warning: &mut i32) {
    debug_assert!(!check_time_mmssff_range(t));
    if check_time_range_quick(t) {
        t.day = 0;
        t.second_part = 0;
        set_max_hhmmss(t);
        *warning |= MYSQL_TIME_WARN_OUT_OF_RANGE;
    }
    if t.neg && t.hour == 0 && t.minute == 0 && t.second == 0 && t.second_part == 0 {
        t.neg = false;
    }
}

/// Year 70 to 169, given without its century, as 1970 to 2069.
pub fn year_2000_handling(year: u32) -> u32 {
    let year = year.wrapping_add(1900);
    if year < 1900 + YY_PART_YEAR { year + 100 } else { year }
}

/// Days since 0000-00-00, which is 0.
pub fn calc_daynr(year: u32, month: u32, day: u32) -> i64 {
    let (mut y, month) = (year as i32, month as i32);
    if y == 0 && month == 0 {
        return 0;
    }
    let mut delsum = (365 * y + 31 * (month - 1) + day as i32) as i64;
    if month <= 2 {
        y -= 1;
    } else {
        delsum -= (month as i64 * 4 + 23) / 10;
    }
    let temp = ((y / 100 + 1) * 3) / 4;
    delsum + (y / 4) as i64 - temp as i64
}

fn validate_my_time(t: &MysqlTime) -> bool {
    (MYTIME_MIN_YEAR..=MYTIME_MAX_YEAR).contains(&t.year)
}

pub fn is_time_t_valid_for_timestamp(x: i64) -> bool {
    (MYTIME_MIN_VALUE..=MYTIME_MAX_VALUE).contains(&x)
}

/// Seconds by which `t` lies behind `tm`, which is at most about a day away.
fn time_minus_tm(t: &MysqlTime, tm: &Tm) -> i64 {
    let days = match t.day as i64 - tm.mday as i64 {
        ..-1 => 1, // the month has wrapped
        2.. => -1,
        d => d,
    };
    3600 * (days * 24 + (t.hour as i64 - tm.hour as i64))
        + 60 * (t.minute as i64 - tm.min as i64)
        + (t.second as i64 - tm.sec as i64)
}

/// `my_time_zone`: the offset of the system's time zone at the first use, a good first guess for `my_system_gmt_sec`.
fn my_time_zone() -> i64 {
    static MY_TIME_ZONE: OnceLock<i64> = OnceLock::new();
    *MY_TIME_ZONE.get_or_init(|| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let mut t = MysqlTime::default();
        localtime_to_TIME(&mut t, &localtime_r(now));
        t.time_type = TimestampType::Datetime;
        gmt_sec_with_guess(&t, 3600).2
    })
}

/// Seconds since 1970 in UTC of a time in the system's time zone, 0 if it has none; and whether it lies in the hour that is left out
/// in spring, whose end is taken then. Of a time that is there twice it is the first.
pub fn my_system_gmt_sec(t: &MysqlTime) -> (i64, bool) {
    if !validate_my_time(t) {
        return (0, false);
    }
    let (seconds, in_dst_time_gap, _) = gmt_sec_with_guess(t, my_time_zone());
    (seconds, in_dst_time_gap)
}

fn gmt_sec_with_guess(my_time: &MysqlTime, my_time_zone: i64) -> (i64, bool, i64) {
    let mut t = *my_time;
    let mut shift = 0;
    let mut in_dst_time_gap = false;
    if t.year == MYTIME_MAX_YEAR && t.month == 1 && t.day > 4 {
        t.day -= 2;
        shift = 2;
    }
    let days = calc_daynr(t.year, t.month, t.day) - DAYS_AT_TIMESTART;
    let seconds = days * SECONDS_IN_24H + t.hour as i64 * 3600 + (t.minute * 60 + t.second) as i64;
    // The hour less makes sure that of a time that is there twice the first is found.
    let mut tmp = seconds + my_time_zone - 3600;
    let mut current_timezone = my_time_zone;
    let mut l_time = localtime_r(tmp);
    let differs = |l: &Tm| t.hour != l.hour as u32 || t.minute != l.min as u32 || t.second != l.sec as u32;
    let mut tries = 0;
    while tries < 2 && differs(&l_time) {
        let diff = time_minus_tm(&t, &l_time);
        current_timezone += diff + 3600;
        tmp += diff;
        l_time = localtime_r(tmp);
        tries += 1;
    }
    if tries == 2 && t.hour != l_time.hour as u32 {
        // In the gap: on to the next real hour.
        match time_minus_tm(&t, &l_time) {
            3600 => tmp += 3600 - (t.minute * 60) as i64 - t.second as i64,
            -3600 => tmp -= (t.minute * 60 + t.second) as i64,
            _ => {}
        }
        in_dst_time_gap = true;
    }
    tmp += shift * SECONDS_IN_24H;
    if !is_time_t_valid_for_timestamp(tmp) {
        tmp = 0;
    }
    (tmp, in_dst_time_gap, current_timezone)
}

/// The bytes the longest result of the `…_to_str` functions takes, `YYYY-MM-DD hh:mm:ss.ffffff+hh:mm`, with room for wrong values.
pub const MAX_DATE_STRING_REP_LENGTH: usize = 37;

/// Values beyond 99 are printed as 00: they stand in warnings about wrong values only.
fn format_two_digits(value: u32, to: &mut [u8]) {
    write_two_digits(if value >= 100 { 0 } else { value }, to);
}

fn my_useconds_to_str(to: &mut [u8], useconds: u32, dec: u32) -> usize {
    debug_assert!(dec <= DATETIME_MAX_DECIMALS);
    to[0] = b'.';
    let value = useconds as u64 / log_10_int[(DATETIME_MAX_DECIMALS - dec) as usize];
    write_digits(value, dec as usize, &mut to[1..]);
    dec as usize + 1
}

/// `hh:mm:ss[.ffffff]`, with `dec` digits of the fraction; returns the length. `to` has room for `MAX_DATE_STRING_REP_LENGTH` bytes.
pub fn my_time_to_str(t: &MysqlTime, to: &mut [u8], dec: u32) -> usize {
    let mut len = 0;
    if t.neg {
        to[0] = b'-';
        len = 1;
    }
    let hour = t.hour as u64;
    len += write_digits(hour, count_digits(hour).max(2), &mut to[len..]);
    to[len] = b':';
    format_two_digits(t.minute, &mut to[len + 1..]);
    to[len + 3] = b':';
    format_two_digits(t.second, &mut to[len + 4..]);
    len += 6;
    if dec != 0 {
        len += my_useconds_to_str(&mut to[len..], t.second_part, dec);
    }
    len
}

/// `YYYY-MM-DD`
pub fn my_date_to_str(t: &MysqlTime, to: &mut [u8]) -> usize {
    let to = &mut to[..10];
    format_two_digits(t.year / 100, to);
    format_two_digits(t.year % 100, &mut to[2..]);
    to[4] = b'-';
    format_two_digits(t.month, &mut to[5..]);
    to[7] = b'-';
    format_two_digits(t.day, &mut to[8..]);
    10
}

/// `YYYY-MM-DD hh:mm:ss[.ffffff]`, with the time zone if there is one.
pub fn my_datetime_to_str(t: &MysqlTime, to: &mut [u8], dec: u32) -> usize {
    my_date_to_str(t, to);
    let time = &mut to[10..19];
    time[0] = b' ';
    format_two_digits(t.hour, &mut time[1..]);
    time[3] = b':';
    format_two_digits(t.minute, &mut time[4..]);
    time[6] = b':';
    format_two_digits(t.second, &mut time[7..]);
    let mut len = 19;
    if dec != 0 {
        len += my_useconds_to_str(&mut to[len..], t.second_part, dec);
    }
    if t.time_type == TimestampType::DatetimeTz {
        let tzd = t.time_zone_displacement;
        let zone = format!("{:+}:{:02}", tzd / 3600, tzd.unsigned_abs() / 60 % 60);
        to[len..len + zone.len()].copy_from_slice(zone.as_bytes());
        len += zone.len();
    }
    len
}

pub fn my_TIME_to_str(t: &MysqlTime, to: &mut [u8], dec: u32) -> usize {
    match t.time_type {
        TimestampType::Datetime | TimestampType::DatetimeTz => my_datetime_to_str(t, to, dec),
        TimestampType::Date => my_date_to_str(t, to),
        TimestampType::Time => my_time_to_str(t, to, dec),
        TimestampType::None | TimestampType::Error => 0,
    }
}

/// Seconds since 1970 with a fraction of `dec` digits.
pub fn my_timeval_to_str(tm: &MyTimeval, to: &mut [u8], dec: u32) -> usize {
    let mut len = crate::int2str::longlong10_to_str(tm.tv_sec, to, false);
    if dec != 0 {
        len += my_useconds_to_str(&mut to[len..], tm.tv_usec as u32, dec);
    }
    len
}

/// Reads YYMMDD, YYYYMMDD, YYMMDDhhmmss or YYYYMMDDhhmmss; returns it as YYYYMMDDhhmmss, or -1. The warnings are set anew.
pub fn int_to_datetime(mut nr: i64, time_res: &mut MysqlTime, flags: MyTimeFlags, was_cut: &mut i32) -> i64 {
    const YY: i64 = YY_PART_YEAR as i64;
    *was_cut = 0;
    set_zero_time(time_res, TimestampType::Date);
    let known = 'format: {
        if nr == 0 || nr >= 10000101000000 {
            time_res.time_type = TimestampType::Datetime;
            if nr > 99999999999999 {
                *was_cut = MYSQL_TIME_WARN_OUT_OF_RANGE;
                return -1;
            }
            break 'format true;
        }
        if nr < 101 {
            break 'format false;
        }
        if nr <= (YY - 1) * 10000 + 1231 {
            nr = (nr + 20000000) * 1000000; // YYMMDD, 2000-2069
            break 'format true;
        }
        if nr < YY * 10000 + 101 {
            break 'format false;
        }
        if nr <= 991231 {
            nr = (nr + 19000000) * 1000000; // YYMMDD, 1970-1999
            break 'format true;
        }
        if nr <= 99991231 {
            nr *= 1000000;
            break 'format true;
        }
        if nr < 101000000 {
            break 'format false;
        }
        time_res.time_type = TimestampType::Datetime;
        if nr <= (YY - 1) * 10000000000 + 1231235959 {
            nr += 20000000000000; // YYMMDDhhmmss, 2000-2069
            break 'format true;
        }
        if nr < YY * 10000000000 + 101000000 {
            break 'format false;
        }
        if nr <= 991231235959 {
            nr += 19000000000000; // YYMMDDhhmmss, 1970-1999
        }
        true
    };
    if known {
        let (part1, part2) = ((nr / 1000000) as u32, (nr % 1000000) as u32);
        TIME_set_yymmdd(time_res, part1);
        TIME_set_hhmmss(time_res, part2);
        if !check_datetime_range(time_res) && !check_date(time_res, nr != 0, flags, was_cut) {
            return nr;
        }
        // A forbidden zero date keeps its own warning.
        if nr == 0 && flags & TIME_NO_ZERO_DATE != 0 {
            return -1;
        }
    }
    *was_cut = MYSQL_TIME_WARN_TRUNCATED;
    -1
}

/// YYYYMMDDhhmmss
pub fn TIME_to_ulonglong_datetime(t: &MysqlTime) -> u64 {
    TIME_to_ulonglong_date(t) * 1_000_000 + TIME_to_ulonglong_time(t)
}

/// YYYYMMDD
pub fn TIME_to_ulonglong_date(t: &MysqlTime) -> u64 {
    t.year as u64 * 10000 + t.month as u64 * 100 + t.day as u64
}

/// hhmmss; the days are reckoned into the hours already.
pub fn TIME_to_ulonglong_time(t: &MysqlTime) -> u64 {
    t.hour as u64 * 10000 + t.minute as u64 * 100 + t.second as u64
}

pub fn TIME_set_yymmdd(t: &mut MysqlTime, yymmdd: u32) {
    t.day = yymmdd % 100;
    t.month = yymmdd / 100 % 100;
    t.year = yymmdd / 10000;
}

pub fn TIME_set_hhmmss(t: &mut MysqlTime, hhmmss: u32) {
    t.second = hhmmss % 100;
    t.minute = hhmmss / 100 % 100;
    t.hour = hhmmss / 10000;
}

/// The number of a value in the format of its type; 0 if it has none.
pub fn TIME_to_ulonglong(t: &MysqlTime) -> u64 {
    match t.time_type {
        TimestampType::Datetime | TimestampType::DatetimeTz => TIME_to_ulonglong_datetime(t),
        TimestampType::Date => TIME_to_ulonglong_date(t),
        TimestampType::Time => TIME_to_ulonglong_time(t),
        TimestampType::None | TimestampType::Error => 0,
    }
}

pub fn TIME_to_ulonglong_datetime_round(t: &MysqlTime, warnings: &mut i32) -> u64 {
    if t.second_part < 500000 {
        return TIME_to_ulonglong_datetime(t);
    }
    if t.second < 59 {
        return TIME_to_ulonglong_datetime(t) + 1;
    }
    let mut tmp = *t;
    my_datetime_adjust_frac(&mut tmp, 0, warnings, false);
    TIME_to_ulonglong_datetime(&tmp)
}

pub fn TIME_to_ulonglong_time_round(t: &MysqlTime) -> u64 {
    if t.second_part < 500000 {
        return TIME_to_ulonglong_time(t);
    }
    if t.second < 59 {
        return TIME_to_ulonglong_time(t) + 1;
    }
    let mut tmp = *t;
    my_time_adjust_frac(&mut tmp, 0, false);
    TIME_to_ulonglong_time(&tmp)
}

pub fn TIME_to_ulonglong_round(t: &MysqlTime, warnings: &mut i32) -> u64 {
    match t.time_type {
        TimestampType::Time => TIME_to_ulonglong_time_round(t),
        TimestampType::Datetime => TIME_to_ulonglong_datetime_round(t, warnings),
        TimestampType::Date => TIME_to_ulonglong_date(t),
        _ => 0,
    }
}

pub fn TIME_microseconds(t: &MysqlTime) -> f64 {
    t.second_part as f64 / 1000000.0
}

pub fn TIME_to_double_datetime(t: &MysqlTime) -> f64 {
    TIME_to_ulonglong_datetime(t) as f64 + TIME_microseconds(t)
}

pub fn TIME_to_double_time(t: &MysqlTime) -> f64 {
    TIME_to_ulonglong_time(t) as f64 + TIME_microseconds(t)
}

pub fn TIME_to_double(t: &MysqlTime) -> f64 {
    TIME_to_ulonglong(t) as f64 + TIME_microseconds(t)
}

/// The packed number of a datetime, which sorts as the datetime does. From the top: 17 bits year * 13 + month, 5 day, 5 hour, 6 minute,
/// 6 second, 24 microseconds.
pub fn TIME_to_longlong_datetime_packed(t: &MysqlTime) -> i64 {
    let ymd = ((t.year * 13 + t.month) << 5 | t.day) as i64;
    let hms = (t.hour << 12 | t.minute << 6 | t.second) as i64;
    let tmp = my_packed_time_make(ymd << 17 | hms, t.second_part as i64);
    if t.neg { -tmp } else { tmp }
}

/// The packed number of YYYY-00-00.
pub fn year_to_longlong_datetime_packed(year: i64) -> i64 {
    (year * 13) << 5 << 17 << 24
}

/// `TIME_to_longlong_packed`: 0 for a value without a type.
pub fn TIME_to_longlong_packed(t: &MysqlTime) -> i64 {
    match t.time_type {
        TimestampType::Datetime => TIME_to_longlong_datetime_packed(t),
        _ => 0,
    }
}

pub fn TIME_from_longlong_datetime_packed(tmp: i64) -> MysqlTime {
    let neg = tmp < 0;
    let tmp = tmp.wrapping_abs();
    let ymdhms = my_packed_time_get_int_part(tmp);
    let ymd = ymdhms >> 17;
    let ym = ymd >> 5;
    let hms = ymdhms % (1 << 17);
    MysqlTime {
        year: (ym / 13) as u32,
        month: (ym % 13) as u32,
        day: (ymd % (1 << 5)) as u32,
        hour: (hms >> 12) as u32,
        minute: ((hms >> 6) % (1 << 6)) as u32,
        second: (hms % (1 << 6)) as u32,
        second_part: my_packed_time_get_frac_part(tmp) as u32,
        neg,
        time_type: TimestampType::Datetime,
        time_zone_displacement: 0,
    }
}

/// YYYYMMDDhhmmss of a packed DATETIME or TIMESTAMP.
pub fn longlong_from_datetime_packed(packed_value: i64) -> i64 {
    TIME_to_ulonglong_datetime(&TIME_from_longlong_datetime_packed(packed_value)) as i64
}

pub fn double_from_datetime_packed(packed_value: i64) -> f64 {
    longlong_from_datetime_packed(packed_value) as f64 + my_packed_time_get_frac_part(packed_value) as f64 / 1000000.0
}

/// So that the stored bytes sort as unsigned ones.
const DATETIMEF_INT_OFS: i64 = 0x80_0000_0000;

/// The bytes a fraction of `dec` digits takes.
pub const fn fraction_bytes(dec: u32) -> usize {
    dec.div_ceil(2) as usize
}

/// Stores hundredths in one byte, ten-thousandths in two, microseconds in three.
fn store_fraction(frac: i64, ptr: &mut [u8], dec: u32) {
    match dec {
        1 | 2 => ptr[0] = (frac / 10000) as u8,
        3 | 4 => ptr[..2].copy_from_slice(&((frac / 100) as u16).to_be_bytes()),
        5 | 6 => ptr[..3].copy_from_slice(&(frac as u32).to_be_bytes()[1..]),
        _ => {}
    }
}

fn load_fraction(ptr: &[u8], dec: u32) -> i64 {
    match dec {
        1 | 2 => ptr[0] as i64 * 10000,
        3 | 4 => i16::from_be_bytes([ptr[0], ptr[1]]) as i64 * 100,
        5 | 6 => i32::from_be_bytes([ptr[0], ptr[1], ptr[2], 0]) as i64 >> 8,
        _ => 0,
    }
}

/// The packed number of a stored DATETIME: 5 bytes and those of the fraction.
pub fn my_datetime_packed_from_binary(ptr: &[u8], dec: u32) -> i64 {
    let intpart = i64::from_be_bytes([0, 0, 0, ptr[0], ptr[1], ptr[2], ptr[3], ptr[4]]) - DATETIMEF_INT_OFS;
    let frac = match dec {
        1 | 2 => ptr[5] as i8 as i64 * 10000,
        _ => load_fraction(&ptr[5..], dec),
    };
    my_packed_time_make(intpart, frac)
}

/// Stores a packed DATETIME, which has been rounded to `dec` digits.
pub fn my_datetime_packed_to_binary(nr: i64, ptr: &mut [u8], dec: u32) {
    let frac = my_packed_time_get_frac_part(nr);
    debug_assert_eq!(frac % log_10_int[(DATETIME_MAX_DECIMALS - dec) as usize] as i64, 0);
    let int = (my_packed_time_get_int_part(nr) + DATETIMEF_INT_OFS).to_be_bytes();
    ptr[..5].copy_from_slice(&int[3..]);
    store_fraction(frac, &mut ptr[5..], dec);
}

/// A stored TIMESTAMP: 4 bytes and those of the fraction.
pub fn my_timestamp_from_binary(ptr: &[u8], dec: u32) -> MyTimeval {
    MyTimeval {
        tv_sec: u32::from_be_bytes([ptr[0], ptr[1], ptr[2], ptr[3]]) as i64,
        tv_usec: load_fraction(&ptr[4..], dec),
    }
}

/// Stores a TIMESTAMP, which has been rounded to `dec` digits.
pub fn my_timestamp_to_binary(tm: &MyTimeval, ptr: &mut [u8], dec: u32) {
    debug_assert_eq!(
        tm.tv_usec % log_10_int[(DATETIME_MAX_DECIMALS - dec) as usize] as i64,
        0
    );
    ptr[..4].copy_from_slice(&(tm.tv_sec as u32).to_be_bytes());
    store_fraction(tm.tv_usec, &mut ptr[4..], dec);
}

/// The year, month and day of a day number; zeros if it is out of range.
pub fn get_date_from_daynr(daynr: i64) -> (u32, u32, u32) {
    if daynr <= 0 || daynr >= 3652500 {
        return (0, 0, 0);
    }
    let mut year = (daynr * 100 / 36525) as u32;
    let mut day_of_year = if year > 0 {
        let temp = (((year - 1) / 100 + 1) * 3) / 4;
        ((daynr - year as i64 * 365) as u32)
            .wrapping_sub((year - 1) / 4)
            .wrapping_add(temp)
    } else {
        daynr as u32
    };
    let mut days_in_year = calc_days_in_year(year);
    while day_of_year > days_in_year {
        day_of_year -= days_in_year;
        year += 1;
        days_in_year = calc_days_in_year(year);
    }
    let mut leap_day = 0;
    if days_in_year == 366 && day_of_year > 31 + 28 {
        day_of_year -= 1;
        if day_of_year == 31 + 28 {
            leap_day = 1;
        }
    }
    let mut month = 1;
    for &days in &days_in_month {
        if day_of_year <= days as u32 {
            break;
        }
        day_of_year -= days as u32;
        month += 1;
    }
    (year, month, day_of_year + leap_day)
}

/// 0 is Monday, or Sunday if that is the first day of the week.
pub fn calc_weekday(daynr: i64, sunday_first_day_of_week: bool) -> u32 {
    ((daynr + 5 + sunday_first_day_of_week as i64) % 7) as u32
}

/// The number of the week and the year it belongs to. `week_behaviour`: `WEEK_MONDAY_FIRST`; `WEEK_YEAR`: weeks are 1 to 53, so that days
/// at the start of January may belong to the last week of the year before, else that is week 0; `WEEK_FIRST_WEEKDAY`: week 1 is the one
/// with the first Sunday (or Monday), else as in ISO 8601 the first with four days in the year.
pub fn calc_week(t: &MysqlTime, week_behaviour: u32) -> (u32, u32) {
    let daynr = calc_daynr(t.year, t.month, t.day);
    let mut first_daynr = calc_daynr(t.year, 1, 1);
    let monday_first = week_behaviour & WEEK_MONDAY_FIRST != 0;
    let mut week_year = week_behaviour & WEEK_YEAR != 0;
    let first_weekday = week_behaviour & WEEK_FIRST_WEEKDAY != 0;
    let begins_before = |weekday: u32| (first_weekday && weekday != 0) || (!first_weekday && weekday >= 4);

    let mut weekday = calc_weekday(first_daynr, !monday_first);
    let mut year = t.year;
    if t.month == 1 && t.day <= 7 - weekday {
        if !week_year && begins_before(weekday) {
            return (0, year);
        }
        week_year = true;
        year = year.wrapping_sub(1);
        let days = calc_days_in_year(year);
        first_daynr -= days as i64;
        weekday = (weekday + 53 * 7 - days) % 7;
    }
    let days = if begins_before(weekday) {
        daynr - (first_daynr + (7 - weekday) as i64)
    } else {
        daynr - (first_daynr - weekday as i64)
    } as u32;
    if week_year && days >= 52 * 7 {
        weekday = (weekday + calc_days_in_year(year)) % 7;
        if !begins_before(weekday) {
            return (1, year.wrapping_add(1));
        }
    }
    (days / 7 + 1, year)
}

/// A period is YYYYMM or YYMM.
pub fn valid_period(period: i64) -> bool {
    period > 0 && (1..=12).contains(&(period % 100))
}

pub fn convert_period_to_month(period: u64) -> u64 {
    if period == 0 {
        return 0;
    }
    let mut a = period / 100;
    if a < YY_PART_YEAR as u64 {
        a += 2000;
    } else if a < 100 {
        a += 1900;
    }
    (a * 12 + period % 100).wrapping_sub(1)
}

pub fn convert_month_to_period(month: u64) -> u64 {
    if month == 0 {
        return 0;
    }
    let mut year = month / 12;
    if year < 100 {
        year += if year < YY_PART_YEAR as u64 { 2000 } else { 1900 };
    }
    year * 100 + month % 12 + 1
}

/// Adds an interval to a date or datetime. A result outside of the years 0 to 9999 is an error, with a warning.
pub fn date_add_interval(
    ltime: &mut MysqlTime,
    int_type: IntervalType,
    interval: &Interval,
    warnings: &mut i32,
) -> bool {
    use IntervalType::*;
    const MAX_DAY: u64 = MAX_DAY_NUMBER as u64;
    ltime.neg = false;
    let sign = if interval.neg { -1i64 } else { 1 };
    let done = 'add: {
        match int_type {
            Second | SecondMicrosecond | Microsecond | Minute | Hour | MinuteMicrosecond | MinuteSecond
            | HourMicrosecond | HourSecond | HourMinute | DayMicrosecond | DaySecond | DayMinute | DayHour => {
                ltime.time_type = TimestampType::Datetime;
                let microseconds =
                    (ltime.second_part as i64).wrapping_add(sign.wrapping_mul(interval.second_part as i64));
                let extra_sec = microseconds / 1000000;
                let mut microseconds = microseconds % 1000000;
                if interval.day > MAX_DAY
                    || interval.hour > MAX_DAY * 24
                    || interval.minute > MAX_DAY * 24 * 60
                    || interval.second > MAX_DAY * 24 * 60 * 60
                {
                    break 'add false;
                }
                let add = interval.day * 86400 + interval.hour * 3600 + interval.minute * 60 + interval.second;
                let mut sec = ltime.day.wrapping_sub(1) as i64 * 86400
                    + ltime.hour as i64 * 3600
                    + ltime.minute as i64 * 60
                    + ltime.second as i64
                    + sign * add as i64
                    + extra_sec;
                if microseconds < 0 {
                    microseconds += 1000000;
                    sec -= 1;
                }
                let days = sec.div_euclid(86400);
                let sec = sec.rem_euclid(86400) as u32;
                ltime.second_part = microseconds as u32;
                ltime.second = sec % 60;
                ltime.minute = sec / 60 % 60;
                ltime.hour = sec / 3600;
                let daynr = calc_daynr(ltime.year, ltime.month, 1) + days;
                if !(0..=MAX_DAY_NUMBER).contains(&daynr) {
                    break 'add false;
                }
                (ltime.year, ltime.month, ltime.day) = get_date_from_daynr(daynr);
            }
            Day | Week => {
                let period = calc_daynr(ltime.year, ltime.month, ltime.day) as u64;
                let sum = if interval.neg {
                    period.checked_sub(interval.day)
                } else {
                    period.checked_add(interval.day).filter(|&p| p <= MAX_DAY)
                };
                let Some(sum) = sum else { break 'add false };
                (ltime.year, ltime.month, ltime.day) = get_date_from_daynr(sum as i64);
            }
            Year => {
                if interval.year > 10000 {
                    break 'add false;
                }
                ltime.year = (ltime.year as i64 + sign * interval.year as i64) as u32;
                if ltime.year >= 10000 {
                    break 'add false;
                }
                if ltime.month == 2 && ltime.day == 29 && calc_days_in_year(ltime.year) != 366 {
                    ltime.day = 28;
                }
            }
            YearMonth | Quarter | Month => {
                if interval.month >= (u32::MAX / 2) as u64 || interval.year >= (u32::MAX / 12) as u64 {
                    break 'add false;
                }
                let period = ltime.year as i64 * 12
                    + sign * interval.year as i64 * 12
                    + (ltime.month as i64 - 1)
                    + sign * interval.month as i64;
                if !(0..120000).contains(&period) {
                    break 'add false;
                }
                ltime.year = (period / 12) as u32;
                ltime.month = (period % 12) as u32 + 1;
                let days = days_in_month[ltime.month as usize - 1] as u32;
                if ltime.day > days {
                    ltime.day = days + (ltime.month == 2 && calc_days_in_year(ltime.year) == 366) as u32;
                }
            }
        }
        true
    };
    if !done {
        *warnings |= MYSQL_TIME_WARN_DATETIME_OVERFLOW;
    }
    !done
}

/// Adds nanoseconds and rounds to microseconds, or cuts. A time has microseconds already when they are more than its nanoseconds: then
/// cutting ignores them.
pub fn time_add_nanoseconds_adjust_frac(
    t: &mut MysqlTime,
    nanoseconds: u32,
    warnings: &mut i32,
    truncate: bool,
) -> bool {
    if truncate {
        if t.second_part == 0 {
            t.second_part = nanoseconds / 1000;
        }
        adjust_time_range(t, warnings);
        return false;
    }
    debug_assert!(!check_time_mmssff_range(t));
    if nanoseconds < 500 {
        return false;
    }
    t.second_part += (nanoseconds + 500) / 1000;
    if t.second_part >= 1000000 {
        t.second_part %= 1000000;
        if t.second < 59 {
            t.second += 1;
        } else {
            t.second = 0;
            if t.minute < 59 {
                t.minute += 1;
            } else {
                t.minute = 0;
                t.hour += 1;
            }
        }
    }
    // It can be 838:59:59.000001 now.
    adjust_time_range(t, warnings);
    false
}

/// The same for a datetime.
pub fn datetime_add_nanoseconds_adjust_frac(
    t: &mut MysqlTime,
    nanoseconds: u32,
    warnings: &mut i32,
    truncate: bool,
) -> bool {
    if truncate {
        if t.second_part == 0 {
            t.second_part = nanoseconds / 1000;
        }
        return false;
    }
    if nanoseconds < 500 {
        return false;
    }
    t.second_part += (nanoseconds + 500) / 1000;
    if t.second_part < 1000000 {
        return false;
    }
    t.second_part %= 1000000;
    // date_add_interval() cannot handle bad dates.
    if check_date(t, non_zero_date(t), TIME_NO_ZERO_IN_DATE | TIME_NO_ZERO_DATE, warnings) {
        return true;
    }
    let second = Interval {
        second: 1,
        ..Interval::default()
    };
    if date_add_interval(t, IntervalType::Second, &second, warnings) {
        *warnings |= MYSQL_TIME_WARN_OUT_OF_RANGE;
        return true;
    }
    false
}

/// Half a unit of the last digit kept, in nanoseconds.
const MSEC_ROUND_ADD: [u32; 7] = [500000000, 50000000, 5000000, 500000, 50000, 5000, 0];

/// What of a fraction lies behind the first `decimals` digits.
pub fn my_time_fraction_remainder(nr: i64, decimals: u32) -> i64 {
    nr % log_10_int[(DATETIME_MAX_DECIMALS - decimals) as usize] as i64
}

/// Cuts the fraction to `decimals` digits. There is no negative zero.
pub fn my_time_trunc(t: &mut MysqlTime, decimals: u32) {
    t.second_part -= my_time_fraction_remainder(t.second_part as i64, decimals) as u32;
    if t.time_type == TimestampType::Time && t.neg && !non_zero_time(t) {
        t.neg = false;
    }
}

/// `my_datetime_trunc`
pub fn my_datetime_trunc(t: &mut MysqlTime, decimals: u32) {
    my_time_trunc(t, decimals);
}

pub fn my_timeval_trunc(tv: &mut MyTimeval, decimals: u32) {
    tv.tv_usec -= my_time_fraction_remainder(tv.tv_usec, decimals);
}

/// Rounds, or cuts, a time to `dec` digits.
pub fn my_time_adjust_frac(t: &mut MysqlTime, dec: u32, truncate: bool) -> bool {
    let mut warnings = 0;
    let rc = time_add_nanoseconds_adjust_frac(t, MSEC_ROUND_ADD[dec as usize], &mut warnings, truncate);
    my_time_trunc(t, dec);
    rc
}

pub fn my_datetime_adjust_frac(t: &mut MysqlTime, dec: u32, warnings: &mut i32, truncate: bool) -> bool {
    let rc = datetime_add_nanoseconds_adjust_frac(t, MSEC_ROUND_ADD[dec as usize], warnings, truncate);
    my_time_trunc(t, dec);
    rc
}

pub fn my_timeval_round(tv: &mut MyTimeval, decimals: u32) -> bool {
    tv.tv_usec += (MSEC_ROUND_ADD[decimals as usize] as i64 + 500) / 1000;
    if tv.tv_usec >= 1000000 {
        tv.tv_usec = 0;
        tv.tv_sec += 1;
        if !is_time_t_valid_for_timestamp(tv.tv_sec) {
            tv.tv_sec = MYTIME_MAX_VALUE;
            return true;
        }
    }
    my_timeval_trunc(tv, decimals);
    false
}

/// True if a zero in the date, or a zero date, is there and forbidden.
pub fn check_fuzzy_date(t: &MysqlTime, flags: MyTimeFlags) -> bool {
    (flags & TIME_NO_ZERO_IN_DATE != 0 && (t.month == 0 || t.day == 0))
        || (flags & TIME_NO_ZERO_DATE != 0 && !non_zero_date(t))
}

pub fn non_zero_date(t: &MysqlTime) -> bool {
    t.year != 0 || t.month != 0 || t.day != 0
}

pub fn non_zero_time(t: &MysqlTime) -> bool {
    t.hour != 0 || t.minute != 0 || t.second != 0 || t.second_part != 0
}

pub fn datetime_to_time(t: &mut MysqlTime) {
    t.year = 0;
    t.month = 0;
    t.day = 0;
    t.time_zone_displacement = 0;
    t.time_type = TimestampType::Time;
}

pub fn datetime_to_date(t: &mut MysqlTime) {
    t.hour = 0;
    t.minute = 0;
    t.second = 0;
    t.second_part = 0;
    t.time_zone_displacement = 0;
    t.time_type = TimestampType::Date;
}

pub fn date_to_datetime(t: &mut MysqlTime) {
    t.time_type = TimestampType::Datetime;
}

/// Adds a time to a date. Hours beyond the day, or negative ones, change the date.
pub fn mix_date_and_time(ldate: &mut MysqlTime, t: &MysqlTime) {
    if !t.neg && t.hour < 24 {
        ldate.hour = t.hour;
        ldate.minute = t.minute;
        ldate.second = t.second;
        ldate.second_part = t.second_part;
    } else {
        let sign = if t.neg { 1 } else { -1 };
        let (neg, seconds, useconds) = calc_time_diff(ldate, t, sign);
        debug_assert!(!neg && ldate.year > 0);
        ldate.neg = neg;
        calc_time_from_sec(ldate, seconds % SECONDS_IN_24H, useconds);
        (ldate.year, ldate.month, ldate.day) = get_date_from_daynr(seconds / SECONDS_IN_24H);
    }
    ldate.time_type = TimestampType::Datetime;
}

/// All but the type.
pub fn localtime_to_TIME(to: &mut MysqlTime, from: &Tm) {
    *to = MysqlTime {
        year: ((from.year + 1900) % 10000) as u32,
        month: from.mon as u32 + 1,
        day: from.mday as u32,
        hour: from.hour as u32,
        minute: from.min as u32,
        second: from.sec as u32,
        time_type: to.time_type,
        ..MysqlTime::default()
    };
}

/// A TIME of seconds and microseconds; its sign stays.
pub fn calc_time_from_sec(to: &mut MysqlTime, seconds: i64, microseconds: i64) {
    *to = MysqlTime {
        hour: (seconds / 3600) as u32,
        minute: (seconds % 3600 / 60) as u32,
        second: (seconds % 60) as u32,
        second_part: microseconds as u32,
        neg: to.neg,
        time_type: TimestampType::Time,
        ..*to
    };
    (to.year, to.month, to.day) = (0, 0, 0);
}

/// The difference of the absolute values (their sum if `l_sign` is -1): whether it is negative, seconds, microseconds.
pub fn calc_time_diff(t1: &MysqlTime, t2: &MysqlTime, l_sign: i64) -> (bool, i64, i64) {
    let seconds = |t: &MysqlTime| t.hour as i64 * 3600 + t.minute as i64 * 60 + t.second as i64;
    let days = if t1.time_type == TimestampType::Time {
        t1.day as i64 - l_sign * t2.day as i64
    } else {
        let day2 = if t2.time_type == TimestampType::Time {
            t2.day as i64
        } else {
            calc_daynr(t2.year, t2.month, t2.day)
        };
        calc_daynr(t1.year, t1.month, t1.day) - l_sign * day2
    };
    let microseconds = (days * SECONDS_IN_24H + seconds(t1) - l_sign * seconds(t2)) * 1000000 + t1.second_part as i64
        - l_sign * t2.second_part as i64;
    let abs = microseconds.abs();
    (microseconds < 0, abs / 1000000, abs % 1000000)
}

pub fn my_time_compare(a: &MysqlTime, b: &MysqlTime) -> std::cmp::Ordering {
    (TIME_to_ulonglong_datetime(a), a.second_part).cmp(&(TIME_to_ulonglong_datetime(b), b.second_part))
}
