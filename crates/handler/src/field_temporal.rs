// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/field.cc (Field_temporal, Field_date, Field_time, Field_datetime, Field_timestamp).

//! Dates and times in a record.

#![allow(non_snake_case)] // functions keep the names they have in MySQL

use crate::{Field, FieldKind, Record, TypeConversionStatus, TypeConversionStatus::*};
use mysys::decimal::{LlDiv, double2lldiv_t};
use mysys::my_decimal::*;
use mysys::my_time::*;
use mysys::sql_time::{datetime_with_no_zero_in_date_to_timeval, time_of};
use mysys::tztime::TimeZone;
use mysys::{DateVal, DatetimeVal, MyDecimal, MysqlTime, TimeVal, TimestampType};
use session::sql_time::{self as sql_time, *};
use session::{MODE_NO_ZERO_DATE, MODE_TIME_TRUNCATE_FRACTIONAL, Reported, Severity, Thd};
use strings::{CharsetInfo, SqlString, my_charset_latin1};

/// `time_warning_to_type_conversion_status`
fn status_of(warnings: i32) -> TypeConversionStatus {
    if warnings & MYSQL_TIME_NOTE_TRUNCATED != 0 {
        NoteTimeTruncated
    } else if warnings & MYSQL_TIME_WARN_OUT_OF_RANGE != 0 {
        WarnOutOfRange
    } else if warnings & MYSQL_TIME_WARN_TRUNCATED != 0 {
        NoteTruncated
    } else if warnings & (MYSQL_TIME_WARN_ZERO_DATE | MYSQL_TIME_WARN_ZERO_IN_DATE) != 0 {
        ErrBadValue
    } else {
        Ok
    }
}

const ZERO_DATE: i32 = MYSQL_TIME_WARN_ZERO_DATE | MYSQL_TIME_WARN_ZERO_IN_DATE;

/// Storing.
impl Field {
    /// `date_flags`: which dates the SQL mode lets in the column.
    pub fn date_flags(&self, thd: &Thd) -> MyTimeFlags {
        let mode = thd.variables.sql_mode;
        let truncate = if mode & MODE_TIME_TRUNCATE_FRACTIONAL != 0 {
            TIME_FRAC_TRUNCATE
        } else {
            0
        };
        match self.kind {
            FieldKind::Time => truncate,
            FieldKind::Timestamp => {
                let zero = if mode & MODE_NO_ZERO_DATE != 0 {
                    TIME_NO_ZERO_DATE
                } else {
                    0
                };
                TIME_NO_ZERO_IN_DATE | TIME_NO_INVALID_DATES | zero | truncate
            }
            _ => datetime_conversion_flags(thd),
        }
    }

    fn timestamp_type(&self) -> TimestampType {
        match self.kind {
            FieldKind::Date => TimestampType::Date,
            FieldKind::Time => TimestampType::Time,
            _ => TimestampType::Datetime,
        }
    }

    fn put_time(&self, row: &mut Record, time: TimeVal) {
        time.store_time(&mut row.buf[self.offset as usize..], self.dec.into());
    }

    fn put_date(&self, row: &mut Record, date: DateVal) {
        date.store_date(&mut row.buf[self.offset as usize..]);
    }

    fn put_datetime_packed(&self, row: &mut Record, nr: i64) {
        my_datetime_packed_to_binary(nr, &mut row.buf[self.offset as usize..], self.dec.into());
    }

    fn put_timestamp(&self, row: &mut Record, tm: &MyTimeval) {
        my_timestamp_to_binary(tm, &mut row.buf[self.offset as usize..], self.dec.into());
    }

    /// `Field_temporal::set_warnings`: true if one became an error.
    #[cold]
    fn set_warnings(&self, thd: &mut Thd, value: ErrConvString, warnings: i32) -> bool {
        let mut truncate_incremented = false;
        let mut set = |thd: &mut Thd, level, code| {
            let increment = !truncate_incremented as u64;
            truncate_incremented = true;
            self.set_datetime_warning(thd, level, code, &value, increment)
        };
        if warnings & MYSQL_TIME_WARN_TRUNCATED != 0 && set(thd, Severity::Warning, errors::WARN_DATA_TRUNCATED) {
            return true;
        }
        if warnings & (MYSQL_TIME_WARN_OUT_OF_RANGE | ZERO_DATE) != 0
            && set(thd, Severity::Warning, errors::ER_WARN_DATA_OUT_OF_RANGE)
        {
            return true;
        }
        if warnings & MYSQL_TIME_WARN_INVALID_TIMESTAMP != 0
            && set(thd, Severity::Warning, errors::ER_WARN_INVALID_TIMESTAMP)
        {
            return true;
        }
        warnings & MYSQL_TIME_NOTE_TRUNCATED != 0
            && warnings & MYSQL_TIME_WARN_TRUNCATED == 0
            && set(thd, Severity::Note, errors::WARN_DATA_TRUNCATED)
    }

    /// `set_datetime_warning`: in strict mode "Incorrect date value", else that the value was cut.
    fn set_datetime_warning(
        &self,
        thd: &mut Thd,
        level: Severity,
        code: u32,
        value: &ErrConvString,
        increment: u64,
    ) -> bool {
        ((!thd.is_ignore && thd.strict_mode_applies()) || self.set_warning(thd, level, code, increment))
            && make_truncated_value_warning(
                thd,
                level,
                value,
                self.timestamp_type(),
                Some(self.field_name.as_bytes()),
            )
            .is_err()
    }

    /// `convert_number_to_TIME`: what `Err` says has been done to the field already.
    fn convert_number_to_TIME(
        &self,
        thd: &mut Thd,
        row: &mut Record,
        nr: i64,
        unsigned: bool,
        mut nanoseconds: i32,
        ltime: &mut MysqlTime,
        warnings: &mut i32,
    ) -> TypeConversionStatus {
        let flags = self.date_flags(thd);
        let truncate = flags & TIME_FRAC_TRUNCATE != 0;
        if matches!(self.kind, FieldKind::Time) {
            if unsigned && nr < 0 {
                *warnings |= MYSQL_TIME_WARN_OUT_OF_RANGE;
                set_max_time(ltime, false);
                let _ = self.temporal_store_internal(thd, row, ltime, warnings);
                return WarnOutOfRange;
            }
            if int_to_time(nr, ltime, warnings) {
                let _ = self.temporal_store_internal(thd, row, ltime, warnings);
                return WarnOutOfRange;
            }
            ltime.neg |= nanoseconds < 0;
            nanoseconds = nanoseconds.abs();
            ltime.second_part = 0;
            if time_add_nanoseconds_adjust_frac(ltime, nanoseconds as u32, warnings, truncate) {
                return status_of(*warnings);
            }
            return Ok;
        }
        if nr < 0 || nanoseconds < 0 {
            let _ = self.reset(row);
            *warnings |= MYSQL_TIME_WARN_OUT_OF_RANGE;
            return WarnOutOfRange;
        }
        if int_to_datetime(nr, ltime, flags, warnings) == -1 {
            let _ = self.reset(row);
            return ErrBadValue;
        }
        if ltime.time_type == TimestampType::Date && nanoseconds != 0 {
            *warnings |= MYSQL_TIME_WARN_TRUNCATED;
            return NoteTruncated;
        }
        ltime.second_part = 0;
        let failed = datetime_add_nanoseconds_adjust_frac(ltime, nanoseconds as u32, warnings, truncate);
        propagate_datetime_overflow(thd, warnings);
        if failed {
            let _ = self.reset(row);
            return WarnOutOfRange;
        }
        Ok
    }

    pub(crate) fn temporal_store_int(
        &self,
        thd: &mut Thd,
        row: &mut Record,
        nr: i64,
        unsigned: bool,
    ) -> TypeConversionStatus {
        let mut warnings = 0;
        let mut ltime = MysqlTime::default();
        let mut status = self.convert_number_to_TIME(thd, row, nr, unsigned, 0, &mut ltime, &mut warnings);
        if matches!(status, Ok | NoteTruncated) {
            status = self.temporal_store_internal(thd, row, &ltime, &mut warnings);
        } else if warnings & ZERO_DATE != 0 && !thd.is_strict_mode() {
            status = NoteTimeTruncated;
        }
        if warnings != 0 && self.set_warnings(thd, ErrConvString::from_longlong(nr, unsigned), warnings) {
            return ErrBadValue;
        }
        status
    }

    fn store_lldiv_t(
        &self,
        thd: &mut Thd,
        row: &mut Record,
        lld: LlDiv,
        value: impl Into<ErrConvString>,
    ) -> TypeConversionStatus {
        let mut warnings = 0;
        let mut ltime = MysqlTime::default();
        let nanoseconds = lld.rem as i32;
        let mut status = self.convert_number_to_TIME(thd, row, lld.quot, false, nanoseconds, &mut ltime, &mut warnings);
        if matches!(status, Ok | NoteTruncated) {
            status = self.store_internal_adjust_frac(thd, row, &mut ltime, &mut warnings);
        }
        if warnings != 0 && self.set_warnings(thd, value.into(), warnings) {
            return ErrBadValue;
        }
        status
    }

    pub(crate) fn temporal_store_decimal(
        &self,
        thd: &mut Thd,
        row: &mut Record,
        d: &MyDecimal,
    ) -> TypeConversionStatus {
        let (_, lld) = my_decimal2lldiv_t(&mut (), 0, d);
        self.store_lldiv_t(thd, row, lld, d)
    }

    pub(crate) fn temporal_store_real(&self, thd: &mut Thd, row: &mut Record, nr: f64) -> TypeConversionStatus {
        let (_, lld) = double2lldiv_t(nr);
        self.store_lldiv_t(thd, row, lld, nr)
    }

    pub(crate) fn temporal_store_str(
        &self,
        thd: &mut Thd,
        row: &mut Record,
        s: &[u8],
        cs: &CharsetInfo,
    ) -> TypeConversionStatus {
        let mut ltime = MysqlTime::default();
        let mut status = MysqlTimeStatus::default();
        let flags = self.date_flags(thd);
        let failed = if matches!(self.kind, FieldKind::Time) {
            sql_time::str_to_time(s, cs, &mut ltime, flags, &mut status)
        } else {
            let failed = sql_time::str_to_datetime(s, cs, &mut ltime, flags, &mut status);
            propagate_datetime_overflow(thd, &mut status.warnings);
            failed
        };
        let mut result;
        if failed {
            let _ = self.reset(row);
            result = if status.warnings & ZERO_DATE != 0 && !thd.is_strict_mode() {
                NoteTimeTruncated
            } else {
                ErrBadValue
            };
        } else {
            check_deprecated_datetime_format(thd, cs, &mut status);
            if ltime.time_type == TimestampType::DatetimeTz {
                let mut tmp = ltime;
                if convert_time_zone_displacement(thd, &mut tmp).is_err() {
                    return ErrBadValue;
                }
                let tz = thd.time_zone();
                if datetime_with_no_zero_in_date_to_timeval(&tmp, &tz, &mut status.warnings).is_none() {
                    if status.warnings != 0 {
                        self.set_warnings(thd, ErrConvString::from_bytes(s, cs), status.warnings);
                    }
                    return WarnOutOfRange;
                }
            }
            result = status_of(status.warnings);
            result = result.max(self.store_internal_adjust_frac(thd, row, &mut ltime, &mut status.warnings));
        }
        if status.warnings != 0 && self.set_warnings(thd, ErrConvString::from_bytes(s, cs), status.warnings) {
            return ErrBadValue;
        }
        result
    }

    /// `store_internal_adjust_frac`: with the digits of the fraction that the column has.
    fn store_internal_adjust_frac(
        &self,
        thd: &mut Thd,
        row: &mut Record,
        ltime: &mut MysqlTime,
        warnings: &mut i32,
    ) -> TypeConversionStatus {
        let truncate = self.date_flags(thd) & TIME_FRAC_TRUNCATE != 0;
        if matches!(self.kind, FieldKind::Time) {
            if my_time_adjust_frac(ltime, self.dec.into(), truncate) {
                return WarnOutOfRange;
            }
        } else {
            let failed = my_datetime_adjust_frac(ltime, self.dec.into(), warnings, truncate);
            propagate_datetime_overflow(thd, warnings);
            if failed {
                let _ = self.reset(row);
                return status_of(*warnings);
            }
        }
        self.temporal_store_internal(thd, row, ltime, warnings)
    }

    /// `convert_TIME_to_timestamp`: zero if there is no such moment.
    fn to_timestamp(&self, t: &MysqlTime, tz: &TimeZone, warnings: &mut i32) -> MyTimeval {
        match datetime_with_no_zero_in_date_to_timeval(t, tz, warnings) {
            Some(tm) if tm.tv_sec <= TYPE_TIMESTAMP_MAX_VALUE => tm,
            tm => {
                if tm.is_some() {
                    *warnings |= MYSQL_TIME_WARN_OUT_OF_RANGE;
                }
                MyTimeval::default()
            }
        }
    }

    /// `store_internal`
    fn temporal_store_internal(
        &self,
        thd: &mut Thd,
        row: &mut Record,
        ltime: &MysqlTime,
        warnings: &mut i32,
    ) -> TypeConversionStatus {
        let mut t = *ltime;
        if matches!(self.kind, FieldKind::Timestamp) {
            let tz = thd.time_zone();
            let tm = self.to_timestamp(&t, &tz, warnings);
            self.put_timestamp(row, &tm);
            return status_of(*warnings);
        }
        if convert_time_zone_displacement(thd, &mut t).is_err() {
            return ErrBadValue;
        }
        let lost = match self.kind {
            FieldKind::Time => {
                if t.time_type != TimestampType::Time {
                    datetime_to_time(&mut t);
                }
                self.put_time(row, time_of(&t));
                non_zero_date(ltime)
            }
            FieldKind::Date => {
                self.put_date(row, DateVal::strip_time(&t));
                non_zero_time(&t)
            }
            _ => {
                self.put_datetime_packed(row, TIME_to_longlong_datetime_packed(&t));
                false
            }
        };
        if lost {
            *warnings |= MYSQL_TIME_NOTE_TRUNCATED;
            return NoteTimeTruncated;
        }
        Ok
    }

    pub(crate) fn temporal_store_time(
        &self,
        thd: &mut Thd,
        row: &mut Record,
        time: TimeVal,
        dec: u8,
    ) -> TypeConversionStatus {
        if matches!(self.kind, FieldKind::Time) {
            let time = if dec > self.dec {
                let round = thd.variables.sql_mode & MODE_TIME_TRUNCATE_FRACTIONAL == 0;
                time.adjust_fraction(self.dec.into(), round)
            } else {
                time
            };
            self.put_time(row, time);
            return Ok;
        }
        let mut dt = time_to_datetime(thd, time);
        let mut warnings = 0;
        let status = self.store_internal_adjust_frac(thd, row, &mut dt, &mut warnings);
        if warnings != 0 && self.set_warnings(thd, ErrConvString::from_time(&time.into(), self.dec.into()), warnings) {
            return ErrBadValue;
        }
        status
    }

    pub(crate) fn temporal_store_date(&self, thd: &mut Thd, row: &mut Record, date: DateVal) -> TypeConversionStatus {
        match self.kind {
            FieldKind::Time => {
                self.put_time(row, TimeVal::ZERO);
                Ok
            }
            FieldKind::Date => {
                let warnings = date.check_date(self.date_flags(thd));
                if warnings == 0 {
                    self.put_date(row, date);
                    return Ok;
                }
                if self.set_warnings(thd, date.into(), warnings) {
                    return ErrBadValue;
                }
                self.put_date(row, DateVal::ZERO);
                status_of(warnings)
            }
            // `Field::store_date`: as text.
            _ => {
                let mut text = SqlString::new(my_charset_latin1);
                sql_time::my_TIME_to_str(&date.into(), &mut text, 0);
                self.temporal_store_str(thd, row, text.as_bytes(), my_charset_latin1)
            }
        }
    }

    pub(crate) fn temporal_store_datetime(
        &self,
        thd: &mut Thd,
        row: &mut Record,
        t: &MysqlTime,
    ) -> TypeConversionStatus {
        let mut t = *t;
        let mut warnings = 0;
        if matches!(self.kind, FieldKind::Time) {
            return self.store_internal_adjust_frac(thd, row, &mut t, &mut warnings);
        }
        let status = match t.time_type {
            TimestampType::Datetime | TimestampType::DatetimeTz => {
                if check_date(&t, non_zero_date(&t), self.date_flags(thd), &mut warnings) {
                    let _ = self.reset(row);
                    status_of(warnings)
                } else {
                    self.store_internal_adjust_frac(thd, row, &mut t, &mut warnings)
                }
            }
            _ => {
                warnings |= MYSQL_TIME_WARN_TRUNCATED;
                let _ = self.reset(row);
                WarnTruncated
            }
        };
        if warnings != 0 && self.set_warnings(thd, ErrConvString::from_time(&t, self.dec.into()), warnings) {
            return ErrBadValue;
        }
        status
    }

    /// `store_timestamp`: a moment, rounded to the digits of the column.
    pub fn store_timestamp(&self, thd: &mut Thd, row: &mut Record, tm: &MyTimeval) {
        let mut tm = *tm;
        if my_time_fraction_remainder(tm.tv_usec, self.dec.into()) != 0 {
            my_timeval_round(&mut tm, self.dec.into());
        }
        if matches!(self.kind, FieldKind::Timestamp) {
            self.put_timestamp(row, &tm);
        } else {
            let t = gmt_timeval_to_TIME(&thd.time_zone(), &tm);
            let _ = self.temporal_store_internal(thd, row, &t, &mut 0);
        }
    }

    /// `Item_func_now_local::store_in`: the value of DEFAULT NOW and ON UPDATE NOW.
    pub fn store_now(&self, thd: &mut Thd, row: &mut Record) {
        let tm = thd.query_start_timeval_trunc(self.dec.into());
        self.set_notnull(row);
        self.store_timestamp(thd, row, &tm);
    }

    /// `store_packed`: of the format of `val_date_temporal`.
    pub(crate) fn temporal_store_packed(&self, thd: &mut Thd, row: &mut Record, nr: i64) -> TypeConversionStatus {
        match self.kind {
            FieldKind::Datetime => {
                self.put_datetime_packed(row, nr);
                Ok
            }
            FieldKind::Timestamp => self.temporal_store_datetime(thd, row, &TIME_from_longlong_datetime_packed(nr)),
            _ => self.temporal_store_int(thd, row, nr, false),
        }
    }

    /// `validate_stored_val`: a default from the time of another SQL mode.
    pub fn validate_stored_val(&self, thd: &mut Thd, row: &Record) -> TypeConversionStatus {
        let no_date = !self.is_temporal() || matches!(self.kind, FieldKind::Time);
        let zero_allowed = matches!(self.kind, FieldKind::Timestamp) && !thd.variables.explicit_defaults_for_timestamp;
        if no_date || zero_allowed || self.is_null(row) {
            return Ok;
        }
        let mut t = self.get_date_internal(thd, row).unwrap_or_default();
        let mut warnings = 0;
        let mut status = Ok;
        if check_date(&t, non_zero_date(&t), self.date_flags(thd), &mut warnings) {
            status = status_of(warnings);
        }
        if warnings != 0 {
            t.time_type = self.timestamp_type();
            if self.set_warnings(thd, ErrConvString::from_time(&t, self.dec.into()), warnings) {
                return ErrBadValue;
            }
        }
        status
    }
}

/// `Time_zone::gmt_sec_to_TIME(MYSQL_TIME *, my_timeval)`
fn gmt_timeval_to_TIME(tz: &TimeZone, tm: &MyTimeval) -> MysqlTime {
    let mut t = tz.gmt_sec_to_TIME(tm.tv_sec);
    t.second_part = tm.tv_usec as u32;
    t
}

/// Reading.
impl Field {
    pub(crate) fn time_at(&self, row: &Record) -> TimeVal {
        TimeVal::load_time(self.ptr(row), self.dec.into())
    }

    pub(crate) fn date_at(&self, row: &Record) -> DateVal {
        DateVal::load_date(self.ptr(row))
    }

    /// `get_timestamp`: the moment that stands in a TIMESTAMP.
    pub(crate) fn timestamp_at(&self, row: &Record) -> MyTimeval {
        my_timestamp_from_binary(self.ptr(row), self.dec.into())
    }

    /// `get_date_internal`; `None` is the zero of a TIMESTAMP.
    pub(crate) fn get_date_internal(&self, thd: &mut Thd, row: &Record) -> Option<MysqlTime> {
        match self.kind {
            FieldKind::Date => {
                let date = self.date_at(row);
                Some(MysqlTime {
                    year: date.year(),
                    month: date.month(),
                    day: date.day(),
                    time_type: TimestampType::Date,
                    ..MysqlTime::default()
                })
            }
            FieldKind::Datetime => Some(TIME_from_longlong_datetime_packed(my_datetime_packed_from_binary(
                self.ptr(row),
                self.dec.into(),
            ))),
            _ => {
                let tm = self.timestamp_at(row);
                (tm.tv_sec != 0).then(|| gmt_timeval_to_TIME(&thd.time_zone(), &tm))
            }
        }
    }

    pub(crate) fn temporal_val_int(&self, thd: &mut Thd, row: &Record) -> Result<i64, Reported> {
        match self.kind {
            FieldKind::Time => Result::Ok(self.time_at(row).to_int_rounded()),
            FieldKind::Date => Result::Ok(self.date_at(row).to_int().into()),
            _ => {
                let Some(t) = self.get_date_internal(thd, row) else {
                    return Result::Ok(0);
                };
                let mut warnings = 0;
                let nr = TIME_to_ulonglong_datetime_round(&t, &mut warnings);
                propagate_datetime_overflow(thd, &mut warnings);
                Result::Ok(nr as i64)
            }
        }
    }

    pub(crate) fn temporal_val_real(&self, thd: &mut Thd, row: &Record) -> f64 {
        match self.kind {
            FieldKind::Time => self.time_at(row).to_double(),
            FieldKind::Date => self.date_at(row).to_int().into(),
            _ => self
                .get_date_internal(thd, row)
                .map_or(0.0, |t| TIME_to_double_datetime(&t)),
        }
    }

    pub(crate) fn temporal_val_decimal(&self, thd: &mut Thd, row: &Record) -> MyDecimal {
        let mut value = MyDecimal::ZERO;
        match self.kind {
            FieldKind::Time => time_to_decimal(self.time_at(row), &mut value),
            FieldKind::Date => int2my_decimal(self.date_at(row).to_int().into(), false, &mut value),
            _ => {
                let t = self.get_date_internal(thd, row).unwrap_or(MysqlTime::ZERO_DATETIME);
                datetime_to_decimal(&t, &mut value);
            }
        }
        value
    }

    pub(crate) fn temporal_val_str(&self, thd: &mut Thd, row: &Record, out: &mut SqlString) {
        let mut buf = [0; MAX_DATE_STRING_REP_LENGTH];
        let dec = self.dec.into();
        let length = match self.kind {
            FieldKind::Time => self.time_at(row).to_string(&mut buf, dec),
            FieldKind::Date => self.date_at(row).to_string(&mut buf),
            _ => {
                let t = self.get_date_internal(thd, row).unwrap_or(MysqlTime::ZERO_DATETIME);
                my_datetime_to_str(&t, &mut buf, dec)
            }
        };
        out.copy_from(&buf[..length], my_charset_latin1);
    }

    pub(crate) fn temporal_val_date(&self, thd: &mut Thd, row: &Record, flags: MyTimeFlags) -> Option<DateVal> {
        match self.kind {
            FieldKind::Time => Some(time_to_date(thd, self.time_at(row))),
            FieldKind::Date => {
                let date = self.date_at(row);
                (date.check_date(flags) == 0).then_some(date)
            }
            _ => self
                .temporal_val_datetime(thd, row, flags)
                .map(|t| DateVal::strip_time(&t)),
        }
    }

    pub(crate) fn temporal_val_datetime(&self, thd: &mut Thd, row: &Record, flags: MyTimeFlags) -> Option<DatetimeVal> {
        if matches!(self.kind, FieldKind::Time) {
            return Some(time_to_datetime(thd, self.time_at(row)));
        }
        let Some(mut t) = self.get_date_internal(thd, row) else {
            return (flags & TIME_NO_ZERO_DATE == 0).then_some(MysqlTime::ZERO_DATETIME);
        };
        if !matches!(self.kind, FieldKind::Timestamp) && check_fuzzy_date(&t, flags) {
            return None;
        }
        if matches!(self.kind, FieldKind::Date) {
            date_to_datetime(&mut t);
        }
        Some(t)
    }

    pub(crate) fn temporal_val_time(&self, thd: &mut Thd, row: &Record) -> TimeVal {
        match self.kind {
            FieldKind::Time => self.time_at(row),
            FieldKind::Date => TimeVal::ZERO,
            _ => self
                .temporal_val_datetime(thd, row, 0)
                .map_or(TimeVal::ZERO, |t| TimeVal::strip_date(&t)),
        }
    }

    /// `val_date_temporal`: a number that compares as the value; with `at_utc` a TIMESTAMP as it is, whatever the session's zone.
    pub fn val_date_temporal(&self, thd: &mut Thd, row: &Record, at_utc: bool) -> i64 {
        let t = match self.kind {
            FieldKind::Datetime => return my_datetime_packed_from_binary(self.ptr(row), self.dec.into()),
            FieldKind::Time => Some(time_to_datetime(thd, self.time_at(row))),
            FieldKind::Timestamp if at_utc => {
                let tm = self.timestamp_at(row);
                (tm.tv_sec != 0).then(|| gmt_timeval_to_TIME(&TimeZone::Utc, &tm))
            }
            _ => self.get_date_internal(thd, row),
        };
        t.map_or(0, |t| TIME_to_longlong_datetime_packed(&t))
    }

    /// `get_timestamp`: the value as a moment, and the warnings where there is none.
    pub fn get_timestamp(
        &self,
        thd: &mut Thd,
        row: &Record,
        warnings: &mut i32,
    ) -> Result<Option<MyTimeval>, Reported> {
        if matches!(self.kind, FieldKind::Timestamp) {
            return Result::Ok(Some(self.timestamp_at(row)));
        }
        let Some(t) = self.val_datetime(thd, row, 0)? else {
            return Result::Ok(None);
        };
        Result::Ok(mysys::sql_time::datetime_to_timeval(&t, &thd.time_zone(), warnings))
    }
}
