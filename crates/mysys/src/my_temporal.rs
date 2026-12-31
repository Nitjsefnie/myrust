// Copyright (c) 2024, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, include/my_temporal.h and mysys/my_temporal.cc.

//! `Time_val` and `Date_val`: a TIME and a DATE in one word that compares as the value does. A `Datetime_val` is a [`MysqlTime`].

use crate::my_time::*;

/// `Datetime_val`: in MySQL a subclass of `MYSQL_TIME` that begins as a DATETIME of zeros (`MysqlTime::ZERO_DATETIME`).
pub type DatetimeVal = MysqlTime;

const DIVISORS: [u32; 6] = [1000000, 100000, 10000, 1000, 100, 10];
const MONTH_DAYS: [u32; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
const LEAP_DAYS: [u32; 12] = [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
const SUM_DAYS: [u32; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];

/// `Time_val`: a TIME, -838:59:59 to 838:59:59.
///
/// 24 bits of microseconds, 6 of seconds, 6 of minutes, 11 of hours, and bit 47, which is set for what is not negative. A negative value
/// is the complement of its absolute one, so that values compare as unsigned numbers.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub struct TimeVal(u64);

impl Default for TimeVal {
    fn default() -> TimeVal {
        TimeVal::ZERO
    }
}

const TIME_MULT_SECOND: u64 = 1000000;
const TIME_MULT_MINUTE: u64 = 60000000;
const TIME_MULT_HOUR: u64 = 3600000000;
const BITS_MICROSEC: u64 = 0xFF_FFFF;
const BITS_SIGN: u64 = 0x8000_0000_0000;
const BITS_VALUE: u64 = BITS_SIGN - 1;
const MAX_TIME_VALUE: u64 = BITS_SIGN | 838 << 36 | 59 << 30 | 59 << 24;
const MIN_TIME_VALUE: u64 = BITS_VALUE - (MAX_TIME_VALUE & BITS_VALUE);
const MAX_TIME_MICROSEC: u64 = 838 * TIME_MULT_HOUR + 59 * TIME_MULT_MINUTE + 59 * TIME_MULT_SECOND;

impl TimeVal {
    pub const ZERO: TimeVal = TimeVal(BITS_SIGN);

    /// The parts are in range, and a zero is not negative.
    #[inline]
    pub fn new(negative: bool, hour: u32, minute: u32, second: u32, microsecond: u32) -> TimeVal {
        debug_assert!(hour <= TIME_MAX_HOUR && minute <= 59 && second <= 59 && microsecond <= 999999);
        let value = (hour as u64) << 36 | (minute as u64) << 30 | (second as u64) << 24 | microsecond as u64;
        debug_assert!(!negative || value != 0);
        TimeVal(if negative {
            BITS_VALUE - value
        } else {
            value | BITS_SIGN
        })
    }

    /// `make_time`: `None` if a part is out of range.
    pub fn make_time(negative: bool, hour: u32, minute: u32, second: u32, microsecond: u32) -> Option<TimeVal> {
        if hour > TIME_MAX_HOUR
            || (hour == TIME_MAX_HOUR && microsecond != 0)
            || minute > 59
            || second > 59
            || microsecond > 999999
        {
            return None;
        }
        Some(TimeVal::new(negative, hour, minute, second, microsecond))
    }

    fn from_micro(signed_micro: i64) -> Option<TimeVal> {
        let mut micro = signed_micro.unsigned_abs();
        if micro > MAX_TIME_MICROSEC {
            return None;
        }
        let hour = (micro / TIME_MULT_HOUR) as u32;
        micro %= TIME_MULT_HOUR;
        let minute = (micro / TIME_MULT_MINUTE) as u32;
        micro %= TIME_MULT_MINUTE;
        let second = (micro / TIME_MULT_SECOND) as u32;
        let micro = (micro % TIME_MULT_SECOND) as u32;
        Some(TimeVal::new(signed_micro < 0, hour, minute, second, micro))
    }

    /// The value without its sign, the parts in their places.
    #[inline]
    fn magnitude(self) -> u64 {
        if self.is_negative() {
            BITS_VALUE - self.0
        } else {
            self.0 & BITS_VALUE
        }
    }

    #[inline]
    pub fn is_negative(self) -> bool {
        self.0 & BITS_SIGN == 0
    }

    pub fn hour(self) -> u32 {
        (self.magnitude() >> 36) as u32
    }

    pub fn minute(self) -> u32 {
        (self.magnitude() >> 30 & 63) as u32
    }

    pub fn second(self) -> u32 {
        (self.magnitude() >> 24 & 63) as u32
    }

    pub fn microsecond(self) -> u32 {
        (self.magnitude() & BITS_MICROSEC) as u32
    }

    pub fn for_comparison(self) -> i64 {
        self.0 as i64
    }

    pub fn is_extreme_value(self, positive: bool) -> bool {
        self == TimeVal::extreme_value(!positive)
    }

    /// `set_extreme_value`: 838:59:59 with a sign.
    pub fn extreme_value(negative: bool) -> TimeVal {
        TimeVal(if negative { MIN_TIME_VALUE } else { MAX_TIME_VALUE })
    }

    /// Adds or subtracts; `None` if the result is out of range.
    pub fn add(self, tv: TimeVal, subtract: bool) -> Option<TimeVal> {
        let b = tv.to_microseconds();
        TimeVal::from_micro(self.to_microseconds() + if subtract { -b } else { b })
    }

    /// `add(Interval)`: the interval has no years, months or days.
    pub fn add_interval(self, iv: &Interval, subtract: bool) -> Option<TimeVal> {
        debug_assert!(iv.year == 0 && iv.month == 0 && iv.day == 0);
        let mut micro = 0;
        for (n, unit) in [
            (iv.second_part, 1),
            (iv.second, TIME_MULT_SECOND),
            (iv.minute, TIME_MULT_MINUTE),
            (iv.hour, TIME_MULT_HOUR),
        ] {
            micro += n.checked_mul(unit).filter(|&n| n <= MAX_TIME_MICROSEC)?;
            if micro > MAX_TIME_MICROSEC {
                return None;
            }
        }
        let b = micro as i64;
        TimeVal::from_micro(self.to_microseconds() + if iv.neg ^ subtract { -b } else { b })
    }

    /// The time of a datetime.
    pub fn strip_date(mt: &MysqlTime) -> TimeVal {
        TimeVal::new(mt.neg, mt.hour, mt.minute, mt.second, mt.second_part)
    }

    pub fn to_seconds(self) -> i32 {
        let seconds = (self.hour() * 3600 + self.minute() * 60 + self.second()) as i32;
        if self.is_negative() { -seconds } else { seconds }
    }

    pub fn to_microseconds(self) -> i64 {
        let micro = (self.hour() as u64 * TIME_MULT_HOUR
            + self.minute() as u64 * TIME_MULT_MINUTE
            + self.second() as u64 * TIME_MULT_SECOND
            + self.microsecond() as u64) as i64;
        if self.is_negative() { -micro } else { micro }
    }

    /// hhmmss, rounded: -12:34:56.999999 is -123457.
    pub fn to_int_rounded(self) -> i64 {
        // The sign is that of the value before it was rounded; of zero it makes no difference.
        self.adjust_fraction(0, true).to_int_truncated()
    }

    /// hhmmss: -12:34:56.999999 is -123456.
    pub fn to_int_truncated(self) -> i64 {
        let val = (self.hour() * 10000 + self.minute() * 100 + self.second()) as i64;
        if self.is_negative() { -val } else { val }
    }

    /// hhmmss.ffffff
    pub fn to_double(self) -> f64 {
        let val =
            (self.hour() * 10000 + self.minute() * 100 + self.second()) as f64 + self.microsecond() as f64 / 1000000.0;
        if self.is_negative() { -val } else { val }
    }

    /// True if it has no more than `decimals` digits in its fraction.
    pub fn is_adjusted(self, decimals: u32) -> bool {
        decimals >= DATETIME_MAX_DECIMALS || self.microsecond().is_multiple_of(DIVISORS[decimals as usize])
    }

    pub fn actual_decimals(self) -> u32 {
        let micro = self.microsecond();
        (1..=DATETIME_MAX_DECIMALS)
            .rev()
            .find(|&n| !micro.is_multiple_of(DIVISORS[n as usize - 1]))
            .unwrap_or(0)
    }

    /// Rounds the fraction to `decimals` digits, or cuts it.
    pub fn adjust_fraction(self, decimals: u32, round: bool) -> TimeVal {
        if self.is_adjusted(decimals) {
            return self;
        }
        let divisor = DIVISORS[decimals as usize] as i64;
        let micro = self.to_microseconds();
        let remainder = micro.abs() % divisor;
        let up = if round && remainder >= divisor / 2 { divisor } else { 0 };
        let value = micro.abs() - remainder + up;
        // The largest value has no fraction, so that rounding cannot overflow.
        TimeVal::from_micro(if micro < 0 { -value } else { value }).unwrap_or(self)
    }

    /// Rounds to microseconds.
    pub fn add_nanoseconds_round(self, nanoseconds: i64) -> Option<TimeVal> {
        let half = if nanoseconds < 0 { -500 } else { 500 };
        TimeVal::from_micro(self.to_microseconds() + (nanoseconds + half) / 1000)
    }

    /// Stores 3 bytes and those of the fraction, which has been rounded to `dec` digits.
    pub fn store_time(self, ptr: &mut [u8], dec: u32) {
        debug_assert!(self.is_adjusted(dec));
        let mut val = self.0;
        if self.is_negative() {
            val += 1;
        }
        let bytes = val.to_be_bytes();
        ptr[..3].copy_from_slice(&bytes[2..5]);
        let mut frac = val & BITS_MICROSEC;
        let borrow = self.is_negative() && frac != 0;
        match dec {
            1 | 2 => {
                frac = if borrow {
                    256 - (16777216 - frac) / 10000
                } else {
                    frac / 10000
                };
                ptr[3] = frac as u8;
            }
            3 | 4 => {
                frac = if borrow {
                    65536 - (16777216 - frac) / 100
                } else {
                    frac / 100
                };
                ptr[3..5].copy_from_slice(&(frac as u16).to_be_bytes());
            }
            5 | 6 => ptr[3..6].copy_from_slice(&bytes[5..]),
            _ => {}
        }
    }

    pub fn load_time(ptr: &[u8], dec: u32) -> TimeVal {
        let mut val = u64::from_be_bytes([0, 0, ptr[0], ptr[1], ptr[2], 0, 0, 0]);
        let negative = val & BITS_SIGN == 0;
        val |= match dec {
            1 | 2 if negative && ptr[3] != 0 => 16777216 - (256 - ptr[3] as u64) * 10000,
            1 | 2 => ptr[3] as u64 * 10000,
            3 | 4 => {
                let frac = u16::from_be_bytes([ptr[3], ptr[4]]) as u64;
                if negative && frac != 0 {
                    16777216 - (65536 - frac) * 100
                } else {
                    frac * 100
                }
            }
            5 | 6 => u64::from_be_bytes([0, 0, 0, 0, 0, ptr[3], ptr[4], ptr[5]]),
            _ => 0,
        };
        if negative {
            val = val.wrapping_sub(1) & (BITS_SIGN | BITS_VALUE);
        }
        TimeVal(val)
    }

    /// `[-]hh:mm:ss[.ffffff]` with `dec` digits of the fraction.
    pub fn to_string(self, buffer: &mut [u8], dec: u32) -> usize {
        my_time_to_str(&self.into(), buffer, dec)
    }
}

impl From<TimeVal> for MysqlTime {
    fn from(t: TimeVal) -> MysqlTime {
        MysqlTime {
            hour: t.hour(),
            minute: t.minute(),
            second: t.second(),
            second_part: t.microsecond(),
            neg: t.is_negative(),
            time_type: TimestampType::Time,
            ..MysqlTime::default()
        }
    }
}

/// `Time_val(MYSQL_TIME)`: of a TIME.
impl From<&MysqlTime> for TimeVal {
    fn from(t: &MysqlTime) -> TimeVal {
        debug_assert_eq!(t.time_type, TimestampType::Time);
        TimeVal::strip_date(t)
    }
}

/// `Date_val`: a DATE: 5 bits of days, 4 of months, 14 of years. Months and days can be zero, and days too many for their month.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default, Hash)]
pub struct DateVal(u32);

const DATE_LAST_DAY: u32 = MAX_DAY_NUMBER as u32;

/// Year 0 is none here, though it is one in ISO 8601.
fn is_leap_year(year: u32) -> bool {
    calc_days_in_year(year) == 366
}

fn month_days(year: u32) -> &'static [u32; 12] {
    if is_leap_year(year) { &LEAP_DAYS } else { &MONTH_DAYS }
}

impl DateVal {
    /// 0000-00-00
    pub const ZERO: DateVal = DateVal(0);

    #[inline]
    pub const fn new(year: u32, month: u32, day: u32) -> DateVal {
        debug_assert!(year <= 9999 && month <= 12 && day <= 31);
        DateVal(year << 9 | month << 5 | day)
    }

    /// The date of a day number, 1 to `MAX_DAY_NUMBER`; 1 is 0000-01-01.
    pub fn from_day_number(daynr: u32) -> DateVal {
        debug_assert!(daynr > 0 && daynr <= DATE_LAST_DAY);
        let mut year = ((daynr - 1) as u64 * 10000 / DATE_LAST_DAY as u64) as u32;
        let mut first_day = DateVal::new(year, 1, 1).day_number();
        if first_day > daynr {
            year -= 1;
            first_day = DateVal::new(year, 1, 1).day_number();
        }
        let mut day = daynr - first_day;
        while day >= calc_days_in_year(year) {
            day -= calc_days_in_year(year);
            year += 1;
        }
        let mut month = 0;
        for &days in month_days(year) {
            if day < days {
                break;
            }
            day -= days;
            month += 1;
        }
        DateVal::new(year, month + 1, day + 1)
    }

    /// The date if it is valid by the flags, else the warning.
    pub fn make_date(year: u32, month: u32, day: u32, flags: MyTimeFlags) -> Result<DateVal, i32> {
        if year > 9999 || month > 12 || day > 31 {
            return Err(MYSQL_TIME_WARN_OUT_OF_RANGE);
        }
        let date = DateVal::new(year, month, day);
        match date.check_date(flags) {
            0 => Ok(date),
            warning => Err(warning),
        }
    }

    pub fn year(self) -> u32 {
        self.0 >> 9 & 0x3FFF
    }

    pub fn month(self) -> u32 {
        self.0 >> 5 & 15
    }

    pub fn day(self) -> u32 {
        self.0 & 31
    }

    pub fn is_zero_date(self) -> bool {
        self.0 == 0
    }

    pub fn for_comparison(self) -> i32 {
        self.0 as i32
    }

    /// 0, or the warning that says what is wrong.
    pub fn check_date(self, flags: MyTimeFlags) -> i32 {
        if flags & TIME_NO_ZERO_DATE != 0 && self.0 == 0 {
            return MYSQL_TIME_WARN_ZERO_DATE;
        }
        if flags & TIME_NO_ZERO_IN_DATE != 0 && self.0 != 0 && (self.month() == 0 || self.day() == 0) {
            return MYSQL_TIME_WARN_ZERO_IN_DATE;
        }
        if flags & TIME_NO_INVALID_DATES != 0
            && self.month() != 0
            && self.day() > month_days(self.year())[self.month() as usize - 1]
        {
            return MYSQL_TIME_WARN_OUT_OF_RANGE;
        }
        0
    }

    /// 0000-01-01 is 1. Neither month nor day is zero.
    pub fn day_number(self) -> u32 {
        debug_assert!(self.month() != 0 && self.day() != 0);
        let y = self.year();
        y * 365 + y / 4 - y / 100 + y / 400 + SUM_DAYS[self.month() as usize - 1] + self.day()
            - (self.month() <= 2 && is_leap_year(y)) as u32
    }

    /// Adds or subtracts years and months, or days; `None` if there is no such date or this one has zeros in it.
    pub fn add(self, iv: &Interval, subtract: bool) -> Option<DateVal> {
        if self.month() == 0 || self.day() == 0 {
            return None;
        }
        let sign = if subtract ^ iv.neg { -1 } else { 1 };
        if iv.year != 0 || iv.month != 0 {
            if iv.month >= 9999 * 12 || iv.year >= 9999 {
                return None;
            }
            let period = (self.year() * 12 + self.month() - 1) as i32 + sign * (iv.year as i32 * 12 + iv.month as i32);
            if !(0..10000 * 12).contains(&period) {
                return None;
            }
            let (year, month) = (period as u32 / 12, period as u32 % 12);
            let day = self.day().min(month_days(year)[month as usize]);
            Some(DateVal::new(year, month + 1, day))
        } else if iv.day != 0 {
            if iv.day > MAX_DAY_NUMBER as u64 {
                return None;
            }
            let period = self.day_number() as i64 + sign as i64 * iv.day as i64;
            (1..=MAX_DAY_NUMBER)
                .contains(&period)
                .then(|| DateVal::from_day_number(period as u32))
        } else {
            Some(self)
        }
    }

    /// `set_last_day_of_month`: the month is not zero.
    pub fn last_day_of_month(self) -> DateVal {
        let day = month_days(self.year())[self.month() as usize - 1];
        DateVal::new(self.year(), self.month(), day)
    }

    /// The date of a datetime.
    pub fn strip_time(mt: &MysqlTime) -> DateVal {
        DateVal::new(mt.year, mt.month, mt.day)
    }

    /// The datetime at 00:00:00.
    pub fn to_datetime(self) -> MysqlTime {
        MysqlTime::datetime(self.year(), self.month(), self.day(), 0, 0, 0, 0)
    }

    /// YYYYMMDD
    pub fn to_int(self) -> i32 {
        (self.year() * 10000 + self.month() * 100 + self.day()) as i32
    }

    pub fn to_double(self) -> f64 {
        self.to_int() as f64
    }

    /// Stores 3 bytes, the lowest first.
    pub fn store_date(self, ptr: &mut [u8]) {
        ptr[..3].copy_from_slice(&self.0.to_le_bytes()[..3]);
    }

    pub fn load_date(ptr: &[u8]) -> DateVal {
        DateVal(u32::from_le_bytes([ptr[0], ptr[1], ptr[2], 0]))
    }

    /// `YYYY-MM-DD`
    pub fn to_string(self, buffer: &mut [u8]) -> usize {
        my_date_to_str(&self.into(), buffer)
    }
}

impl From<DateVal> for MysqlTime {
    fn from(d: DateVal) -> MysqlTime {
        MysqlTime {
            year: d.year(),
            month: d.month(),
            day: d.day(),
            time_type: TimestampType::Date,
            ..MysqlTime::default()
        }
    }
}

/// `Date_val(MYSQL_TIME)`: of a DATE.
impl From<&MysqlTime> for DateVal {
    fn from(t: &MysqlTime) -> DateVal {
        debug_assert_eq!(t.time_type, TimestampType::Date);
        DateVal::strip_time(t)
    }
}
