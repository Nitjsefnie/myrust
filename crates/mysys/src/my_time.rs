// Copyright (c) 2004, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/my_time.cc, include/my_time.h and include/mysql_time.h.

//! Dates and times. Not ported yet: parsing, formatting, the packed TIME and TIMESTAMP formats, date arithmetic.

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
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

pub fn set_zero_time(tm: &mut MysqlTime, time_type: TimestampType) {
    *tm = MysqlTime {
        time_type,
        ..MysqlTime::default()
    };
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

/// The packed number of a datetime: it sorts as the datetime does.
pub fn TIME_to_longlong_datetime_packed(t: &MysqlTime) -> i64 {
    let ymd = ((t.year * 13 + t.month) << 5 | t.day) as i64;
    let hms = (t.hour << 12 | t.minute << 6 | t.second) as i64;
    let tmp = ((ymd << 17 | hms) << 24) + t.second_part as i64;
    if t.neg { -tmp } else { tmp }
}

pub fn TIME_from_longlong_datetime_packed(tmp: i64) -> MysqlTime {
    let neg = tmp < 0;
    let tmp = tmp.wrapping_abs();
    let ymdhms = tmp >> 24;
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
        second_part: (tmp % (1 << 24)) as u32,
        neg,
        time_type: TimestampType::Datetime,
        time_zone_displacement: 0,
    }
}
