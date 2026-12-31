// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/impl/utils.cc.

use mysys::tztime::TimeZone;

/// `my_time_t_to_ull_datetime`: `YYYYMMDDhhmmss` in UTC.
pub fn my_time_t_to_ull_datetime(seconds: u64) -> u64 {
    mysys::my_time::TIME_to_ulonglong_datetime(&TimeZone::Utc.gmt_sec_to_TIME(seconds as i64))
}
