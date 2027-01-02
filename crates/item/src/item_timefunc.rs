// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_timefunc.h, sql/item_timefunc.cc, sql/sql_time.cc (calc_time_diff, calc_time_from_sec).

//! The functions of dates and times, and the casts to them.

use crate::*;
use handler::{Field, FieldType, ItemResult};
use mysys::my_decimal::*;
use mysys::my_time::*;
use mysys::tztime::{MY_TZ_OFFSET0, TimeZone};
use session::sql_locale::{Locale, my_locale_by_number};
use session::sql_time::*;
use session::{Reported, Severity, Thd};
use std::cell::RefCell;
use std::sync::Arc;
use strings::my_charset_utf8mb3_general_ci as system_charset_info;

const SECONDS_IN_24H: i64 = 86400;
/// `MAX_DATETIME_FULL_WIDTH`
const MAX_DATETIME_FULL_WIDTH: u32 = 29;

impl ResolveContext<'_> {
    fn reject_vector_in(&mut self, name: &'static str, args: &[ItemId]) -> Result<(), Reported> {
        self.reject_args(name, args, FieldType::Vector)
    }
}

impl EvalContext<'_> {
    fn warn_time(&mut self, value: &ErrConvString, time_type: TimestampType) -> Result<(), Reported> {
        make_truncated_value_warning(self.thd, Severity::Warning, value, time_type, None)
    }
}

/// `calc_time_diff`: the seconds and microseconds between two times, and whether the second is the later. With `l_sign` -1 the sum.
fn calc_time_diff(a: &MysqlTime, b: &MysqlTime, l_sign: i64) -> (bool, i64, i64) {
    let is_time = |t: &MysqlTime| t.time_type == TimestampType::Time;
    let days_of = |t: &MysqlTime| {
        if is_time(t) {
            t.day as i64
        } else {
            calc_daynr(t.year, t.month, t.day)
        }
    };
    let days = if is_time(a) {
        a.day as i64 - l_sign * b.day as i64
    } else {
        days_of(a) - l_sign * days_of(b)
    };
    let seconds = |t: &MysqlTime| t.hour as i64 * 3600 + t.minute as i64 * 60 + t.second as i64;
    let sum = (days * SECONDS_IN_24H + seconds(a) - l_sign * seconds(b)) * 1_000_000 + a.second_part as i64
        - l_sign * b.second_part as i64;
    (sum < 0, sum.abs() / 1_000_000, sum.abs() % 1_000_000)
}

/// `calc_time_from_sec`
fn calc_time_from_sec(neg: bool, seconds: i64, microseconds: i64) -> MysqlTime {
    let mut to = MysqlTime::from(TimeVal::default());
    to.neg = neg;
    to.hour = (seconds / 3600) as u32;
    to.minute = (seconds % 3600 / 60) as u32;
    to.second = (seconds % 60) as u32;
    to.second_part = microseconds as _;
    to
}

/// `Temporal_val`: a value that may be a time or a date with a time.
enum TemporalVal {
    Time(TimeVal),
    Datetime(DatetimeVal),
}

impl TemporalVal {
    fn into_time(self) -> MysqlTime {
        match self {
            TemporalVal::Time(t) => t.into(),
            TemporalVal::Datetime(dt) => dt,
        }
    }
}

/// `eval_temporal`: the value as what it looks like.
fn eval_temporal(cx: &mut EvalContext, id: ItemId, flags: u32) -> Val<TemporalVal> {
    use FieldType::*;
    let is_datetime = match cx.items[id].base.data_type {
        Date | Datetime | Timestamp => true,
        Time => false,
        Tiny | Short | Int24 | Long | Longlong => cx.val_int(id)?.unwrap_or(0) >= 10_000_000,
        Newdecimal | Float | Double => match cx.val_decimal(id)? {
            Some(v) => my_decimal2double(&v).abs() as i32 >= 10_000_000,
            None => return Ok(None),
        },
        _ => return eval_temporal_text(cx, id, flags),
    };
    Ok(match is_datetime {
        true => cx.val_datetime(id, flags)?.map(TemporalVal::Datetime),
        false => cx.val_time(id)?.map(TemporalVal::Time),
    })
}

fn eval_temporal_text(cx: &mut EvalContext, id: ItemId, flags: u32) -> Val<TemporalVal> {
    let mut text = Buf::new();
    if cx.val_str(id, &mut text)?.is_none() {
        return Ok(None);
    }
    let (mut time, mut dt) = (MysqlTime::default(), MysqlTime::default());
    let (mut time_status, mut date_status) = (MysqlTimeStatus::default(), MysqlTimeStatus::default());
    session::sql_time::str_to_time(text.as_bytes(), text.charset(), &mut time, 0, &mut time_status);
    session::sql_time::str_to_datetime(text.as_bytes(), text.charset(), &mut dt, 0, &mut date_status);
    let clean = |s: &MysqlTimeStatus| s.warnings == 0 && s.deprecation.kind == DeprecationKind::None;
    let shown = ErrConvString::from_bytes(text.as_bytes(), text.charset());
    if clean(&date_status) && matches!(dt.time_type, TimestampType::Date | TimestampType::Datetime) {
        if check_date(&dt, non_zero_date(&dt), flags, &mut 0) {
            cx.warn_time(&shown, dt.time_type)?;
            return Ok(None);
        }
        return Ok(Some(TemporalVal::Datetime(dt)));
    }
    if clean(&time_status) && time.time_type == TimestampType::Time {
        return Ok(Some(TemporalVal::Time(TimeVal::from(&time))));
    }
    let is_none = |t: &MysqlTime| matches!(t.time_type, TimestampType::Error | TimestampType::None);
    if is_none(&time) && !is_none(&dt) {
        cx.warn_time(&shown, TimestampType::Datetime)?;
        return Ok(Some(TemporalVal::Datetime(dt)));
    }
    if is_none(&dt) && !is_none(&time) {
        cx.warn_time(&shown, TimestampType::Time)?;
        return Ok(Some(TemporalVal::Time(TimeVal::from(&time))));
    }
    if !is_none(&dt) {
        check_deprecated_datetime_format(cx.thd, text.charset(), &mut date_status);
        return Ok(Some(TemporalVal::Datetime(dt)));
    }
    cx.warn_time(&shown, dt.time_type)?;
    Ok(None)
}

/// Integer functions of one date or time: name, class, type a parameter gets, length, and the value.
macro_rules! part_func {
    ($($(#[$doc:meta])* $type:ident $name:literal $functype:ident $param:ident $length:literal
       |$cx:ident, $arg:ident| $value:expr;)*) => {$(
        $(#[$doc])*
        #[derive(Clone)]
        pub struct $type;

        impl FuncImpl for $type {
            fn func_name(&self) -> &'static str {
                $name
            }
            fn functype(&self) -> Functype {
                Functype::$functype
            }
            fn base(&self) -> Base {
                Base::Int
            }
            crate::func_boilerplate!();
            fn resolve_type(
                &mut self,
                cx: &mut ResolveContext,
                me: &mut ItemBase,
                args: &mut [ItemId],
            ) -> Result<(), Reported> {
                cx.param_type_is_default(args, FieldType::$param)?;
                cx.reject_vector_in($name, args)?;
                if $length > 0 {
                    me.fix_char_length($length);
                }
                me.nullable = true;
                Ok(())
            }
            fn int_op(&self, $cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
                let $arg = args[0];
                $value
            }
        }
    )*};
}

part_func! {
    ItemFuncToDays "to_days" ToDays Datetime 8 |cx, arg| {
        Ok(cx.val_date(arg, TIME_NO_ZERO_DATE | TIME_NO_ZERO_IN_DATE)?.map(|d| d.day_number() as i64))
    };
    ItemFuncToSeconds "to_seconds" ToSeconds Datetime 0 |cx, arg| {
        Ok(cx.val_datetime(arg, TIME_ONLY_VALID_DATES)?.map(|dt| {
            let seconds = dt.hour as i64 * 3600 + dt.minute as i64 * 60 + dt.second as i64;
            let days = calc_daynr(dt.year, dt.month, dt.day);
            days * SECONDS_IN_24H + if dt.neg { -seconds } else { seconds }
        }))
    };
    ItemFuncDayofyear "dayofyear" Dayofyear Datetime 4 |cx, arg| {
        Ok(cx.val_date(arg, TIME_ONLY_VALID_DATES)?
            .map(|d| d.day_number() as i64 - calc_daynr(d.year(), 1, 1) + 1))
    };
    ItemFuncDayofmonth "dayofmonth" Day Datetime 3 |cx, arg| Ok(cx.val_date(arg, 0)?.map(|d| d.day() as i64));
    ItemFuncMonth "month" Month Datetime 3 |cx, arg| Ok(cx.val_date(arg, 0)?.map(|d| d.month() as i64));
    ItemFuncQuarter "quarter" Quarter Datetime 2 |cx, arg| Ok(cx.val_date(arg, 0)?.map(|d| (d.month() as i64 + 2) / 3));
    ItemFuncHour "hour" Hour Datetime 4 |cx, arg| Ok(cx.val_time(arg)?.map(|t| t.hour() as i64));
    ItemFuncMinute "minute" Minute Datetime 3 |cx, arg| Ok(cx.val_time(arg)?.map(|t| t.minute() as i64));
    ItemFuncSecond "second" Second Datetime 3 |cx, arg| Ok(cx.val_time(arg)?.map(|t| t.second() as i64));
    ItemFuncMicrosecond "microsecond" Microsecond Datetime 0 |cx, arg| Ok(cx.val_time(arg)?.map(|t| t.microsecond() as i64));
    ItemFuncTimeToSec "time_to_sec" TimeToSec Time 10 |cx, arg| Ok(cx.val_time(arg)?.map(|t| t.to_seconds() as i64));
}

/// `YEAR()`
#[derive(Clone)]
pub struct ItemFuncYear;

impl FuncImpl for ItemFuncYear {
    fn func_name(&self) -> &'static str {
        "year"
    }
    fn functype(&self) -> Functype {
        Functype::Year
    }
    fn base(&self) -> Base {
        Base::Int
    }
    crate::func_boilerplate!();

    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Datetime)?;
        cx.reject_vector_in("year", args)?;
        me.set_data_type_year();
        me.nullable = true;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        Ok(cx.val_date(args[0], 0)?.map(|d| d.year() as i64))
    }
}

/// `PERIOD_ADD()`, `PERIOD_DIFF()`
#[derive(Clone)]
pub struct ItemFuncPeriod {
    pub diff: bool,
}

impl FuncImpl for ItemFuncPeriod {
    fn func_name(&self) -> &'static str {
        if self.diff { "period_diff" } else { "period_add" }
    }
    fn base(&self) -> Base {
        Base::Int
    }
    crate::func_boilerplate!();

    fn functype(&self) -> Functype {
        if self.diff {
            Functype::Perioddiff
        } else {
            Functype::Periodadd
        }
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        _me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.reject_vector_in(self.func_name(), args)?;
        cx.param_type_is_default(args, FieldType::Longlong)
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let Some(period) = cx.val_int(args[0])? else {
            return Ok(None);
        };
        let Some(other) = cx.val_int(args[1])? else {
            return Ok(None);
        };
        if !valid_period(period) || self.diff && !valid_period(other) {
            let args = [self.func_name().into()];
            return Err(cx.thd.my_error(errors::ER_WRONG_ARGUMENTS, &args));
        }
        let months = convert_period_to_month(period as u64);
        Ok(Some(match self.diff {
            true => months as i64 - convert_period_to_month(other as u64) as i64,
            false => convert_month_to_period(months.wrapping_add(other as u64)) as i64,
        }))
    }
}

/// `week_mode`
fn week_mode(mode: i64) -> u32 {
    let format = if mode >= 0 { mode as u32 & 7 } else { 0 };
    if format & WEEK_MONDAY_FIRST == 0 {
        format ^ WEEK_FIRST_WEEKDAY
    } else {
        format
    }
}

/// `WEEK()`, `YEARWEEK()`
#[derive(Clone)]
pub struct ItemFuncWeek {
    pub with_year: bool,
}

impl FuncImpl for ItemFuncWeek {
    fn func_name(&self) -> &'static str {
        if self.with_year { "yearweek" } else { "week" }
    }
    fn base(&self) -> Base {
        Base::Int
    }
    crate::func_boilerplate!();

    fn functype(&self) -> Functype {
        if self.with_year {
            Functype::Yearweek
        } else {
            Functype::Week
        }
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(&args[..1], FieldType::Datetime)?;
        cx.param_type_is_default(&args[1..], FieldType::Longlong)?;
        cx.reject_vector_in(self.func_name(), args)?;
        me.fix_char_length(if self.with_year { 7 } else { 3 });
        me.nullable = true;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let Some(date) = cx.val_date(args[0], TIME_ONLY_VALID_DATES)? else {
            return Ok(None);
        };
        let Some(mode) = cx.val_int(args[1])? else {
            return Ok(Some(0));
        };
        let mode = mode as i32 as i64;
        let (week, year) = calc_week(
            &date.to_datetime(),
            week_mode(if self.with_year { mode | WEEK_YEAR as i64 } else { mode }),
        );
        Ok(Some(week as i64 + if self.with_year { year as i64 * 100 } else { 0 }))
    }
}

/// `WEEKDAY()`: 0 is Monday. `DAYOFWEEK()`: 1 is Sunday.
#[derive(Clone)]
pub struct ItemFuncWeekday {
    pub odbc_type: bool,
}

impl FuncImpl for ItemFuncWeekday {
    fn func_name(&self) -> &'static str {
        if self.odbc_type { "dayofweek" } else { "weekday" }
    }
    fn functype(&self) -> Functype {
        Functype::Weekday
    }
    fn base(&self) -> Base {
        Base::Int
    }
    crate::func_boilerplate!();

    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Datetime)?;
        cx.reject_vector_in(self.func_name(), args)?;
        me.fix_char_length(2);
        me.nullable = true;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let date = cx.val_date(args[0], TIME_ONLY_VALID_DATES)?;
        Ok(date.map(|d| calc_weekday(d.day_number().into(), self.odbc_type) as i64 + self.odbc_type as i64))
    }
}

/// `THD::variables.lc_time_names`
fn lc_time_names(thd: &Thd) -> &'static Locale {
    my_locale_by_number(thd.variables.lc_time_names).expect("the variable holds a locale")
}

/// `MONTHNAME()`, `DAYNAME()`
#[derive(Clone)]
pub struct ItemFuncName {
    pub day: bool,
    locale: Option<&'static Locale>,
}

impl ItemFuncName {
    pub fn new(day: bool) -> ItemFuncName {
        ItemFuncName { day, locale: None }
    }
}

impl FuncImpl for ItemFuncName {
    fn func_name(&self) -> &'static str {
        if self.day { "dayname" } else { "monthname" }
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();

    fn functype(&self) -> Functype {
        if self.day {
            Functype::Dayname
        } else {
            Functype::Monthname
        }
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Datetime)?;
        cx.reject_vector_in(self.func_name(), args)?;
        let locale = lc_time_names(cx.thd);
        self.locale = Some(locale);
        me.collation = DTCollation::new(cx.default_charset(), Derivation::Coercible);
        me.set_data_type_string_32(if self.day {
            locale.max_day_name_length
        } else {
            locale.max_month_name_length
        });
        me.nullable = true;
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let Some(date) = cx.val_date(args[0], if self.day { TIME_ONLY_VALID_DATES } else { 0 })? else {
            return Ok(None);
        };
        let locale = self.locale.expect("it is resolved");
        let name = if self.day {
            locale.day_names[calc_weekday(date.day_number().into(), false) as usize]
        } else if date.month() == 0 {
            return Ok(None);
        } else {
            locale.month_names[date.month() as usize - 1]
        };
        out.copy_converted(name.as_bytes(), system_charset_info, me.collation.collation);
        Ok(Some(()))
    }
}

/// `CAST(a AS YEAR)`
#[derive(Clone)]
pub struct ItemTypecastYear;

/// How a cast is printed.
fn print_cast(p: &mut Printer, arg: ItemId, to: &str, decimals: u8) {
    p.text("cast(");
    p.item(arg);
    p.text(" as ");
    p.text(to);
    if decimals > 0 {
        p.text(&format!("({decimals})"));
    }
    p.text(")");
}

impl FuncImpl for ItemTypecastYear {
    fn func_name(&self) -> &'static str {
        "cast_as_year"
    }
    fn functype(&self) -> Functype {
        Functype::Typecast
    }
    fn base(&self) -> Base {
        Base::Int
    }
    crate::func_boilerplate!();

    fn init(&mut self, me: &mut ItemBase) {
        me.set_data_type_year();
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.reject_geometry_vector("cast_as_year", args)?;
        cx.propagate_inherited_type(args[0], cx.type_properties(FieldType::Year))?;
        me.nullable = true;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let from = &cx.items[args[0]].base;
        let mut value;
        if from.is_temporal() && from.data_type != FieldType::Year {
            match cx.val_date(args[0], 0)? {
                Some(date) => value = date.year() as i64,
                None => return Ok(None),
            }
        } else {
            let is_int_type = cx.items.cast_to_int_type(args[0]) != ItemResult::String;
            if is_int_type {
                match cx.val_int(args[0])? {
                    Some(v) => value = v,
                    None => return Ok(None),
                }
            } else {
                let mut text = Buf::new();
                if cx.val_str(args[0], &mut text)?.is_none() {
                    return Ok(None);
                }
                let read = text.charset().strtoll10(text.as_bytes());
                value = read.value;
                let shown = ErrConvString::from_bytes(text.as_bytes(), text.charset());
                let shown = ["YEAR".into(), shown.as_bytes().into()];
                if read.error != 0 {
                    cx.warn_checked(errors::ER_WRONG_VALUE, &shown)?;
                    return Ok(None);
                }
                if read.end != text.len() {
                    cx.warn_checked(errors::ER_TRUNCATED_WRONG_VALUE, &shown)?;
                }
            }
            if !is_int_type && value == 0 || value > 0 && value < 70 {
                value += 2000;
            } else if (70..100).contains(&value) {
                value += 1900;
            }
        }
        if value > 2155 || value < 1901 && value != 0 {
            let shown = ErrConvString::from_longlong(value, false);
            cx.warn_checked(
                errors::ER_TRUNCATED_WRONG_VALUE,
                &["YEAR".into(), shown.as_bytes().into()],
            )?;
            return Ok(None);
        }
        Ok(Some(value))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        print_cast(p, args[0], "year", 0);
    }
}

/// `UNIX_TIMESTAMP()`: an integer, or a decimal where the argument has a fraction of a second.
#[derive(Clone)]
pub struct ItemFuncUnixTimestamp;

impl ItemFuncUnixTimestamp {
    fn val_timeval(cx: &mut EvalContext, args: &[ItemId]) -> Val<MyTimeval> {
        match args.first() {
            Some(&arg) => cx.get_timeval(arg, &mut 0),
            None => Ok(Some(MyTimeval {
                tv_sec: cx.thd.query_start_in_secs(),
                tv_usec: 0,
            })),
        }
    }
}

impl FuncImpl for ItemFuncUnixTimestamp {
    fn func_name(&self) -> &'static str {
        "unix_timestamp"
    }
    fn functype(&self) -> Functype {
        Functype::UnixTimestamp
    }
    fn base(&self) -> Base {
        Base::Numhybrid
    }
    crate::func_boilerplate!();

    fn initial_pseudo_tables(&self) -> TableMap {
        // With an argument it depends on that only.
        0
    }
    fn used_tables(&self, _items: &Items, _me: &ItemBase, args: &[ItemId], gathered: TableMap) -> TableMap {
        if args.is_empty() { INNER_TABLE_BIT } else { gathered }
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Datetime)?;
        cx.reject_vector_in("unix_timestamp", args)?;
        let decimals = match args.first() {
            Some(&arg) => cx.datetime_precision(arg)?,
            None => 0,
        };
        if decimals > 0 {
            me.set_data_type_decimal(11 + decimals as u32, decimals);
        } else {
            me.set_data_type_longlong();
        }
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        Ok(ItemFuncUnixTimestamp::val_timeval(cx, args)?.map(|tm| tm.tv_sec))
    }
    fn decimal_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
        Ok(ItemFuncUnixTimestamp::val_timeval(cx, args)?.map(|tm| {
            let mut value = MyDecimal::default();
            timeval_to_decimal(tm.tv_sec, tm.tv_usec, &mut value);
            value
        }))
    }
    fn val_int(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        self.int_op(cx, me, args)
    }
    fn val_real(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        Ok(ItemFuncUnixTimestamp::val_timeval(cx, args)?.map(|tm| tm.tv_sec as f64 + tm.tv_usec as f64 / 1e6))
    }
    fn val_decimal(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
        self.decimal_op(cx, me, args)
    }
    fn val_str(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        Ok(ItemFuncUnixTimestamp::val_timeval(cx, args)?.map(|tm| {
            let mut text = [0; MAX_DATE_STRING_REP_LENGTH];
            let length = my_timeval_to_str(&tm, &mut text, me.decimals.into());
            out.copy_from(&text[..length], me.collation.collation);
        }))
    }
}

/// `get_interval_info`: numbers with anything between them; those missing are the first. `None`: there are more, or one is too large.
fn get_interval_info(text: &[u8], is_negative: &mut bool, count: usize, microseconds: bool) -> Option<[u64; 5]> {
    let mut rest = text.trim_ascii_start();
    if let [b'-', after @ ..] = rest {
        *is_negative = true;
        rest = after;
    }
    let skip = |s: &mut &[u8]| {
        let next = s.iter().position(u8::is_ascii_digit).unwrap_or(s.len());
        *s = &s[next..];
    };
    skip(&mut rest);
    let mut values = [0u64; 5];
    let mut missing_digits = 0;
    let mut read = 0;
    while read < count {
        let digits = rest.iter().take_while(|c| c.is_ascii_digit()).count();
        let mut value = 0i64;
        for &c in &rest[..digits] {
            if value > (i64::MAX - 10) / 10 {
                return None;
            }
            value = value * 10 + (c - b'0') as i64;
        }
        missing_digits = 6 - digits as i64;
        values[read] = value as u64;
        read += 1;
        rest = &rest[digits..];
        skip(&mut rest);
        if rest.is_empty() && read < count {
            values[..count].rotate_right(count - read);
            break;
        }
    }
    if microseconds && missing_digits > 0 {
        values[count - 1] = values[count - 1].wrapping_mul(10u64.pow(missing_digits as u32));
    }
    rest.is_empty().then_some(values)
}

/// Why there is no interval.
pub enum NoInterval {
    Null,
    Overflow,
}

/// `get_interval_value`
pub fn get_interval_value(
    cx: &mut EvalContext,
    arg: ItemId,
    int_type: IntervalType,
) -> Result<Result<Interval, NoInterval>, Reported> {
    use IntervalType::*;
    let mut interval = Interval::default();
    if int_type == Second && cx.items[arg].base.decimals > 0 {
        let Some(value) = cx.val_decimal(arg)? else {
            return Ok(Err(NoInterval::Null));
        };
        let (error, lld) = my_decimal2lldiv_t(cx.thd, mysys::decimal::E_DEC_FATAL_ERROR, &value);
        if error == mysys::decimal::E_DEC_OVERFLOW {
            return Ok(Err(NoInterval::Overflow));
        }
        interval.neg = lld.quot < 0 || lld.rem < 0;
        interval.second = lld.quot.unsigned_abs();
        interval.second_part = lld.rem.unsigned_abs() / 1000;
        return Ok(Ok(interval));
    }
    if int_type <= Microsecond {
        let Some(value) = cx.val_int(arg)? else {
            return Ok(Err(NoInterval::Null));
        };
        interval.neg = value < 0;
        let value = value.unsigned_abs();
        if value == 1 << 63 {
            return Ok(Err(NoInterval::Overflow));
        }
        match int_type {
            Year => interval.year = value,
            Quarter if value >= u32::MAX as u64 / 3 => return Ok(Err(NoInterval::Overflow)),
            Quarter => interval.month = value * 3,
            Month => interval.month = value,
            Week if value >= u32::MAX as u64 / 7 => return Ok(Err(NoInterval::Overflow)),
            Week => interval.day = value * 7,
            Day => interval.day = value,
            Hour => interval.hour = value,
            Minute => interval.minute = value,
            Second => interval.second = value,
            _ => interval.second_part = value,
        }
        return Ok(Ok(interval));
    }
    let mut text = Buf::new();
    if cx.val_str_ascii(arg, &mut text)?.is_none() {
        return Ok(Err(NoInterval::Null));
    }
    // The parts from the largest on: 0 year, 1 month, 2 day, 3 hour, 4 minute, 5 second, 6 microsecond.
    let (first, last) = match int_type {
        YearMonth => (0, 1),
        DayHour => (2, 3),
        DayMinute => (2, 4),
        DaySecond => (2, 5),
        HourMinute => (3, 4),
        HourSecond => (3, 5),
        MinuteSecond => (4, 5),
        DayMicrosecond => (2, 6),
        HourMicrosecond => (3, 6),
        MinuteMicrosecond => (4, 6),
        _ => (5, 6),
    };
    let Some(values) = get_interval_info(text.as_bytes(), &mut interval.neg, last - first + 1, last == 6) else {
        return Ok(Err(NoInterval::Overflow));
    };
    for (part, value) in (first..=last).zip(values) {
        *[
            &mut interval.year,
            &mut interval.month,
            &mut interval.day,
            &mut interval.hour,
            &mut interval.minute,
            &mut interval.second,
            &mut interval.second_part,
        ][part] = value;
    }
    Ok(Ok(interval))
}

/// `FROM_DAYS()`
#[derive(Clone)]
pub struct ItemFuncFromDays;

impl FuncImpl for ItemFuncFromDays {
    fn func_name(&self) -> &'static str {
        "from_days"
    }
    fn functype(&self) -> Functype {
        Functype::FromDays
    }
    fn base(&self) -> Base {
        Base::Date
    }
    crate::func_boilerplate!();

    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        me.nullable = true;
        cx.param_type_is_default(args, FieldType::Longlong)?;
        cx.reject_vector_in("from_days", args)
    }
    fn date_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], _flags: u32) -> Val<DateVal> {
        let Some(value) = cx.val_int(args[0])? else {
            return Ok(None);
        };
        if !(1..=MAX_DAY_NUMBER).contains(&value) {
            raise_temporal_overflow(self, cx, me, args, "DATE")?;
            return Ok(None);
        }
        Ok(Some(DateVal::from_day_number(value as u32)))
    }
}

/// The time zone of a function of the present: that of the session, or UTC.
fn zone(thd: &mut Thd, utc: bool) -> Arc<TimeZone> {
    if utc { Arc::new(MY_TZ_OFFSET0) } else { thd.time_zone() }
}

/// `CURDATE()`, `UTC_DATE()`
#[derive(Clone)]
pub struct ItemFuncCurdate {
    pub utc: bool,
}

impl FuncImpl for ItemFuncCurdate {
    fn func_name(&self) -> &'static str {
        if self.utc { "utc_date" } else { "curdate" }
    }
    fn functype(&self) -> Functype {
        Functype::Date
    }
    fn base(&self) -> Base {
        Base::Date
    }
    crate::func_boilerplate!();

    fn initial_pseudo_tables(&self) -> TableMap {
        INNER_TABLE_BIT
    }
    fn resolve_type(
        &mut self,
        _cx: &mut ResolveContext,
        _me: &mut ItemBase,
        _args: &mut [ItemId],
    ) -> Result<(), Reported> {
        Ok(())
    }
    fn date_op(&self, cx: &mut EvalContext, _me: &ItemBase, _args: &[ItemId], _flags: u32) -> Val<DateVal> {
        let start = cx.thd.query_start_timeval_trunc(0);
        Ok(Some(DateVal::strip_time(
            &zone(cx.thd, self.utc).gmt_sec_to_TIME(start.tv_sec),
        )))
    }
}

/// `check_precision`
fn check_precision(cx: &mut ResolveContext, name: &str, decimals: u8) -> Result<(), Reported> {
    if decimals <= crate::DATETIME_MAX_DECIMALS {
        return Ok(());
    }
    let args = [(decimals as i32).into(), name.into(), 6.into()];
    Err(cx.thd.my_error(errors::ER_TOO_BIG_PRECISION, &args))
}

/// `Item_temporal_func::print`, for one without arguments: its precision stands in the parentheses.
fn print_with_precision(p: &mut Printer, name: &str, decimals: u8) {
    p.text(name);
    p.text("(");
    if decimals > 0 {
        p.text(&decimals.to_string());
    }
    p.text(")");
}

/// `CURTIME()`, `UTC_TIME()`
#[derive(Clone)]
pub struct ItemFuncCurtime {
    pub utc: bool,
    pub decimals: u8,
}

impl FuncImpl for ItemFuncCurtime {
    fn func_name(&self) -> &'static str {
        if self.utc { "utc_time" } else { "curtime" }
    }
    fn base(&self) -> Base {
        Base::Time
    }
    crate::func_boilerplate!();

    fn initial_pseudo_tables(&self) -> TableMap {
        INNER_TABLE_BIT
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        _args: &mut [ItemId],
    ) -> Result<(), Reported> {
        check_precision(cx, self.func_name(), self.decimals)?;
        me.set_data_type_time(self.decimals);
        // No sign, and two digits for the hour.
        me.max_length -= 2;
        Ok(())
    }
    fn time_op(&self, cx: &mut EvalContext, _me: &ItemBase, _args: &[ItemId]) -> Val<TimeVal> {
        let start = cx.thd.query_start_timeval_trunc(self.decimals.into());
        Ok(Some(TimeVal::strip_date(
            &zone(cx.thd, self.utc).timeval_to_TIME(start),
        )))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, _args: &[ItemId]) {
        print_with_precision(p, self.func_name(), self.decimals);
    }
}

/// `NOW()`, `UTC_TIMESTAMP()`
#[derive(Clone)]
pub struct ItemFuncNow {
    pub utc: bool,
    pub decimals: u8,
}

impl FuncImpl for ItemFuncNow {
    fn func_name(&self) -> &'static str {
        if self.utc { "utc_timestamp" } else { "now" }
    }
    fn base(&self) -> Base {
        Base::Datetime
    }
    crate::func_boilerplate!();

    fn functype(&self) -> Functype {
        if self.utc { Functype::Unknown } else { Functype::Now }
    }
    fn initial_pseudo_tables(&self) -> TableMap {
        INNER_TABLE_BIT
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        _args: &mut [ItemId],
    ) -> Result<(), Reported> {
        check_precision(cx, self.func_name(), self.decimals)?;
        me.set_data_type_datetime(self.decimals);
        Ok(())
    }
    fn datetime_op(&self, cx: &mut EvalContext, _me: &ItemBase, _args: &[ItemId], _flags: u32) -> Val<DatetimeVal> {
        let start = cx.thd.query_start_timeval_trunc(self.decimals.into());
        Ok(Some(zone(cx.thd, self.utc).timeval_to_TIME(start)))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, _args: &[ItemId]) {
        print_with_precision(p, self.func_name(), self.decimals);
    }
}

/// `SYSDATE()`: the time at which it is called.
#[derive(Clone)]
pub struct ItemFuncSysdate {
    pub decimals: u8,
}

impl FuncImpl for ItemFuncSysdate {
    fn func_name(&self) -> &'static str {
        "sysdate"
    }
    fn functype(&self) -> Functype {
        Functype::Sysdate
    }
    fn base(&self) -> Base {
        Base::Datetime
    }
    crate::func_boilerplate!();

    fn initial_pseudo_tables(&self) -> TableMap {
        RAND_TABLE_BIT
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        _args: &mut [ItemId],
    ) -> Result<(), Reported> {
        check_precision(cx, "sysdate", self.decimals)?;
        me.set_data_type_datetime(self.decimals);
        Ok(())
    }
    fn datetime_op(&self, cx: &mut EvalContext, _me: &ItemBase, _args: &[ItemId], _flags: u32) -> Val<DatetimeVal> {
        let now = session::my_micro_time();
        let mut dt = cx.thd.time_zone().gmt_sec_to_TIME((now / 1_000_000) as i64);
        if self.decimals > 0 {
            dt.second_part = (now % 1_000_000) as _;
            my_datetime_trunc(&mut dt, self.decimals.into());
        }
        Ok(Some(dt))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, _args: &[ItemId]) {
        print_with_precision(p, "sysdate", self.decimals);
    }
}

/// `SEC_TO_TIME()`
#[derive(Clone)]
pub struct ItemFuncSecToTime;

/// `sec_to_time`: `Err` is the last time there is, and that the value was beyond it.
fn sec_to_time(truncate: bool, quot: i64, rem: i64) -> Result<TimeVal, TimeVal> {
    let negative = quot < 0 || rem < 0;
    let mut second = quot.unsigned_abs();
    let (mut fraction, rest) = (rem.unsigned_abs() / 1000, rem.unsigned_abs() % 1000);
    if second <= TIME_MAX_VALUE_SECONDS as u64 && !truncate && rest >= 500 {
        fraction += 1;
        if fraction == 1_000_000 {
            second += 1;
            fraction = 0;
        }
    }
    if second > TIME_MAX_VALUE_SECONDS as u64 {
        return Err(TimeVal::extreme_value(negative));
    }
    let (minutes, second) = (second / 60, second % 60);
    let negative = negative && (minutes, second, fraction) != (0, 0, 0);
    Ok(TimeVal::new(
        negative,
        (minutes / 60) as u32,
        (minutes % 60) as u32,
        second as u32,
        fraction as u32,
    ))
}

impl FuncImpl for ItemFuncSecToTime {
    fn func_name(&self) -> &'static str {
        "sec_to_time"
    }
    fn functype(&self) -> Functype {
        Functype::SecToTime
    }
    fn base(&self) -> Base {
        Base::Time
    }
    crate::func_boilerplate!();

    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Newdecimal)?;
        cx.reject_vector_in("sec_to_time", args)?;
        me.set_data_type_time(cx.base(args[0]).decimals.min(6));
        me.nullable = true;
        Ok(())
    }
    fn time_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<TimeVal> {
        let Some(value) = cx.val_decimal(args[0])? else {
            return Ok(None);
        };
        let (error, lld) = my_decimal2lldiv_t(cx.thd, 0, &value);
        let time = match error {
            0 => sec_to_time(cx.thd.is_fsp_truncate_mode(), lld.quot, lld.rem),
            _ => Err(TimeVal::extreme_value(value.sign)),
        };
        match time {
            Ok(time) => Ok(Some(time)),
            Err(extreme) => {
                let mut text = Buf::new();
                strings::my_decimal2string(cx.thd, mysys::decimal::E_DEC_FATAL_ERROR, &value, 0, 0, &mut text);
                cx.warn_time(
                    &ErrConvString::from_bytes(text.as_bytes(), my_charset_bin),
                    TimestampType::Time,
                )?;
                Ok(Some(extreme))
            }
        }
    }
}

/// `DATE_FORMAT()`, `TIME_FORMAT()`
#[derive(Clone)]
pub struct ItemFuncDateFormat {
    pub is_time_format: bool,
}

/// `format_length`: the longest text that a format makes.
fn format_length(format: &[u8]) -> u32 {
    let mut size = 0;
    let mut chars = format.iter();
    while let Some(&c) = chars.next() {
        let after = if c == b'%' { chars.next() } else { None };
        size += match after {
            None => 1,
            Some(b'M' | b'W') => 64,
            Some(b'D' | b'Y' | b'x' | b'X') => 4,
            Some(b'a' | b'b') => 32,
            Some(b'j') => 3,
            Some(b'k' | b'H') => 7,
            Some(b'r') => 11,
            Some(b'T') => 8,
            Some(b'f') => 6,
            Some(c) if b"UuVvymdhIilpSsce".contains(c) => 2,
            Some(_) => 1,
        };
    }
    size
}

/// `make_date_time`: `None` when the format asks for what the value does not have.
fn make_date_time(format: &[u8], t: &MysqlTime, is_time: bool, locale: &Locale, out: &mut SqlString) -> Option<()> {
    if t.neg {
        out.push(b'-');
    }
    let mut chars = format.iter().copied().peekable();
    while let Some(c) = chars.next() {
        let Some(directive) = chars.next_if(|_| c == b'%') else {
            out.push(c);
            continue;
        };
        let name = |out: &mut SqlString, name: &str| {
            out.append_converted(name.as_bytes(), system_charset_info);
        };
        let digits = |out: &mut SqlString, value: u32, width: usize| {
            out.append(format!("{value:0width$}").as_bytes());
        };
        let daynr = || calc_daynr(t.year, t.month, t.day);
        let weekday =
            |sunday_first| (!is_time && (t.month != 0 || t.year != 0)).then(|| calc_weekday(daynr(), sunday_first));
        let week = |mode: u32| (!is_time).then(|| calc_week(t, mode));
        let hour12 = (t.hour % 24 + 11) % 12 + 1;
        let half = if t.hour % 24 < 12 { "AM" } else { "PM" };
        match directive {
            b'M' => name(out, locale.month_names.get((t.month as usize).checked_sub(1)?)?),
            b'b' => name(out, locale.ab_month_names.get((t.month as usize).checked_sub(1)?)?),
            b'W' => name(out, locale.day_names[weekday(false)? as usize]),
            b'a' => name(out, locale.ab_day_names[weekday(false)? as usize]),
            b'D' if is_time => return None,
            b'D' => {
                digits(out, t.day, 1);
                out.append(match (t.day, t.day % 10) {
                    (10..=19, _) => b"th",
                    (_, 1) => b"st",
                    (_, 2) => b"nd",
                    (_, 3) => b"rd",
                    _ => b"th",
                });
            }
            b'Y' => digits(out, t.year, 4),
            b'y' => digits(out, t.year % 100, 2),
            b'm' => digits(out, t.month, 2),
            b'c' => digits(out, t.month, 1),
            b'd' => digits(out, t.day, 2),
            b'e' => digits(out, t.day, 1),
            b'f' => digits(out, t.second_part, 6),
            b'H' => digits(out, t.hour, 2),
            b'h' | b'I' => digits(out, hour12, 2),
            b'i' => digits(out, t.minute, 2),
            b'j' if is_time => return None,
            b'j' => {
                let day = daynr() - calc_daynr(t.year, 1, 1) + 1;
                out.append(format!("{day:0>3}").as_bytes());
            }
            b'k' => digits(out, t.hour, 1),
            b'l' => digits(out, hour12, 1),
            b'p' => out.append(half.as_bytes()),
            b'r' => out.append(format!("{hour12:02}:{:02}:{:02} {half}", t.minute, t.second).as_bytes()),
            b'S' | b's' => digits(out, t.second, 2),
            b'T' => out.append(format!("{:02}:{:02}:{:02}", t.hour, t.minute, t.second).as_bytes()),
            b'U' => digits(out, week(WEEK_FIRST_WEEKDAY)?.0, 2),
            b'u' => digits(out, week(WEEK_MONDAY_FIRST)?.0, 2),
            b'V' => digits(out, week(WEEK_YEAR | WEEK_FIRST_WEEKDAY)?.0, 2),
            b'v' => digits(out, week(WEEK_YEAR | WEEK_MONDAY_FIRST)?.0, 2),
            b'X' => digits(out, week(WEEK_YEAR | WEEK_FIRST_WEEKDAY)?.1, 4),
            b'x' => digits(out, week(WEEK_YEAR | WEEK_MONDAY_FIRST)?.1, 4),
            b'w' => digits(out, weekday(true)?, 1),
            other => out.push(other),
        }
    }
    Some(())
}

impl FuncImpl for ItemFuncDateFormat {
    fn func_name(&self) -> &'static str {
        if self.is_time_format {
            "time_format"
        } else {
            "date_format"
        }
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();

    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(&args[..1], FieldType::Datetime)?;
        cx.param_type_is_default(&args[1..], FieldType::Varchar)?;
        cx.reject_vector_in(self.func_name(), args)?;
        let connection = cx.default_charset();
        let format = &cx.items[args[1]];
        let mut repertoire = format.base.collation.repertoire;
        // `is_ascii` of the locale.
        let locale = lc_time_names(cx.thd);
        let names = [
            &locale.month_names[..],
            locale.ab_month_names,
            locale.day_names,
            locale.ab_day_names,
        ];
        if !names.concat().iter().all(|n| n.is_ascii()) {
            repertoire |= strings::MY_REPERTOIRE_UNICODE30 as u8 & !MY_REPERTOIRE_ASCII;
        }
        me.collation = DTCollation {
            collation: connection,
            derivation: format.base.collation.derivation,
            repertoire,
        };
        let chars = match &format.kind {
            ItemKind::Literal(Literal {
                value: CachedValue::String(s),
                ..
            }) => format_length(s.as_bytes()),
            _ => (format.base.max_char_length().min(MAX_BLOB_WIDTH) as u64 * 10).min(MAX_BLOB_WIDTH as u64) as u32,
        };
        me.set_data_type_string_32(chars);
        me.nullable = true;
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let value = if self.is_time_format {
            eval_temporal(cx, args[0], 0)?.map(TemporalVal::into_time)
        } else {
            cx.val_datetime(args[0], 0)?
        };
        let Some(value) = value else {
            return Ok(None);
        };
        let mut format = Buf::new();
        if cx.val_str(args[1], &mut format)?.is_none() || format.is_empty() {
            return Ok(None);
        }
        out.copy_from(b"", me.collation.collation);
        let locale = lc_time_names(cx.thd);
        Ok(make_date_time(
            format.as_bytes(),
            &value,
            self.is_time_format,
            locale,
            out,
        ))
    }
    fn eq_specific(&self, other: &dyn FuncImpl) -> bool {
        let other = other.as_any().downcast_ref::<ItemFuncDateFormat>();
        other.is_some_and(|o| o.is_time_format == self.is_time_format)
    }
}

/// `FROM_UNIXTIME()`
#[derive(Clone)]
pub struct ItemFuncFromUnixtime;

impl FuncImpl for ItemFuncFromUnixtime {
    fn func_name(&self) -> &'static str {
        "from_unixtime"
    }
    fn functype(&self) -> Functype {
        Functype::FromUnixtime
    }
    fn base(&self) -> Base {
        Base::Datetime
    }
    crate::func_boilerplate!();

    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Newdecimal)?;
        cx.reject_vector_in("from_unixtime", args)?;
        me.set_data_type_datetime(cx.base(args[0]).decimals.min(6));
        me.nullable = true;
        Ok(())
    }
    fn datetime_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], _flags: u32) -> Val<DatetimeVal> {
        let (quot, rem);
        if me.decimals > 0 {
            let Some(value) = cx.val_decimal(args[0])? else {
                return Ok(None);
            };
            let (error, lld) = my_decimal2lldiv_t(cx.thd, mysys::decimal::E_DEC_FATAL_ERROR, &value);
            if error != 0 {
                return Ok(None);
            }
            (quot, rem) = (lld.quot, lld.rem);
        } else if let Some(value) = cx.val_int(args[0])? {
            (quot, rem) = (value, 0);
        } else {
            return Ok(None);
        }
        if !(0..=MYTIME_MAX_VALUE).contains(&quot) || rem < 0 {
            return Ok(None);
        }
        let tz = cx.thd.time_zone();
        let mut dt = tz.gmt_sec_to_TIME(quot);
        if dt.year == 0 {
            return Ok(None);
        }
        let mut warnings = 0;
        dt.second_part = (rem / 1000) as _;
        let truncate = cx.thd.is_fsp_truncate_mode();
        let failed = datetime_add_nanoseconds_adjust_frac(&mut dt, (rem % 1000) as u32, &mut warnings, truncate);
        let is_out_of_range = warnings & MYSQL_TIME_WARN_OUT_OF_RANGE != 0;
        propagate_datetime_overflow(cx.thd, &mut warnings);
        if me.decimals > 0 && quot == MYTIME_MAX_VALUE {
            let mut max = tz.gmt_sec_to_TIME(MYTIME_MAX_VALUE);
            max.second_part = 999_999;
            if is_out_of_range || TIME_to_longlong_datetime_packed(&dt) > TIME_to_longlong_datetime_packed(&max) {
                return Ok(None);
            }
        }
        Ok((!failed).then_some(dt))
    }
}

/// `CONVERT_TZ()`
#[derive(Clone, Default)]
pub struct ItemFuncConvertTz {
    /// The zones, where their names are constants.
    cached: RefCell<[Option<Option<Arc<TimeZone>>>; 2]>,
}

impl ItemFuncConvertTz {
    fn zone(&self, cx: &mut EvalContext, args: &[ItemId], which: usize) -> Val<Arc<TimeZone>> {
        if let Some(zone) = &self.cached.borrow()[which] {
            return Ok(zone.clone());
        }
        let mut name = Buf::new();
        let some = cx.val_str_ascii(args[which + 1], &mut name)?;
        let zone = some.and_then(|()| mysys::tztime::my_tz_find(name.as_bytes()));
        if cx.items[args[which + 1]].base.const_item() {
            self.cached.borrow_mut()[which] = Some(zone.clone());
        }
        Ok(zone)
    }
}

impl FuncImpl for ItemFuncConvertTz {
    fn func_name(&self) -> &'static str {
        "convert_tz"
    }
    fn functype(&self) -> Functype {
        Functype::ConvertTz
    }
    fn base(&self) -> Base {
        Base::Datetime
    }
    crate::func_boilerplate!();

    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(&args[..1], FieldType::Datetime)?;
        cx.param_type_is_default(&args[1..], FieldType::Varchar)?;
        cx.reject_vector_in("convert_tz", args)?;
        let decimals = cx.datetime_precision(args[0])?;
        me.set_data_type_datetime(decimals);
        me.nullable = true;
        Ok(())
    }
    fn datetime_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], _flags: u32) -> Val<DatetimeVal> {
        let from = self.zone(cx, args, 0)?;
        let to = self.zone(cx, args, 1)?;
        let (Some(from), Some(to)) = (from, to) else {
            return Ok(None);
        };
        let Some(mut dt) = cx.val_datetime(args[0], TIME_ONLY_VALID_DATES)? else {
            return Ok(None);
        };
        if dt.time_type == TimestampType::Date {
            date_to_datetime(&mut dt);
        }
        let (seconds, _) = from.TIME_to_gmt_sec(&dt);
        if seconds != 0 {
            let second_part = dt.second_part;
            dt = to.gmt_sec_to_TIME(seconds);
            dt.second_part = second_part;
        }
        Ok(Some(dt))
    }
    fn cleanup(&self) {
        *self.cached.borrow_mut() = Default::default();
    }
}

/// `Item_temporal_hybrid_func`: a function whose type depends on that of its argument. Where that is text the result is text, too, and
/// what each value is shows when it is read.
trait TemporalHybrid: FuncImpl {
    fn eval_datetime(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DatetimeVal>;
    fn eval_date(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DateVal>;
    fn eval_time(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<TimeVal>;

    /// The value of the type it has.
    fn eval(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], flags: u32) -> Val<CachedValue> {
        Ok(match me.data_type {
            FieldType::Time => self.eval_time(cx, me, args)?.map(CachedValue::Time),
            FieldType::Date => self.eval_date(cx, me, args, flags)?.map(CachedValue::Date),
            FieldType::Datetime | FieldType::Timestamp => {
                self.eval_datetime(cx, me, args, flags)?.map(CachedValue::Datetime)
            }
            _ => self.eval_datetime(cx, me, args, flags)?.map(|dt| match dt.time_type {
                TimestampType::Time => CachedValue::Time(TimeVal::from(&dt)),
                TimestampType::Date => CachedValue::Date(DateVal::from(&dt)),
                _ => CachedValue::Datetime(dt),
            }),
        })
    }
}

macro_rules! hybrid_values {
    () => {
        fn result_type(&self, _me: &ItemBase) -> ItemResult {
            ItemResult::String
        }
        fn nullable_in_strict_mode(&self) -> bool {
            true
        }
        fn date_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DateVal> {
            Ok(match self.eval(cx, me, args, flags)? {
                Some(CachedValue::Time(t)) => Some(cx.time_to_date(t)),
                Some(CachedValue::Date(d)) => Some(d),
                Some(CachedValue::Datetime(dt)) => Some(DateVal::strip_time(&dt)),
                _ => None,
            })
        }
        fn datetime_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DatetimeVal> {
            Ok(match self.eval(cx, me, args, flags)? {
                Some(CachedValue::Time(t)) => Some(cx.time_to_datetime(t)),
                Some(CachedValue::Date(d)) => Some(d.to_datetime()),
                Some(CachedValue::Datetime(dt)) => Some(dt),
                _ => None,
            })
        }
        fn time_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<TimeVal> {
            Ok(self.eval(cx, me, args, 0)?.map(|v| match v {
                CachedValue::Time(t) => t,
                CachedValue::Datetime(dt) => TimeVal::strip_date(&dt),
                _ => TimeVal::default(),
            }))
        }
        fn val_date(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DateVal> {
            self.date_op(cx, me, args, flags)
        }
        fn val_datetime(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DatetimeVal> {
            self.datetime_op(cx, me, args, flags)
        }
        fn val_time(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<TimeVal> {
            self.time_op(cx, me, args)
        }
        fn val_decimal(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
            Ok(match self.eval(cx, me, args, 0)? {
                Some(CachedValue::Time(t)) => Some(cx.time_to_decimal(t)),
                Some(CachedValue::Date(d)) => Some(cx.date_to_decimal(d)),
                Some(CachedValue::Datetime(dt)) => Some(cx.datetime_to_decimal(&dt)),
                _ => None,
            })
        }
        fn val_int(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
            let value = self.val_decimal(cx, me, args)?;
            Ok(value.map(|v| cx.decimal_to_int(&v, me.unsigned_flag)))
        }
        fn val_real(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<f64> {
            Ok(self.val_decimal(cx, me, args)?.map(|v| my_decimal2double(&v)))
        }
        fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
            let is_text = me.data_type == FieldType::String;
            let digits = |fraction: bool| if fraction { crate::DATETIME_MAX_DECIMALS } else { 0 };
            match self.eval(cx, me, args, 0)? {
                Some(CachedValue::Time(t)) => cx.time_to_string(t, digits(t.microsecond() != 0), out),
                Some(CachedValue::Date(d)) => cx.date_to_string(d, out),
                Some(CachedValue::Datetime(dt)) if is_text => {
                    cx.datetime_to_string(&dt, digits(dt.second_part != 0), out)
                }
                Some(CachedValue::Datetime(dt)) => cx.datetime_to_string(&dt, me.decimals, out),
                _ => return Ok(None),
            }
            cx.ascii_result(me, out);
            Ok(Some(()))
        }
        fn val_str(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
            self.str_op(cx, me, args, out)
        }
        fn to_store(
            &self,
            cx: &mut EvalContext,
            me: &ItemBase,
            args: &[ItemId],
            _to: &Field,
            _buf: &mut SqlString,
        ) -> Result<Option<ToStore>, Reported> {
            if me.data_type == FieldType::String {
                return Ok(None);
            }
            Ok(Some(match self.eval(cx, me, args, 0)? {
                Some(CachedValue::Time(t)) => ToStore::Time(t, me.decimals),
                Some(CachedValue::Date(d)) => ToStore::Date(d),
                Some(CachedValue::Datetime(dt)) => ToStore::Datetime(dt, me.decimals),
                _ => ToStore::Null,
            }))
        }
    };
}

/// `interval_names`
pub const INTERVAL_NAMES: [&str; 20] = [
    "year",
    "quarter",
    "month",
    "week",
    "day",
    "hour",
    "minute",
    "second",
    "microsecond",
    "year_month",
    "day_hour",
    "day_minute",
    "day_second",
    "hour_minute",
    "hour_second",
    "minute_second",
    "day_microsecond",
    "hour_microsecond",
    "minute_microsecond",
    "second_microsecond",
];

/// `a + INTERVAL b unit`, `DATE_ADD()`, `DATE_SUB()` and the like
#[derive(Clone)]
pub struct ItemFuncAddInterval {
    pub interval_type: IntervalType,
    pub subtract: bool,
}

impl TemporalHybrid for ItemFuncAddInterval {
    fn eval_datetime(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DatetimeVal> {
        let flags = flags | TIME_ONLY_VALID_DATES;
        let Some(mut dt) = cx.val_datetime(args[0], flags)? else {
            return Ok(None);
        };
        let mut interval = match get_interval_value(cx, args[1], self.interval_type)? {
            Ok(interval) => interval,
            Err(NoInterval::Null) => return Ok(None),
            Err(NoInterval::Overflow) => {
                raise_temporal_overflow(self, cx, me, args, "DATETIME")?;
                return Ok(None);
            }
        };
        interval.neg ^= self.subtract;
        if me.data_type == FieldType::Datetime && dt.time_type == TimestampType::Date {
            date_to_datetime(&mut dt);
        }
        if date_add_interval_with_warn(cx.thd, &mut dt, self.interval_type, &interval) {
            cx.thd.check_error()?;
            return Ok(None);
        }
        if check_date(&dt, non_zero_date(&dt), flags, &mut 0) {
            cx.warn_time(&ErrConvString::from_time(&dt, 6), TimestampType::Datetime)?;
            return Ok(None);
        }
        Ok(Some(dt))
    }
    fn eval_date(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DateVal> {
        let Some(date) = cx.val_date(args[0], flags | TIME_ONLY_VALID_DATES)? else {
            return Ok(None);
        };
        let Ok(interval) = get_interval_value(cx, args[1], self.interval_type)? else {
            return Ok(None);
        };
        let sum = date.add(&interval, self.subtract);
        if sum.is_none() {
            raise_temporal_overflow(self, cx, me, args, "DATE")?;
        }
        Ok(sum)
    }
    fn eval_time(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<TimeVal> {
        let Some(time) = cx.val_time(args[0])? else {
            return Ok(None);
        };
        let Ok(interval) = get_interval_value(cx, args[1], self.interval_type)? else {
            return Ok(None);
        };
        let sum = time.add_interval(&interval, self.subtract);
        if sum.is_none() {
            raise_temporal_overflow(self, cx, me, args, "TIME")?;
        }
        Ok(sum)
    }
}

impl FuncImpl for ItemFuncAddInterval {
    fn func_name(&self) -> &'static str {
        "date_add_interval"
    }
    fn functype(&self) -> Functype {
        Functype::Dateadd
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();

    hybrid_values!();
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        use IntervalType::*;
        cx.reject_geometry_vector("date_add_interval", args)?;
        me.nullable = true;
        let unit = self.interval_type;
        let of_days = unit <= Day || unit == YearMonth;
        cx.param_type_is_default(&args[..1], if of_days { FieldType::Date } else { FieldType::Datetime })?;
        let amount = match unit {
            Second => FieldType::Newdecimal,
            _ if unit <= Microsecond => FieldType::Longlong,
            _ => FieldType::Varchar,
        };
        cx.param_type_is_default(&args[1..], amount)?;
        let interval_dec = match unit {
            Microsecond => 6,
            Second => cx.base(args[1]).decimals.min(6),
            _ if unit >= DayMicrosecond => 6,
            _ => 0,
        };
        match cx.base(args[0]).data_type {
            FieldType::Datetime | FieldType::Timestamp => {
                let decimals = cx.datetime_precision(args[0])?.max(interval_dec);
                me.set_data_type_datetime(decimals);
            }
            FieldType::Date if of_days => me.set_data_type_date(),
            FieldType::Date => me.set_data_type_datetime(interval_dec),
            FieldType::Time => {
                let of_time = (Hour..=Microsecond).contains(&unit) || unit >= HourMinute && unit != DayMicrosecond;
                if of_time {
                    let decimals = cx.time_precision(args[0])?.max(interval_dec);
                    me.set_data_type_time(decimals);
                } else {
                    let decimals = cx.datetime_precision(args[0])?.max(interval_dec);
                    me.set_data_type_datetime(decimals);
                }
            }
            _ => {
                me.collation.collation = cx.default_charset();
                me.set_data_type_char(MAX_DATETIME_FULL_WIDTH);
            }
        }
        Ok(())
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        p.text("(");
        p.item(args[0]);
        p.text(if self.subtract { " - interval " } else { " + interval " });
        p.item(args[1]);
        p.text(" ");
        p.text(INTERVAL_NAMES[self.interval_type as usize]);
        p.text(")");
    }
    fn eq_specific(&self, other: &dyn FuncImpl) -> bool {
        let other = other.as_any().downcast_ref::<ItemFuncAddInterval>();
        other.is_some_and(|o| o.interval_type == self.interval_type && o.subtract == self.subtract)
    }
}

/// `EXTRACT()`
#[derive(Clone)]
pub struct ItemExtract(pub IntervalType);

impl FuncImpl for ItemExtract {
    fn func_name(&self) -> &'static str {
        "extract"
    }
    fn functype(&self) -> Functype {
        Functype::Extract
    }
    fn base(&self) -> Base {
        Base::Int
    }
    crate::func_boilerplate!();

    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        use IntervalType::*;
        cx.param_type_is_default(args, FieldType::Datetime)?;
        cx.reject_vector_in("extract", args)?;
        me.nullable = true;
        me.max_length = match self.0 {
            Year => 5,
            YearMonth => 7,
            Quarter => 2,
            Month | Week | Day | Minute | Second => 3,
            DayHour => 9,
            DayMinute => 11,
            DaySecond => 13,
            Hour => 4,
            HourMinute => 6,
            HourSecond => 8,
            MinuteSecond => 5,
            Microsecond => 7,
            DayMicrosecond => 20,
            HourMicrosecond => 14,
            MinuteMicrosecond => 11,
            SecondMicrosecond => 9,
        };
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        use IntervalType::*;
        let is_date = matches!(self.0, Year | YearMonth | Quarter | Month | Week | Day);
        let value = if is_date {
            cx.val_datetime(args[0], 0)?
        } else {
            let mut text = Buf::new();
            if cx.val_str(args[0], &mut text)?.is_none() {
                return Ok(None);
            }
            let (mut dt, mut status) = (MysqlTime::default(), MysqlTimeStatus::default());
            session::sql_time::str_to_datetime(text.as_bytes(), text.charset(), &mut dt, 0, &mut status);
            if status.warnings != 0 || status.deprecation.kind != DeprecationKind::None {
                cx.val_time(args[0])?.map(MysqlTime::from)
            } else {
                let truncate = cx.thd.is_fsp_truncate_mode();
                cx.val_datetime(args[0], if truncate { TIME_FRAC_TRUNCATE } else { 0 })?
            }
        };
        let Some(t) = value else {
            return Ok(None);
        };
        let neg = if t.neg { -1 } else { 1 };
        let (day, hour, minute, second) = (t.day as i64, t.hour as i64, t.minute as i64, t.second as i64);
        let micro = t.second_part as i64;
        let to_minute = hour * 100 + minute;
        let to_second = to_minute * 100 + second;
        Ok(Some(match self.0 {
            Year => t.year as i64,
            YearMonth => t.year as i64 * 100 + t.month as i64,
            Quarter => (t.month as i64 + 2) / 3,
            Month => t.month as i64,
            Week => calc_week(&t, week_mode(cx.thd.variables.default_week_format as i64)).0 as i64,
            Day => day,
            DayHour => (day * 100 + hour) * neg,
            DayMinute => (day * 10_000 + to_minute) * neg,
            DaySecond => (day * 1_000_000 + to_second) * neg,
            Hour => hour * neg,
            HourMinute => to_minute * neg,
            HourSecond => to_second * neg,
            Minute => minute * neg,
            MinuteSecond => (minute * 100 + second) * neg,
            Second => second * neg,
            Microsecond => micro * neg,
            DayMicrosecond => ((day * 1_000_000 + to_second) * 1_000_000 + micro) * neg,
            HourMicrosecond => (to_second * 1_000_000 + micro) * neg,
            MinuteMicrosecond => ((minute * 100 + second) * 1_000_000 + micro) * neg,
            SecondMicrosecond => (second * 1_000_000 + micro) * neg,
        }))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        p.text("extract(");
        p.text(INTERVAL_NAMES[self.0 as usize]);
        p.text(" from ");
        p.item(args[0]);
        p.text(")");
    }
    fn eq_specific(&self, other: &dyn FuncImpl) -> bool {
        other
            .as_any()
            .downcast_ref::<ItemExtract>()
            .is_some_and(|o| o.0 == self.0)
    }
}

/// `Field_temporal::temporal_flags`: which dates the SQL mode allows.
fn temporal_flags(thd: &Thd) -> u32 {
    let mode = thd.variables.sql_mode;
    let mut flags = 0;
    for (on, flag) in [
        (mode & session::MODE_NO_ZERO_IN_DATE != 0, TIME_NO_ZERO_IN_DATE),
        (mode & session::MODE_NO_ZERO_DATE != 0, TIME_NO_ZERO_DATE),
        (mode & session::MODE_INVALID_DATES == 0, TIME_NO_INVALID_DATES),
    ] {
        if on {
            flags |= flag;
        }
    }
    flags
}

/// `CAST(a AS DATETIME)`, `TIMESTAMP(a)`
#[derive(Clone)]
pub struct ItemTypecastDatetime {
    /// `None`: that of the argument.
    pub decimals: Option<u8>,
    /// `false`: a comparison has put it there.
    pub explicit: bool,
}

impl FuncImpl for ItemTypecastDatetime {
    fn func_name(&self) -> &'static str {
        "cast_as_datetime"
    }
    fn functype(&self) -> Functype {
        Functype::Typecast
    }
    fn base(&self) -> Base {
        Base::Datetime
    }
    crate::func_boilerplate!();

    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.reject_vector_in("cast_as_datetime", args)?;
        cx.propagate_inherited_type(args[0], cx.type_properties(FieldType::Datetime))?;
        let decimals = match self.decimals {
            Some(decimals) => decimals,
            None => cx.datetime_precision(args[0])?,
        };
        me.set_data_type_datetime(decimals);
        me.nullable = true;
        Ok(())
    }
    fn datetime_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DatetimeVal> {
        let flags = flags | TIME_NO_DATE_FRAC_WARN | temporal_flags(cx.thd);
        let Some(mut dt) = cx.val_datetime(args[0], flags)? else {
            if self.explicit || cx.is_null(args[0])? {
                return Ok(None);
            }
            let mut zero = MysqlTime::default();
            set_zero_time(&mut zero, TimestampType::Datetime);
            return Ok(Some(zero));
        };
        dt.time_type = TimestampType::Datetime;
        let mut warnings = 0;
        let truncate = cx.thd.is_fsp_truncate_mode();
        let failed = my_datetime_adjust_frac(&mut dt, me.decimals.into(), &mut warnings, truncate);
        propagate_datetime_overflow(cx.thd, &mut warnings);
        cx.thd.check_error()?;
        Ok((!failed).then_some(dt))
    }
    fn print(&self, p: &mut Printer, me: &ItemBase, args: &[ItemId]) {
        print_cast(p, args[0], "datetime", me.decimals);
    }
}

/// `CAST(a AS TIME)`, `TIME(a)`
#[derive(Clone)]
pub struct ItemTypecastTime {
    /// `None`: that of the argument.
    pub decimals: Option<u8>,
}

impl FuncImpl for ItemTypecastTime {
    fn func_name(&self) -> &'static str {
        "cast_as_time"
    }
    fn functype(&self) -> Functype {
        Functype::Typecast
    }
    fn base(&self) -> Base {
        Base::Time
    }
    crate::func_boilerplate!();

    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.reject_vector_in("cast_as_time", args)?;
        cx.propagate_inherited_type(args[0], cx.type_properties(FieldType::Datetime))?;
        let decimals = match self.decimals {
            Some(decimals) => decimals,
            None => cx.time_precision(args[0])?,
        };
        me.set_data_type_time(decimals);
        me.nullable = true;
        Ok(())
    }
    fn time_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<TimeVal> {
        let truncate = cx.thd.is_fsp_truncate_mode();
        Ok(cx
            .val_time(args[0])?
            .map(|t| t.adjust_fraction(me.decimals.into(), !truncate)))
    }
    fn print(&self, p: &mut Printer, me: &ItemBase, args: &[ItemId]) {
        print_cast(p, args[0], "time", me.decimals);
    }
}

/// `CAST(a AS DATE)`, `DATE(a)`
#[derive(Clone)]
pub struct ItemTypecastDate {
    /// `false`: a comparison has put it there.
    pub explicit: bool,
}

impl FuncImpl for ItemTypecastDate {
    fn func_name(&self) -> &'static str {
        "cast_as_date"
    }
    fn functype(&self) -> Functype {
        Functype::Typecast
    }
    fn base(&self) -> Base {
        Base::Date
    }
    crate::func_boilerplate!();

    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.propagate_inherited_type(args[0], cx.type_properties(FieldType::Date))?;
        cx.reject_vector_in("cast_as_date", args)?;
        me.nullable = true;
        Ok(())
    }
    fn date_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DateVal> {
        let flags = flags | TIME_NO_DATE_FRAC_WARN | temporal_flags(cx.thd);
        let date = cx.val_date(args[0], flags)?;
        if date.is_none() && !self.explicit && !cx.is_null(args[0])? {
            return Ok(Some(DateVal::default()));
        }
        Ok(date)
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        print_cast(p, args[0], "date", 0);
    }
}

/// `MAKEDATE()`
#[derive(Clone)]
pub struct ItemFuncMakedate;

impl FuncImpl for ItemFuncMakedate {
    fn func_name(&self) -> &'static str {
        "makedate"
    }
    fn functype(&self) -> Functype {
        Functype::Makedate
    }
    fn base(&self) -> Base {
        Base::Date
    }
    crate::func_boilerplate!();

    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        me.nullable = true;
        cx.reject_vector_in("makedate", args)?;
        cx.param_type_is_default(args, FieldType::Longlong)
    }
    fn date_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], _flags: u32) -> Val<DateVal> {
        let Some(day) = cx.val_int(args[1])? else {
            return Ok(None);
        };
        let Some(year) = cx.val_int(args[0])? else {
            return Ok(None);
        };
        if !(0..=9999).contains(&year) || !(1..=MAX_DAY_NUMBER).contains(&day) {
            return Ok(None);
        }
        let year = if year < 100 {
            year_2000_handling(year as u32)
        } else {
            year as u32
        };
        let days = calc_daynr(year, 1, 1) + day - 1;
        Ok((1..=MAX_DAY_NUMBER)
            .contains(&days)
            .then(|| DateVal::from_day_number(days as u32)))
    }
}

/// `ADDTIME()`, `SUBTIME()`, `TIMESTAMP(a, b)`
#[derive(Clone)]
pub struct ItemFuncAddTime {
    pub datetime: bool,
    pub subtract: bool,
}

impl TemporalHybrid for ItemFuncAddTime {
    fn eval_datetime(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DatetimeVal> {
        let flags = flags | TIME_ONLY_VALID_DATES;
        let value = if me.data_type == FieldType::Datetime {
            cx.val_datetime(args[0], flags)?.map(TemporalVal::Datetime)
        } else {
            eval_temporal(cx, args[0], flags)?
        };
        let Some(value) = value else {
            return Ok(None);
        };
        let Some(other) = cx.val_time(args[1])? else {
            return Ok(None);
        };
        let mut a = match value {
            TemporalVal::Time(time) => {
                let sum = time.add(other, self.subtract);
                if sum.is_none() {
                    raise_temporal_overflow(self, cx, me, args, "TIME")?;
                }
                let sum = sum.unwrap_or_else(|| TimeVal::extreme_value(time.is_negative()));
                return Ok(Some(sum.into()));
            }
            TemporalVal::Datetime(dt) => dt,
        };
        convert_time_zone_displacement(cx.thd, &mut a)?;
        let b = MysqlTime::from(other);
        let l_sign = if self.subtract != (a.neg != b.neg) { -1 } else { 1 };
        let (neg, seconds, microseconds) = calc_time_diff(&a, &b, -l_sign);
        if neg != (a.neg && (seconds, microseconds) != (0, 0)) {
            return Ok(None);
        }
        let mut dt = calc_time_from_sec(false, seconds % SECONDS_IN_24H, microseconds);
        (dt.year, dt.month, dt.day) = get_date_from_daynr(seconds / SECONDS_IN_24H);
        dt.time_type = TimestampType::Datetime;
        if check_datetime_range(&dt) {
            raise_temporal_overflow(self, cx, me, args, "DATETIME")?;
            return Ok(None);
        }
        Ok((dt.day != 0).then_some(dt))
    }
    fn eval_date(&self, _: &mut EvalContext, _: &ItemBase, _: &[ItemId], _: u32) -> Val<DateVal> {
        Ok(None)
    }
    fn eval_time(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<TimeVal> {
        let Some(a) = cx.val_time(args[0])? else {
            return Ok(None);
        };
        let Some(b) = cx.val_time(args[1])? else {
            return Ok(None);
        };
        let sum = a.add(b, self.subtract);
        if sum.is_none() {
            raise_temporal_overflow(self, cx, me, args, "TIME")?;
        }
        Ok(sum)
    }
}

impl FuncImpl for ItemFuncAddTime {
    fn func_name(&self) -> &'static str {
        "add_time"
    }
    fn functype(&self) -> Functype {
        Functype::Addtime
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();

    hybrid_values!();
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(
            &args[..1],
            if self.datetime {
                FieldType::Datetime
            } else {
                FieldType::Time
            },
        )?;
        cx.param_type_is_default(&args[1..], FieldType::Time)?;
        cx.reject_vector_in("add_time", args)?;
        let from = cx.base(args[0]).data_type;
        if from == FieldType::Time && !self.datetime {
            let decimals = cx.time_precision(args[0])?.max(cx.time_precision(args[1])?);
            me.set_data_type_time(decimals);
        } else if self.datetime || matches!(from, FieldType::Datetime | FieldType::Timestamp | FieldType::Date) {
            let decimals = cx.datetime_precision(args[0])?.max(cx.time_precision(args[1])?);
            me.set_data_type_datetime(decimals);
        } else {
            me.collation.collation = cx.default_charset();
            me.set_data_type_char(MAX_DATETIME_FULL_WIDTH);
        }
        me.nullable = true;
        Ok(())
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        p.text(match (self.datetime, self.subtract) {
            (true, _) => "timestamp(",
            (false, false) => "addtime(",
            (false, true) => "subtime(",
        });
        p.args(args);
        p.text(")");
    }
    fn eq_specific(&self, other: &dyn FuncImpl) -> bool {
        let other = other.as_any().downcast_ref::<ItemFuncAddTime>();
        other.is_some_and(|o| o.datetime == self.datetime && o.subtract == self.subtract)
    }
}

/// `TIMEDIFF()`
#[derive(Clone)]
pub struct ItemFuncTimediff;

impl FuncImpl for ItemFuncTimediff {
    fn func_name(&self) -> &'static str {
        "timediff"
    }
    fn functype(&self) -> Functype {
        Functype::Timediff
    }
    fn base(&self) -> Base {
        Base::Time
    }
    crate::func_boilerplate!();

    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.reject_vector_in("timediff", args)?;
        cx.param_type_uses_non_param(args, FieldType::Varchar)?;
        let decimals = cx.time_precision(args[0])?.max(cx.time_precision(args[1])?);
        me.set_data_type_time(decimals);
        me.nullable = true;
        Ok(())
    }
    fn time_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<TimeVal> {
        let Some(a) = eval_temporal(cx, args[0], 0)? else {
            return Ok(None);
        };
        let Some(b) = eval_temporal(cx, args[1], 0)? else {
            return Ok(None);
        };
        let (mut a, mut b) = (a.into_time(), b.into_time());
        for t in [&mut a, &mut b] {
            if t.time_type == TimestampType::Date {
                date_to_datetime(t);
            }
            convert_time_zone_displacement(cx.thd, t)?;
        }
        if a.time_type != b.time_type {
            return Ok(None);
        }
        let (neg, seconds, microseconds) = calc_time_diff(&a, &b, if a.neg != b.neg { -1 } else { 1 });
        let neg = neg != (a.neg && (seconds, microseconds) != (0, 0));
        let mut diff = calc_time_from_sec(neg, seconds, microseconds);
        if check_time_range_quick(&diff) {
            cx.warn_time(
                &ErrConvString::from_time(&diff, me.decimals.into()),
                TimestampType::Time,
            )?;
            adjust_time_range(&mut diff, &mut 0);
        }
        Ok(Some(TimeVal::from(&diff)))
    }
}

/// `MAKETIME()`
#[derive(Clone)]
pub struct ItemFuncMaketime;

impl FuncImpl for ItemFuncMaketime {
    fn func_name(&self) -> &'static str {
        "maketime"
    }
    fn functype(&self) -> Functype {
        Functype::Maketime
    }
    fn base(&self) -> Base {
        Base::Time
    }
    crate::func_boilerplate!();

    fn init(&mut self, me: &mut ItemBase) {
        me.nullable = true;
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.reject_vector_in("maketime", args)?;
        cx.param_type_is_default(&args[..2], FieldType::Longlong)?;
        cx.param_type_is_default(&args[2..], FieldType::Newdecimal)?;
        me.set_data_type_time(cx.base(args[2]).decimals.min(6));
        Ok(())
    }
    fn time_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<TimeVal> {
        let Some(hour) = cx.val_int(args[0])? else {
            return Ok(None);
        };
        let Some(minute) = cx.val_int(args[1])? else {
            return Ok(None);
        };
        let Some(second) = cx.val_decimal(args[2])? else {
            return Ok(None);
        };
        let (error, second) = my_decimal2lldiv_t(cx.thd, mysys::decimal::E_DEC_FATAL_ERROR, &second);
        if error != 0 || !(0..60).contains(&minute) || !(0..60).contains(&second.quot) || second.rem < 0 {
            return Ok(None);
        }
        let unsigned = cx.items[args[0]].base.unsigned_flag;
        let negative = hour < 0 && !unsigned;
        let time = u32::try_from(hour.unsigned_abs())
            .ok()
            .filter(|_| hour >= 0 || negative)
            .and_then(|hour| {
                TimeVal::make_time(
                    negative,
                    hour,
                    minute as u32,
                    second.quot as u32,
                    (second.rem / 1000) as u32,
                )
            });
        let nanoseconds = second.rem % 1000;
        if let Some(time) = time {
            if cx.thd.is_fsp_truncate_mode() || nanoseconds < 500 {
                return Ok(Some(time));
            }
            if !time.is_extreme_value(!negative) {
                let nanoseconds = if negative { -nanoseconds } else { nanoseconds };
                return Ok(Some(time.add_nanoseconds_round(nanoseconds).unwrap_or(time)));
            }
        }
        // As it is printed once the sign is taken off a number that is not too large.
        let mut text = if unsigned {
            (hour as u64).to_string()
        } else {
            hour.to_string()
        };
        if negative && hour >= -(u32::MAX as i64) {
            text = hour.unsigned_abs().to_string();
        }
        text += &format!(":{minute:02}:{:02}", second.quot);
        if second.rem != 0 {
            let dec = cx.items[args[2]].base.decimals.min(9) as usize;
            text += &format!(".{:0dec$}", second.rem / 10i64.pow(9 - dec as u32));
        }
        cx.warn_time(
            &ErrConvString::from_bytes(text.as_bytes(), my_charset_bin),
            TimestampType::Time,
        )?;
        Ok(Some(TimeVal::extreme_value(negative)))
    }
}

/// `TIMESTAMPDIFF()`
#[derive(Clone)]
pub struct ItemFuncTimestampDiff(pub IntervalType);

impl FuncImpl for ItemFuncTimestampDiff {
    fn func_name(&self) -> &'static str {
        "timestampdiff"
    }
    fn functype(&self) -> Functype {
        Functype::Timestampdiff
    }
    fn base(&self) -> Base {
        Base::Int
    }
    crate::func_boilerplate!();

    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.reject_vector_in("timestampdiff", args)?;
        cx.param_type_is_default(args, FieldType::Datetime)?;
        me.nullable = true;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let Some(a) = cx.val_datetime(args[0], TIME_ONLY_VALID_DATES)? else {
            return Ok(None);
        };
        let Some(b) = cx.val_datetime(args[1], TIME_ONLY_VALID_DATES)? else {
            return Ok(None);
        };
        let (is_neg, seconds, microseconds) = calc_time_diff(&b, &a, 1);
        let (first, last) = if is_neg { (b, a) } else { (a, b) };
        let months = || {
            let within = |t: &MysqlTime| (t.day, t.hour, t.minute, t.second, t.second_part);
            let months = (last.year as i64 - first.year as i64) * 12 + last.month as i64 - first.month as i64;
            months - (within(&last) < within(&first)) as i64
        };
        let value = match self.0 {
            IntervalType::Year => months() / 12,
            IntervalType::Quarter => months() / 3,
            IntervalType::Month => months(),
            IntervalType::Week => seconds / SECONDS_IN_24H / 7,
            IntervalType::Day => seconds / SECONDS_IN_24H,
            IntervalType::Hour => seconds / 3600,
            IntervalType::Minute => seconds / 60,
            IntervalType::Second => seconds,
            IntervalType::Microsecond => seconds * 1_000_000 + microseconds,
            _ => return Ok(None),
        };
        Ok(Some(if is_neg { -value } else { value }))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        p.text("timestampdiff(");
        p.text(&INTERVAL_NAMES[self.0 as usize].to_uppercase());
        for &arg in args {
            p.text(",");
            p.item(arg);
        }
        p.text(")");
    }
    fn eq_specific(&self, other: &dyn FuncImpl) -> bool {
        other
            .as_any()
            .downcast_ref::<ItemFuncTimestampDiff>()
            .is_some_and(|o| o.0 == self.0)
    }
}

/// `GET_FORMAT()`
#[derive(Clone)]
pub struct ItemFuncGetFormat(pub TimestampType);

impl FuncImpl for ItemFuncGetFormat {
    fn func_name(&self) -> &'static str {
        "get_format"
    }
    fn functype(&self) -> Functype {
        Functype::GetFormat
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();

    fn init(&mut self, me: &mut ItemBase) {
        me.collation.repertoire = MY_REPERTOIRE_ASCII;
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.reject_vector_in("get_format", args)?;
        cx.param_type_is_default(args, FieldType::Varchar)?;
        me.nullable = true;
        me.collation.collation = cx.default_charset();
        me.set_data_type_string_32(17);
        Ok(())
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let mut name = Buf::new();
        if cx.val_str_ascii(args[0], &mut name)?.is_none() {
            return Ok(None);
        }
        let known = |f: &&KnownDateTimeFormat| f.format_name.as_bytes().eq_ignore_ascii_case(name.as_bytes());
        let Some(format) = KNOWN_DATE_TIME_FORMATS.iter().find(known) else {
            return Ok(None);
        };
        out.copy_from(get_date_time_format_str(format, self.0).as_bytes(), my_charset_numeric);
        cx.ascii_result(me, out);
        Ok(Some(()))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        p.text("get_format(");
        p.text(match self.0 {
            TimestampType::Date => "DATE, ",
            TimestampType::Time => "TIME, ",
            _ => "DATETIME, ",
        });
        p.item(args[0]);
        p.text(")");
    }
    fn eq_specific(&self, other: &dyn FuncImpl) -> bool {
        other
            .as_any()
            .downcast_ref::<ItemFuncGetFormat>()
            .is_some_and(|o| o.0 == self.0)
    }
}

/// `STR_TO_DATE()`
#[derive(Clone)]
pub struct ItemFuncStrToTemporal {
    cached_timestamp_type: TimestampType,
}

impl Default for ItemFuncStrToTemporal {
    fn default() -> ItemFuncStrToTemporal {
        ItemFuncStrToTemporal {
            cached_timestamp_type: TimestampType::Datetime,
        }
    }
}

/// What `extract_date_time` keeps while it reads.
#[derive(Default)]
struct Extracted {
    t: MysqlTime,
    weekday: i64,
    yearday: i64,
    daypart: u32,
    week_number: Option<i64>,
    strict_week_number_year: Option<i64>,
    usa_time: bool,
    sunday_first: bool,
    strict_week_number: bool,
    strict_year_is_x: bool,
    /// What `%r` or `%T` was to be read from and is no time.
    wrong_time: Option<Vec<u8>>,
}

/// `check_word`: the number of the word of a list that the text begins with, from 1.
fn check_word(words: &[&str], text: &mut &[u8]) -> Option<i64> {
    let length = text.iter().take_while(|c| c.is_ascii_alphabetic()).count();
    let (word, rest) = text.split_at(length);
    let is_start = |w: &&str| w.len() >= word.len() && w.as_bytes()[..word.len()].eq_ignore_ascii_case(word);
    let exact = words.iter().position(|w| w.as_bytes().eq_ignore_ascii_case(word));
    let mut starts = words.iter().enumerate().filter(|(_, w)| is_start(w)).map(|(i, _)| i);
    let found = exact.or_else(|| starts.next().filter(|_| starts.next().is_none()))?;
    *text = rest;
    Some(found as i64 + 1)
}

/// A number of at most `width` digits at the start of the text; `None`: there is none.
fn read_number(text: &mut &[u8], width: usize) -> Option<i64> {
    let read = mysys::my_strtoll10::my_strtoll10(&text[..width.min(text.len())]);
    *text = &text[read.end..];
    (read.error <= 0).then_some(read.value)
}

/// The directives of a format, `%r` and `%T` with their own formats; `None`: the text does not fit.
fn extract(format: &[u8], text: &mut &[u8], e: &mut Extracted) -> Option<()> {
    let locale = my_locale_by_number(0).expect("en_US");
    let mut chars = format.iter().copied().peekable();
    while let Some(c) = chars.next() {
        *text = text.trim_ascii_start();
        if text.is_empty() {
            break;
        }
        let Some(directive) = chars.next_if(|_| c == b'%') else {
            if !matches!(c, b' ' | b'\t'..=b'\r') {
                *text = text.strip_prefix(&[c])?;
            }
            continue;
        };
        let skip = |text: &mut &[u8], what: fn(&u8) -> bool| {
            let length = text.iter().take_while(|c| what(c)).count();
            *text = &text[length..];
        };
        match directive {
            b'Y' => {
                let before = text.len();
                let year = read_number(text, 4)? as u32;
                e.t.year = if before - text.len() <= 2 {
                    year_2000_handling(year)
                } else {
                    year
                };
            }
            b'y' => e.t.year = year_2000_handling(read_number(text, 2)? as u32),
            b'm' | b'c' => e.t.month = read_number(text, 2)? as u32,
            b'M' => e.t.month = check_word(locale.month_names, text)? as u32,
            b'b' => e.t.month = check_word(locale.ab_month_names, text)? as u32,
            b'd' | b'e' => e.t.day = read_number(text, 2)? as u32,
            b'D' => {
                e.t.day = read_number(text, 2)? as u32;
                *text = &text[text.len().min(2)..];
            }
            b'h' | b'I' | b'l' | b'k' | b'H' => {
                e.usa_time |= matches!(directive, b'h' | b'I' | b'l');
                e.t.hour = read_number(text, 2)? as u32;
            }
            b'i' => e.t.minute = read_number(text, 2)? as u32,
            b's' | b'S' => e.t.second = read_number(text, 2)? as u32,
            b'f' => {
                let before = text.len();
                let value = read_number(text, 6)?;
                e.t.second_part = (value * 10i64.pow(6 - (before - text.len()) as u32)) as _;
            }
            b'p' => {
                if !e.usa_time {
                    return None;
                }
                let (half, rest) = text.split_at_checked(2)?;
                match half.to_ascii_uppercase().as_slice() {
                    b"PM" => e.daypart = 12,
                    b"AM" => {}
                    _ => return None,
                }
                *text = rest;
            }
            b'W' => e.weekday = check_word(locale.day_names, text)?,
            b'a' => e.weekday = check_word(locale.ab_day_names, text)?,
            b'w' => {
                let value = read_number(text, 1).filter(|v| (0..7).contains(v))?;
                e.weekday = if value == 0 { 7 } else { value };
            }
            b'j' => e.yearday = read_number(text, 3)?,
            b'V' | b'U' | b'v' | b'u' => {
                e.sunday_first = matches!(directive, b'U' | b'V');
                e.strict_week_number = matches!(directive, b'V' | b'v');
                let week = read_number(text, 2)?;
                e.week_number = Some(week);
                if !(0..=53).contains(&week) || e.strict_week_number && week == 0 {
                    return None;
                }
            }
            b'X' | b'x' => {
                e.strict_year_is_x = directive == b'X';
                e.strict_week_number_year = Some(read_number(text, 4)?);
            }
            b'r' | b'T' => {
                let mut part = Extracted::default();
                std::mem::swap(&mut part.t, &mut e.t);
                let given = *text;
                let format = if directive == b'r' {
                    TIME_AMPM_FORMAT
                } else {
                    TIME_24HRS_FORMAT
                };
                if extract(format.as_bytes(), text, &mut part)
                    .and_then(|()| usa_hour(&mut part))
                    .is_none()
                {
                    e.wrong_time = Some(given.to_vec());
                    return None;
                }
                e.t = part.t;
            }
            b'.' => skip(text, |c| c.is_ascii_punctuation()),
            b'@' => skip(text, |c| c.is_ascii_alphabetic()),
            b'#' => skip(text, |c| c.is_ascii_digit()),
            _ => return None,
        }
    }
    Some(())
}

/// An hour from 1 to 12, with what `%p` said.
fn usa_hour(e: &mut Extracted) -> Option<()> {
    if e.usa_time {
        if !(1..=12).contains(&e.t.hour) {
            return None;
        }
        e.t.hour = e.t.hour % 12 + e.daypart;
    }
    Some(())
}

/// `extract_date_time`: `None` when the text is not of the format or no date.
fn extract_date_time(
    format: &[u8],
    text: &mut &[u8],
    is_time: bool,
    flags: u32,
    e: &mut Extracted,
) -> Option<MysqlTime> {
    extract(format, text, e)?;
    usa_hour(e)?;
    let mut t = e.t;
    let mut from_days = |days: i64| {
        (1..=MAX_DAY_NUMBER)
            .contains(&days)
            .then(|| (t.year, t.month, t.day) = get_date_from_daynr(days))
    };
    let year = e.t.year;
    if e.yearday > 0 {
        from_days(calc_daynr(year, 1, 1) + e.yearday - 1)?;
    }
    if let Some(week) = e.week_number.filter(|_| e.weekday != 0) {
        let strict_year = e.strict_week_number_year;
        let fits = match e.strict_week_number {
            true => strict_year.is_some() && e.strict_year_is_x == e.sunday_first,
            false => strict_year.is_none(),
        };
        if !fits {
            return None;
        }
        let first = calc_daynr(strict_year.map_or(year, |y| y as u32), 1, 1);
        let weekday_b = calc_weekday(first, e.sunday_first) as i64;
        from_days(if e.sunday_first {
            first + if weekday_b == 0 { 0 } else { 7 } - weekday_b + (week - 1) * 7 + e.weekday % 7
        } else {
            first + if weekday_b <= 3 { 0 } else { 7 } - weekday_b + (week - 1) * 7 + e.weekday - 1
        })?;
    }
    let flags = if is_time { flags & !TIME_NO_ZERO_DATE } else { flags };
    t.time_type = TimestampType::Datetime;
    let is_wrong = check_datetime_range(&t) || check_date(&t, non_zero_date(&t), flags, &mut 0);
    (!is_wrong).then_some(t)
}

impl ItemFuncStrToTemporal {
    /// `fix_from_format`: what the format has parts of.
    fn fix_from_format(&mut self, me: &mut ItemBase, format: &[u8]) {
        let mut directives = Vec::new();
        let mut chars = format.iter().copied().peekable();
        while let Some(c) = chars.next() {
            directives.extend(chars.next_if(|_| c == b'%'));
        }
        let uses = |what: &[u8]| directives.iter().any(|d| what.contains(d));
        let (fraction, date) = (uses(b"f"), uses(b"MVUXYWabcjmvuxyw"));
        let time = fraction || uses(b"HISThiklrs");
        let decimals = if fraction { 6 } else { 0 };
        self.cached_timestamp_type = match (date, time) {
            (true, true) => TimestampType::Datetime,
            (false, true) => TimestampType::Time,
            (_, false) => TimestampType::Date,
        };
        match self.cached_timestamp_type {
            TimestampType::Datetime => me.set_data_type_datetime(decimals),
            TimestampType::Time => me.set_data_type_time(decimals),
            _ => me.set_data_type_date(),
        }
    }
}

impl TemporalHybrid for ItemFuncStrToTemporal {
    fn eval_datetime(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DatetimeVal> {
        let flags = flags | temporal_flags(cx.thd);
        let (mut text, mut format) = (Buf::new(), Buf::new());
        if cx.val_str(args[0], &mut text)?.is_none() || cx.val_str(args[1], &mut format)?.is_none() {
            return Ok(None);
        }
        let is_time = me.data_type == FieldType::Time;
        let mut rest = text.as_bytes();
        let mut parts = Extracted::default();
        let read = extract_date_time(format.as_bytes(), &mut rest, is_time, flags, &mut parts);
        if read.is_some() && !rest.trim_ascii_start().is_empty() {
            let shown = ErrConvString::from_bytes(text.as_bytes(), my_charset_bin);
            cx.warn_time(&shown, self.cached_timestamp_type)?;
        }
        // `date_should_be_null`
        let has_zero =
            |t: &MysqlTime| flags & TIME_NO_ZERO_DATE != 0 && !is_time && (t.year == 0 || t.month == 0 || t.day == 0);
        let Some(mut t) = read.filter(|t| !has_zero(t)) else {
            let (what, shown) = match &parts.wrong_time {
                Some(part) => ("time", &part[..]),
                None => ("datetime", text.as_bytes()),
            };
            let args = [
                what.into(),
                (&shown[..shown.len().min(127)]).into(),
                "str_to_date".into(),
            ];
            cx.warn_checked(errors::ER_WRONG_VALUE_FOR_TYPE, &args)?;
            return Ok(None);
        };
        t.time_type = self.cached_timestamp_type;
        if t.time_type == TimestampType::Time && t.day != 0 {
            t.hour += t.day * 24;
            t.day = 0;
        }
        Ok(Some(t))
    }
    fn eval_date(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DateVal> {
        Ok(self.eval_datetime(cx, me, args, flags)?.map(|dt| DateVal::from(&dt)))
    }
    fn eval_time(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<TimeVal> {
        Ok(self.eval_datetime(cx, me, args, 0)?.map(|dt| TimeVal::from(&dt)))
    }
}

impl FuncImpl for ItemFuncStrToTemporal {
    fn func_name(&self) -> &'static str {
        "str_to_date"
    }
    fn base(&self) -> Base {
        Base::Str
    }
    crate::func_boilerplate!();

    hybrid_values!();
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Varchar)?;
        cx.reject_vector_in("str_to_date", args)?;
        me.nullable = true;
        self.cached_timestamp_type = TimestampType::Datetime;
        me.set_data_type_datetime(6);
        if cx.may_eval_const_item(args[1]) {
            let mut format = Buf::new();
            if cx
                .eval_const(&[args[1]], |cx| cx.val_str(args[1], &mut format))?
                .is_some()
            {
                self.fix_from_format(me, format.as_bytes());
            }
        }
        Ok(())
    }
}

/// `LAST_DAY()`
#[derive(Clone)]
pub struct ItemFuncLastDay;

impl FuncImpl for ItemFuncLastDay {
    fn func_name(&self) -> &'static str {
        "last_day"
    }
    fn functype(&self) -> Functype {
        Functype::LastDay
    }
    fn base(&self) -> Base {
        Base::Date
    }
    crate::func_boilerplate!();

    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        me.nullable = true;
        cx.reject_vector_in("last_day", args)?;
        cx.param_type_is_default(args, FieldType::Datetime)
    }
    fn date_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DateVal> {
        let Some(date) = cx.val_date(args[0], flags)? else {
            return Ok(None);
        };
        if date.month() == 0 {
            let shown = MysqlTime {
                time_type: TimestampType::Date,
                ..date.to_datetime()
            };
            cx.warn_time(&ErrConvString::from_time(&shown, 0), TimestampType::Date)?;
            return Ok(None);
        }
        Ok(Some(date.last_day_of_month()))
    }
}

/// `a AT TIME ZONE '+00:00'`
#[derive(Clone)]
pub struct ItemFuncAtTimeZone {
    pub specifier: Box<[u8]>,
    pub is_interval: bool,
}

impl FuncImpl for ItemFuncAtTimeZone {
    fn func_name(&self) -> &'static str {
        "time_zone"
    }
    fn base(&self) -> Base {
        Base::Datetime
    }
    crate::func_boilerplate!();

    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        _me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        let from = &cx.items[args[0]];
        let is_literal = matches!(
            &from.kind,
            ItemKind::Literal(Literal {
                value: CachedValue::Datetime(_),
                typed: true,
                ..
            })
        );
        if !matches!(from.base.data_type, FieldType::Timestamp | FieldType::Null) && !is_literal {
            return Err(cx
                .thd
                .my_error(errors::ER_INVALID_CAST, &["TIMESTAMP WITH TIME ZONE".into()]));
        }
        if &*self.specifier != b"+00:00" && (self.is_interval || &*self.specifier != b"UTC") {
            return Err(cx
                .thd
                .my_error(errors::ER_UNKNOWN_TIME_ZONE, &[(&*self.specifier).into()]));
        }
        Ok(())
    }
    fn datetime_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DatetimeVal> {
        let mut warnings = 0;
        let seconds = if cx.items[args[0]].base.data_type == FieldType::Timestamp {
            match cx.get_timeval(args[0], &mut warnings)? {
                Some(tm) => tm.tv_sec,
                None => return Ok(None),
            }
        } else {
            let Some(dt) = cx.val_datetime(args[0], flags)? else {
                return Ok(None);
            };
            let tz = cx.thd.time_zone();
            match mysys::sql_time::datetime_to_timeval(&dt, &tz, &mut warnings) {
                Some(tm) => tm.tv_sec,
                None => return Ok(None),
            }
        };
        Ok((warnings == 0).then(|| MY_TZ_OFFSET0.gmt_sec_to_TIME(seconds)))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        p.item(args[0]);
        p.text(" AT TIME ZONE '+00:00'");
    }
}
