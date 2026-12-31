// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/impl/utils.cc.

use mysys::DatetimeVal;
use mysys::tztime::TimeZone;

/// `my_time_t_to_ull_datetime`: `YYYYMMDDhhmmss` in UTC.
pub fn my_time_t_to_ull_datetime(seconds: u64) -> u64 {
    mysys::my_time::TIME_to_ulonglong_datetime(&TimeZone::Utc.gmt_sec_to_TIME(seconds as i64))
}

/// `my_micro_time_to_timeval`, in UTC
pub(crate) fn microseconds_to_datetime(t: u64) -> DatetimeVal {
    let mut time = TimeZone::Utc.gmt_sec_to_TIME((t / 1_000_000) as i64);
    time.second_part = (t % 1_000_000) as u32;
    time
}

pub(crate) fn datetime_to_microseconds(time: &DatetimeVal) -> u64 {
    TimeZone::Utc.TIME_to_gmt_sec(time).0 as u64 * 1_000_000 + u64::from(time.second_part)
}

/// `my_time_t` of `YYYYMMDDhhmmss` in UTC
pub(crate) fn ull_datetime_to_my_time_t(t: u64) -> i64 {
    let part = |from: u64, count: u64| (t / from % count) as u32;
    let time = DatetimeVal {
        year: part(10_000_000_000, 10_000),
        month: part(100_000_000, 100),
        day: part(1_000_000, 100),
        hour: part(10_000, 100),
        minute: part(100, 100),
        second: part(1, 100),
        ..Default::default()
    };
    TimeZone::Utc.TIME_to_gmt_sec(&time).0
}
