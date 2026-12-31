// Copyright (c) 2007, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_time.cc, sql/sql_time.h; ErrConvString, check_deprecated_datetime_format of sql/sql_error.cc; the formats of
// sql/item_timefunc.cc.

//! Dates and times with a session: conversions that warn, the session's time zone, the time of the statement.
//!
//! A conversion returns `Ok(None)` where the value becomes NULL, after its warning; `Err` when strict mode has made the warning an error.

#![allow(non_snake_case)] // functions keep the names they have in MySQL

use crate::sql_error::{Reported, Severity};
use crate::sql_mode::*;
use crate::sys_str::SysStr;
use crate::thd::{Slot, Thd};
use mysys::decimal::*;
use mysys::dtoa::{GcvtArg, my_gcvt};
use mysys::my_decimal::{DECIMAL_MAX_STR_LENGTH, my_decimal2lldiv_t};
use mysys::my_time::{self, *};
use mysys::sql_time::*;
use mysys::tztime::{self, MY_TZ_OFFSET0, TimeZone};
use mysys::{DateVal, DatetimeVal, MyDecimal, MysqlTime, TimeVal, TimestampType};
use std::sync::Arc;
use strings::{CharsetInfo, SqlString, my_charset_bin};

type Converted<T> = Result<Option<T>, Reported>;

/// `Known_date_time_format`: the formats of `GET_FORMAT`.
pub struct KnownDateTimeFormat {
    pub format_name: &'static str,
    pub date_format: &'static str,
    pub datetime_format: &'static str,
    pub time_format: &'static str,
}

const fn known(
    name: &'static str,
    date: &'static str,
    datetime: &'static str,
    time: &'static str,
) -> KnownDateTimeFormat {
    KnownDateTimeFormat {
        format_name: name,
        date_format: date,
        datetime_format: datetime,
        time_format: time,
    }
}

pub static KNOWN_DATE_TIME_FORMATS: [KnownDateTimeFormat; 5] = [
    known("USA", "%m.%d.%Y", "%Y-%m-%d %H.%i.%s", "%h:%i:%s %p"),
    known("JIS", "%Y-%m-%d", "%Y-%m-%d %H:%i:%s", "%H:%i:%s"),
    known("ISO", "%Y-%m-%d", "%Y-%m-%d %H:%i:%s", "%H:%i:%s"),
    known("EUR", "%d.%m.%Y", "%Y-%m-%d %H.%i.%s", "%H.%i.%s"),
    known("INTERNAL", "%Y%m%d", "%Y%m%d%H%i%s", "%H%i%s"),
];
/// What `%r` and `%T` stand for.
pub const TIME_AMPM_FORMAT: &str = "%I:%i:%S %p";
pub const TIME_24HRS_FORMAT: &str = "%H:%i:%S";

pub fn get_date_time_format_str(format: &KnownDateTimeFormat, time_type: TimestampType) -> &'static str {
    match time_type {
        TimestampType::Date => format.date_format,
        TimestampType::Time => format.time_format,
        _ => format.datetime_format,
    }
}

/// `ErrConvString`: a value as text for a message, in utf8mb3.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrConvString(Vec<u8>);

/// The room MySQL has for it (`MYSQL_ERRMSG_SIZE`), without the final zero.
const ERR_BUFFER: usize = 511;

impl ErrConvString {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn from_bytes(text: &[u8], cs: &CharsetInfo) -> ErrConvString {
        ErrConvString(err_conv(text, cs))
    }

    pub fn from_longlong(nr: i64, unsigned_flag: bool) -> ErrConvString {
        let text = if unsigned_flag {
            (nr as u64).to_string()
        } else {
            nr.to_string()
        };
        ErrConvString(text.into_bytes())
    }

    /// `dec`: the digits of the fraction.
    pub fn from_time(t: &MysqlTime, dec: u32) -> ErrConvString {
        let mut buf = [0; MAX_DATE_STRING_REP_LENGTH];
        let len = my_time::my_TIME_to_str(t, &mut buf, dec.min(DATETIME_MAX_DECIMALS));
        ErrConvString(buf[..len].to_vec())
    }
}

impl From<&SqlString> for ErrConvString {
    fn from(s: &SqlString) -> ErrConvString {
        ErrConvString::from_bytes(s.as_bytes(), s.charset())
    }
}

impl From<i64> for ErrConvString {
    fn from(nr: i64) -> ErrConvString {
        ErrConvString::from_longlong(nr, false)
    }
}

impl From<f64> for ErrConvString {
    fn from(nr: f64) -> ErrConvString {
        let mut buf = [0; ERR_BUFFER + 1];
        let (len, _) = my_gcvt(nr, GcvtArg::Double, ERR_BUFFER, &mut buf);
        ErrConvString(buf[..len].to_vec())
    }
}

impl From<&MyDecimal> for ErrConvString {
    fn from(nr: &MyDecimal) -> ErrConvString {
        let mut buf = [0; DECIMAL_MAX_STR_LENGTH + 1];
        let (_, len) = decimal2string(nr, &mut buf, 0, 0);
        ErrConvString(buf[..len].to_vec())
    }
}

impl From<DateVal> for ErrConvString {
    fn from(date: DateVal) -> ErrConvString {
        ErrConvString::from_time(&date.into(), 0)
    }
}

/// `err_conv`: bytes of `binary` beyond printable ASCII become `\xHH`, what utf8mb3 does not have a question mark.
fn err_conv(text: &[u8], cs: &CharsetInfo) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len().min(ERR_BUFFER));
    if cs == my_charset_bin {
        for &b in text {
            if (0x20..=0x7E).contains(&b) {
                if out.len() >= ERR_BUFFER {
                    break;
                }
                out.push(b);
            } else {
                if out.len() + 4 >= ERR_BUFFER {
                    break;
                }
                out.extend_from_slice(format!("\\x{b:02X}").as_bytes());
            }
        }
        return out;
    }
    let push = |out: &mut Vec<u8>, c: char| {
        let mut buf = [0; 4];
        let c = if c.len_utf8() > 3 || c == char::REPLACEMENT_CHARACTER {
            '?'
        } else {
            c
        };
        let bytes = c.encode_utf8(&mut buf).as_bytes();
        let fits = out.len() + bytes.len() <= ERR_BUFFER;
        if fits {
            out.extend_from_slice(bytes);
        }
        fits
    };
    let unit = |c: &[u8]| c.iter().fold(0, |n, &b| n << 8 | b as u32);
    let wrong = char::REPLACEMENT_CHARACTER;
    match cs.csname {
        "utf32" => {
            let _ = (text.as_chunks::<4>().0.iter()).all(|c| push(&mut out, char::from_u32(unit(c)).unwrap_or(wrong)));
        }
        "ucs2" | "utf16" | "utf16le" => {
            let swap = cs.csname == "utf16le";
            let units = (text.as_chunks().0.iter()).map(|&c| {
                if swap {
                    u16::from_le_bytes(c)
                } else {
                    u16::from_be_bytes(c)
                }
            });
            let _ = char::decode_utf16(units).all(|c| push(&mut out, c.unwrap_or(wrong)));
        }
        name if name.starts_with("utf8") => {
            for chunk in text.utf8_chunks() {
                // A character cut off at the end is dropped.
                let cut_off = std::str::from_utf8(chunk.invalid()).is_err_and(|e| e.error_len().is_none());
                let invalid = if cut_off { 0 } else { chunk.invalid().len() };
                let _ = (chunk.valid().chars())
                    .chain(std::iter::repeat_n(wrong, invalid))
                    .all(|c| push(&mut out, c));
            }
        }
        // shortcut: letters beyond ASCII of the other character sets become question marks, until crate `strings` converts them
        // (copy_and_convert).
        _ => out.extend(text.iter().take(ERR_BUFFER).map(|&b| if b < 128 { b } else { b'?' })),
    }
    out
}

/// The leading ASCII characters of a text in UCS-2, UTF-16 or UTF-32, `max` at most.
fn to_ascii(cs: &CharsetInfo, text: &[u8], max: usize) -> Vec<u8> {
    let (width, place) = match cs.csname {
        "utf16le" => (2, 0),
        "utf32" => (4, 3),
        _ => (2, 1),
    };
    text.chunks_exact(width)
        .map_while(|c| {
            let ascii = c[place] < 128 && c.iter().enumerate().all(|(i, &b)| i == place || b == 0);
            ascii.then_some(c[place])
        })
        .take(max)
        .collect()
}

/// `str_to_time` of a text in any character set, rounded to microseconds.
pub fn str_to_time(s: &SqlString, l_time: &mut MysqlTime, flags: MyTimeFlags, status: &mut MysqlTimeStatus) -> bool {
    let cnv;
    let text = if s.charset().is_ascii_based() {
        s.as_bytes()
    } else {
        cnv = to_ascii(s.charset(), s.as_bytes(), 25);
        &cnv
    };
    my_time::str_to_time(text, l_time, status, 0)
        || time_add_nanoseconds_adjust_frac(
            l_time,
            status.nanoseconds,
            &mut status.warnings,
            flags & TIME_FRAC_TRUNCATE != 0,
        )
}

/// `str_to_datetime` of a text in any character set, rounded to microseconds.
pub fn str_to_datetime(
    s: &SqlString,
    l_time: &mut MysqlTime,
    flags: MyTimeFlags,
    status: &mut MysqlTimeStatus,
) -> bool {
    let cnv;
    let text = if s.charset().is_ascii_based() {
        s.as_bytes()
    } else {
        cnv = to_ascii(s.charset(), s.as_bytes(), 31);
        &cnv
    };
    my_time::str_to_datetime(text, l_time, flags, status)
        || datetime_add_nanoseconds_adjust_frac(
            l_time,
            status.nanoseconds,
            &mut status.warnings,
            flags & TIME_FRAC_TRUNCATE != 0,
        )
}

/// The zone `@@time_zone` names, kept so that it is looked up only when the variable has changed.
#[derive(Default)]
struct TimeZoneSlot(Option<(SysStr, Arc<TimeZone>)>);

impl Slot for TimeZoneSlot {}

impl Thd {
    /// `THD::time_zone`. Who lets `SET time_zone` take a name of the tables has given that zone to `add_time_zone`.
    pub fn time_zone(&mut self) -> Arc<TimeZone> {
        let name = self.variables.time_zone.clone();
        let slot = self.slot::<TimeZoneSlot>();
        if let Some((known, tz)) = &slot.0
            && *known == name
        {
            return tz.clone();
        }
        let tz = tztime::my_tz_find(name.as_deref().unwrap_or(b"SYSTEM")).expect("SET time_zone checks the name");
        slot.0 = Some((name, tz.clone()));
        tz
    }

    pub fn is_fsp_truncate_mode(&self) -> bool {
        self.variables.sql_mode & MODE_TIME_TRUNCATE_FRACTIONAL != 0
    }

    /// `THD::start_time`: that of the statement, or what `SET timestamp` says.
    fn query_start(&self) -> u64 {
        if self.user_time != 0 {
            self.user_time
        } else {
            self.start_time
        }
    }

    pub fn query_start_in_secs(&self) -> i64 {
        (self.query_start() / 1_000_000) as i64
    }

    /// With `decimals` digits of the fraction.
    pub fn query_start_timeval_trunc(&self, decimals: u32) -> MyTimeval {
        let mut tv = MyTimeval {
            tv_sec: self.query_start_in_secs(),
            tv_usec: (self.query_start() % 1_000_000) as i64,
        };
        my_timeval_trunc(&mut tv, decimals);
        tv
    }

    /// `thd->is_error()`, asked after a warning that strict mode may have made an error.
    pub fn check_error(&mut self) -> Result<(), Reported> {
        if self.da().is_error() {
            Err(Reported(()))
        } else {
            Ok(())
        }
    }
}

/// `DatetimeConversionFlags`: how the SQL mode wants dates to be read.
pub fn datetime_conversion_flags(thd: &Thd) -> MyTimeFlags {
    let mode = thd.variables.sql_mode;
    let mut flags = 0;
    for (on, flag) in [
        (mode & MODE_INVALID_DATES == 0, TIME_NO_INVALID_DATES),
        (mode & MODE_NO_ZERO_DATE != 0, TIME_NO_ZERO_DATE),
        (mode & MODE_NO_ZERO_IN_DATE != 0, TIME_NO_ZERO_IN_DATE),
        (thd.is_fsp_truncate_mode(), TIME_FRAC_TRUNCATE),
    ] {
        if on {
            flags |= flag;
        }
    }
    flags
}

/// `make_truncated_value_warning`: "Incorrect … value" for a value without a type, else "Truncated incorrect … value".
pub fn make_truncated_value_warning(
    thd: &mut Thd,
    level: Severity,
    val: &ErrConvString,
    time_type: TimestampType,
    field_name: Option<&[u8]>,
) -> Result<(), Reported> {
    let type_str = match time_type {
        TimestampType::Date => "date",
        TimestampType::Time => "time",
        _ => "datetime",
    };
    let val = val.as_bytes();
    let text =
        |thd: &Thd, code, args: &[errors::Arg]| errors::format(errors::text_in(code, thd.message_language), args);
    let text = if let Some(field_name) = field_name {
        let row = thd.da().current_row_for_condition;
        let args = [type_str.into(), val.into(), field_name.into(), row.into()];
        text(thd, errors::ER_TRUNCATED_WRONG_VALUE_FOR_FIELD, &args)
    } else {
        let code = if time_type > TimestampType::Error {
            errors::ER_TRUNCATED_WRONG_VALUE
        } else {
            errors::ER_WRONG_VALUE
        };
        text(thd, code, &[type_str.into(), val.into()])
    };
    thd.push_warning_text(level, errors::ER_TRUNCATED_WRONG_VALUE, text);
    thd.check_error()
}

fn warn_truncated(thd: &mut Thd, val: impl Into<ErrConvString>, time_type: TimestampType) -> Result<(), Reported> {
    make_truncated_value_warning(thd, Severity::Warning, &val.into(), time_type, None)
}

/// `propagate_datetime_overflow`: raises the warning about an overflow and takes it from the vector.
pub fn propagate_datetime_overflow(thd: &mut Thd, warnings: &mut i32) {
    if *warnings & MYSQL_TIME_WARN_DATETIME_OVERFLOW != 0 {
        thd.push_warning(
            Severity::Warning,
            errors::ER_DATETIME_FUNCTION_OVERFLOW,
            &["datetime".into()],
        );
        *warnings &= !MYSQL_TIME_WARN_DATETIME_OVERFLOW;
    }
}

/// `check_deprecated_datetime_format`: warns about the delimiter that reading noted, and forgets it.
pub fn check_deprecated_datetime_format(thd: &mut Thd, cs: &CharsetInfo, status: &mut MysqlTimeStatus) {
    let d = status.deprecation;
    if d.kind == DeprecationKind::None {
        return;
    }
    let delim = match d.delim_seen {
        b'\n' => b"\\n",
        b'\t' => b"\\t",
        b'\x0c' => b"\\f",
        b'\r' => b"\\r",
        b'\x0b' => b"\\v",
        _ => &[d.delim_seen][..],
    };
    let arg = ErrConvString::from_bytes(d.arg(), cs);
    let row = thd.da().current_row_for_condition;
    let standard = match d.kind {
        DeprecationKind::WrongSpace => b' ',
        _ if d.colon => b':',
        _ => b'-',
    };
    let args = [
        delim.into(),
        d.position.into(),
        arg.as_bytes().into(),
        row.into(),
        (standard as u32).into(),
    ];
    if d.kind == DeprecationKind::Superfluous {
        thd.push_warning(
            Severity::Warning,
            errors::ER_WARN_DEPRECATED_SUPERFLUOUS_DELIMITER,
            &args[..4],
        );
    } else {
        thd.push_warning(Severity::Warning, errors::ER_WARN_DEPRECATED_DATETIME_DELIMITER, &args);
    }
    status.squelch_deprecation();
}

/// `convert_time_zone_displacement`: a datetime with a zone of its own is reckoned into that of the session.
pub fn convert_time_zone_displacement(thd: &mut Thd, t: &mut MysqlTime) -> Result<(), Reported> {
    if t.time_type != TimestampType::DatetimeTz {
        return Ok(());
    }
    let tz = thd.time_zone();
    tztime::convert_time_zone_displacement(&tz, t)
        .map_err(|text| thd.my_error(errors::ER_TRUNCATED_WRONG_VALUE, &["temporal".into(), (&text).into()]))
}

/// The flags of the SQL mode that reading a string always obeys.
fn string_flags(thd: &Thd) -> MyTimeFlags {
    datetime_conversion_flags(thd) & (TIME_NO_ZERO_DATE | TIME_NO_INVALID_DATES)
}

fn frac_flags(thd: &Thd) -> MyTimeFlags {
    if thd.is_fsp_truncate_mode() {
        TIME_FRAC_TRUNCATE
    } else {
        0
    }
}

pub fn str_to_datetime_with_warn(thd: &mut Thd, s: &SqlString, flags: MyTimeFlags) -> Converted<DatetimeVal> {
    let flags = flags | string_flags(thd) | frac_flags(thd);
    let mut status = MysqlTimeStatus::default();
    let mut dt = MysqlTime::ZERO_DATETIME;
    let failed = str_to_datetime(s, &mut dt, flags, &mut status);
    propagate_datetime_overflow(thd, &mut status.warnings);
    if failed || status.warnings != 0 {
        warn_truncated(thd, s, dt.time_type)?;
        if failed {
            status.squelch_deprecation();
        }
    }
    check_deprecated_datetime_format(thd, s.charset(), &mut status);
    if failed {
        return Ok(None);
    }
    convert_time_zone_displacement(thd, &mut dt)?;
    Ok(Some(dt))
}

/// A DATETIME or DATE from what `decimal2lldiv_t` or `double2lldiv_t` gave.
fn lld_to_datetime_with_warn(
    thd: &mut Thd,
    (err, lld): (i32, LlDiv),
    val: impl Into<ErrConvString>,
    flags: MyTimeFlags,
) -> Converted<DatetimeVal> {
    let mut dt = MysqlTime::ZERO_DATETIME;
    let mut warnings = 0;
    let failed = if err != E_DEC_OK {
        warnings = MYSQL_TIME_WARN_TRUNCATED;
        set_zero_time(&mut dt, TimestampType::None);
        true
    } else {
        let failed = lldiv_t_to_datetime(lld, &mut dt, flags, &mut warnings);
        propagate_datetime_overflow(thd, &mut warnings);
        failed
    };
    if warnings != 0 {
        warn_truncated(thd, val, dt.time_type)?;
    }
    Ok((!failed).then_some(dt))
}

pub fn decimal_to_datetime_with_warn(thd: &mut Thd, decimal: &MyDecimal, flags: MyTimeFlags) -> Converted<DatetimeVal> {
    lld_to_datetime_with_warn(thd, my_decimal2lldiv_t(&mut (), 0, decimal), decimal, flags)
}

pub fn double_to_datetime_with_warn(thd: &mut Thd, nr: f64, flags: MyTimeFlags) -> Converted<DatetimeVal> {
    lld_to_datetime_with_warn(thd, double2lldiv_t(nr), nr, flags)
}

pub fn int_to_datetime_with_warn(thd: &mut Thd, val: i64, flags: MyTimeFlags) -> Converted<DatetimeVal> {
    let mut dt = MysqlTime::ZERO_DATETIME;
    let mut warnings = 0;
    int_to_datetime(val, &mut dt, flags, &mut warnings);
    if warnings != 0 {
        warn_truncated(thd, val, TimestampType::None)?;
        return Ok(None);
    }
    Ok(Some(dt))
}

pub fn int_to_date_with_warn(thd: &mut Thd, val: i64, flags: MyTimeFlags) -> Converted<DateVal> {
    let date = int_to_date(val, flags, &mut 0);
    if date.is_none() {
        warn_truncated(thd, val, TimestampType::None)?;
    }
    Ok(date)
}

pub fn double_to_date_with_warn(thd: &mut Thd, nr: f64, flags: MyTimeFlags) -> Converted<DateVal> {
    let (err, lld) = double2lldiv_t(nr);
    if err != E_DEC_OK {
        warn_truncated(thd, nr, TimestampType::Date)?;
        return Ok(None);
    }
    int_to_date_with_warn(thd, lld.quot, flags)
}

pub fn decimal_to_date_with_warn(thd: &mut Thd, decimal: &MyDecimal, flags: MyTimeFlags) -> Converted<DateVal> {
    let date = decimal_to_date(decimal, flags, &mut 0);
    if date.is_none() {
        warn_truncated(thd, decimal, TimestampType::Date)?;
    }
    Ok(date)
}

pub fn decimal_to_time_with_warn(thd: &mut Thd, decimal: &MyDecimal) -> Converted<TimeVal> {
    let (err, lld) = my_decimal2lldiv_t(&mut (), 0, decimal);
    let mut t = MysqlTime::default();
    let mut warnings = MYSQL_TIME_WARN_TRUNCATED;
    if err == E_DEC_OK {
        warnings = 0;
        lldiv_t_to_time(lld, &mut t, &mut warnings, thd.is_fsp_truncate_mode());
        propagate_datetime_overflow(thd, &mut warnings);
    }
    if warnings != 0 {
        warn_truncated(thd, decimal, TimestampType::Time)?;
        return Ok(None);
    }
    Ok(Some(time_of(&t)))
}

pub fn double_to_time_with_warn(thd: &mut Thd, nr: f64) -> Converted<TimeVal> {
    let (err, lld) = double2lldiv_t(nr);
    let mut t = MysqlTime::default();
    let mut warnings = MYSQL_TIME_WARN_TRUNCATED;
    let mut failed = true;
    if err == E_DEC_OK {
        warnings = 0;
        failed = lldiv_t_to_time(lld, &mut t, &mut warnings, thd.is_fsp_truncate_mode());
        propagate_datetime_overflow(thd, &mut warnings);
    }
    if warnings != 0 {
        warn_truncated(thd, nr, TimestampType::Time)?;
    }
    // Unlike a decimal, a double keeps a value that was cut with a warning.
    Ok((!failed).then(|| time_of(&t)))
}

pub fn int_to_time_with_warn(thd: &mut Thd, val: i64) -> Converted<TimeVal> {
    let mut t = MysqlTime::default();
    let mut warnings = 0;
    let failed = int_to_time(val, &mut t, &mut warnings);
    propagate_datetime_overflow(thd, &mut warnings);
    if warnings != 0 {
        warn_truncated(thd, val, TimestampType::Time)?;
    }
    Ok((!failed).then(|| time_of(&t)))
}

/// A TIME; of a datetime its time. A date is none.
pub fn str_to_time_with_warn(thd: &mut Thd, s: &SqlString) -> Converted<TimeVal> {
    let mut status = MysqlTimeStatus::default();
    let mut t = MysqlTime::default();
    let failed = str_to_time(s, &mut t, frac_flags(thd), &mut status);
    propagate_datetime_overflow(thd, &mut status.warnings);
    if failed || status.warnings != 0 {
        warn_truncated(thd, s, TimestampType::Time)?;
    }
    check_deprecated_datetime_format(thd, s.charset(), &mut status);
    convert_time_zone_displacement(thd, &mut t)?;
    Ok(matches!(t.time_type, TimestampType::Time | TimestampType::Datetime).then(|| time_of(&t)))
}

/// A DATE; of a datetime its date, unless `TIME_EXACT_DATE_ONLY` is set and it has a time.
pub fn str_to_date_with_warn(thd: &mut Thd, s: &SqlString, flags: MyTimeFlags) -> Converted<DateVal> {
    let flags = flags | string_flags(thd);
    let mut status = MysqlTimeStatus::default();
    let mut t = MysqlTime::default();
    let failed = str_to_datetime(s, &mut t, flags, &mut status);
    propagate_datetime_overflow(thd, &mut status.warnings);
    if failed || status.warnings != 0 {
        warn_truncated(thd, s, TimestampType::Date)?;
        if failed {
            status.squelch_deprecation();
        }
    }
    check_deprecated_datetime_format(thd, s.charset(), &mut status);
    if failed {
        return Ok(None);
    }
    convert_time_zone_displacement(thd, &mut t)?;
    if t.time_type == TimestampType::Datetime && flags & TIME_EXACT_DATE_ONLY != 0 && non_zero_time(&t) {
        warn_truncated(thd, s, TimestampType::Date)?;
        return Ok(None);
    }
    Ok(Some(DateVal::strip_time(&t)))
}

/// A time added to the date of the statement.
pub fn time_to_datetime(thd: &mut Thd, time: TimeVal) -> DatetimeVal {
    let mut dt = thd.time_zone().gmt_sec_to_TIME(thd.query_start_in_secs());
    datetime_to_date(&mut dt);
    mix_date_and_time(&mut dt, &time.into());
    dt
}

/// The date of the statement's moment with a time added: a negative time counts from now, not from midnight.
pub fn time_to_date(thd: &mut Thd, time: TimeVal) -> DateVal {
    let mut dt = thd.time_zone().gmt_sec_to_TIME(thd.query_start_in_secs());
    mix_date_and_time(&mut dt, &time.into());
    DateVal::strip_time(&dt)
}

/// `date_add_interval_with_warn`: true if there is no such date; then it is NULL, with a warning.
pub fn date_add_interval_with_warn(
    thd: &mut Thd,
    ltime: &mut MysqlTime,
    int_type: IntervalType,
    interval: &Interval,
) -> bool {
    let mut warnings = 0;
    let failed = date_add_interval(ltime, int_type, interval, &mut warnings);
    propagate_datetime_overflow(thd, &mut warnings);
    failed
}

/// YYYYMMDDhhmmss in UTC, as the dictionary has it, in the zone of the session.
pub fn gmt_time_to_local_time(thd: &mut Thd, gmt_time: u64) -> Result<u64, Reported> {
    let dt = int_to_datetime_with_warn(thd, gmt_time as i64, 0)?.unwrap_or(MysqlTime::ZERO_DATETIME);
    let (sec, _) = if dt.month == 0 {
        (0, false)
    } else {
        MY_TZ_OFFSET0.TIME_to_gmt_sec(&dt)
    };
    Ok(TIME_to_ulonglong_datetime(&thd.time_zone().gmt_sec_to_TIME(sec)))
}

/// `my_TIME_to_str(…, String)`, `make_date`, `make_time`, `make_datetime`: the text of a value, in the character set of numbers.
pub fn my_TIME_to_str(t: &MysqlTime, str: &mut SqlString, dec: u32) {
    let mut buf = [0; MAX_DATE_STRING_REP_LENGTH];
    let len = my_time::my_TIME_to_str(t, &mut buf, dec);
    str.copy_from(&buf[..len], strings::my_charset_latin1);
}
