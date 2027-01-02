// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item.cc.

//! Evaluating items: `val_int` and the others for every class, and the conversions between the types with their warnings.
//!
//! In MySQL a value function that fails returns something and leaves the error in the session. Here it returns `Err`. A statement with IGNORE has a
//! handler that turns some errors into warnings; then `Err` comes back although `thd.da().is_error()` is false, and the loop over the rows takes
//! the value as NULL and goes on.

use crate::*;
use handler::{Field, FieldType, ItemResult, Record, json_to_string};
use json::{JsonRef, JsonWrapper};
use mysys::my_decimal::*;
use mysys::my_time::*;
use session::sql_time::*;
use session::{Reported, Severity};
use std::sync::Arc;
use strings::CharsetInfo;

#[inline]
pub fn int_as_double(v: i64, unsigned_flag: bool) -> f64 {
    if unsigned_flag { v as u64 as f64 } else { v as f64 }
}

/// `llrint_with_overflow_check`: `None` when it does not fit.
#[inline]
pub fn round_to_i64(v: f64) -> Option<i64> {
    // `i64::MAX as f64` is 2^63, which does not fit; it is let through as MySQL's LLONG_MAX_DOUBLE is the number below it.
    (v >= i64::MIN as f64 && v < i64::MAX as f64).then(|| v.round_ties_even() as i64)
}

/// The conversions of a value that has been read already. A warning goes to the session.
impl EvalContext<'_> {
    pub fn decimal_to_int(&mut self, v: &MyDecimal, unsigned_flag: bool) -> i64 {
        my_decimal2int(self.thd, mysys::decimal::E_DEC_FATAL_ERROR, v, unsigned_flag).1
    }

    pub fn int_to_decimal(&mut self, v: i64, unsigned_flag: bool) -> MyDecimal {
        let mut d = MyDecimal::default();
        int2my_decimal(v, unsigned_flag, &mut d);
        d
    }

    pub fn double_to_decimal(&mut self, v: f64) -> MyDecimal {
        let mut d = MyDecimal::default();
        double2my_decimal(self.thd, mysys::decimal::E_DEC_FATAL_ERROR, v, &mut d);
        d
    }

    pub fn round_decimal(&mut self, v: &MyDecimal, decimals: u8) -> MyDecimal {
        let mut d = MyDecimal::default();
        my_decimal_round(
            self.thd,
            mysys::decimal::E_DEC_FATAL_ERROR,
            v,
            decimals as i32,
            false,
            &mut d,
        );
        d
    }

    pub fn decimal_to_string(&mut self, v: &MyDecimal, decimals: u8, cs: &'static CharsetInfo, out: &mut SqlString) {
        let rounded = self.round_decimal(v, decimals);
        strings::my_decimal2string(self.thd, mysys::decimal::E_DEC_FATAL_ERROR, &rounded, 0, 0, out);
        out.set_charset(cs);
    }

    pub fn date_to_decimal(&mut self, d: DateVal) -> MyDecimal {
        let mut out = MyDecimal::default();
        mysys::my_decimal::date_to_decimal(d, &mut out);
        out
    }

    pub fn time_to_decimal(&mut self, t: TimeVal) -> MyDecimal {
        let mut out = MyDecimal::default();
        mysys::my_decimal::time_to_decimal(t, &mut out);
        out
    }

    pub fn datetime_to_decimal(&mut self, dt: &DatetimeVal) -> MyDecimal {
        let mut out = MyDecimal::default();
        mysys::my_decimal::datetime_to_decimal(dt, &mut out);
        out
    }

    /// `val_int_from_time`
    pub fn time_to_int(&mut self, t: TimeVal) -> i64 {
        if self.thd.is_fsp_truncate_mode() {
            t.to_int_truncated()
        } else {
            t.to_int_rounded()
        }
    }

    /// `val_int_from_datetime`: rounding may go beyond the last second there is.
    pub fn datetime_to_int(&mut self, dt: &DatetimeVal) -> Val<i64> {
        if self.thd.is_fsp_truncate_mode() {
            return Ok(Some(TIME_to_ulonglong_datetime(dt) as i64));
        }
        let mut warnings = 0;
        let v = TIME_to_ulonglong_datetime_round(dt, &mut warnings) as i64;
        propagate_datetime_overflow(self.thd, &mut warnings);
        Ok(Some(v))
    }

    pub fn date_to_string(&mut self, d: DateVal, out: &mut SqlString) {
        if d.year() > 9999 {
            // What stands for no date in LEAST and GREATEST.
            let text = format!("{}-{:02}-{:02}", d.year(), d.month(), d.day());
            return out.copy_from(text.as_bytes(), my_charset_numeric);
        }
        let mut buf = [0; MAX_DATE_STRING_REP_LENGTH];
        let len = d.to_string(&mut buf);
        out.copy_from(&buf[..len], my_charset_numeric);
    }

    /// A parameter that stands for a text has the decimals of one: no digits are told.
    pub fn time_to_string(&mut self, t: TimeVal, decimals: u8, out: &mut SqlString) {
        let mut buf = [0; MAX_DATE_STRING_REP_LENGTH];
        let len = t.to_string(&mut buf, u32::from(decimals.min(crate::DATETIME_MAX_DECIMALS)));
        out.copy_from(&buf[..len], my_charset_numeric);
    }

    pub fn datetime_to_string(&mut self, dt: &DatetimeVal, decimals: u8, out: &mut SqlString) {
        let mut buf = [0; MAX_DATE_STRING_REP_LENGTH];
        let len = my_datetime_to_str(dt, &mut buf, u32::from(decimals.min(crate::DATETIME_MAX_DECIMALS)));
        out.copy_from(&buf[..len], my_charset_numeric);
    }

    /// `longlong_from_string_with_check`; `unsigned_target` is -1 where the target's sign is not known.
    pub fn string_to_int(&mut self, s: &SqlString, warn: bool, unsigned_target: i32) -> i64 {
        let cs = s.charset();
        let mysys::my_strtoll10::Strtoll10 {
            value: v,
            end,
            error: err,
        } = cs.strtoll10(s.as_bytes());
        if !warn {
            return v;
        }
        if err > 0 || !only_spaces(cs, &s.as_bytes()[end..]) {
            self.warn_truncated("INTEGER", s);
        }
        if err < 0 && unsigned_target == 1 {
            self.warn_text("Cast to unsigned converted negative integer to its positive complement");
        } else if err == 0 && v < 0 && unsigned_target == 0 {
            self.warn_text("Cast to signed converted positive out-of-range integer to its negative complement");
        }
        v
    }

    /// `double_from_string_with_check`
    pub fn string_to_double(&mut self, s: &SqlString, warn: bool) -> f64 {
        let cs = s.charset();
        let strings::StrNum {
            value: v,
            end,
            error: err,
        } = cs.strntod(s.as_bytes());
        if warn && (err != 0 || !only_spaces(cs, &s.as_bytes()[end..])) {
            self.warn_truncated("DOUBLE", s);
        }
        v
    }

    /// `val_decimal_from_string`
    pub fn string_to_decimal(&mut self, s: &SqlString) -> MyDecimal {
        use mysys::decimal::{E_DEC_BAD_NUM, E_DEC_FATAL_ERROR};
        let mut d = MyDecimal::default();
        if strings::str2my_decimal(
            self.thd,
            E_DEC_FATAL_ERROR & !E_DEC_BAD_NUM,
            s.as_bytes(),
            s.charset(),
            &mut d,
        ) != 0
        {
            self.warn_truncated("DECIMAL", s);
        }
        d
    }

    /// `Item_str_func::val_decimal`
    pub fn func_string_to_decimal(&mut self, s: &SqlString) -> MyDecimal {
        let mut d = MyDecimal::default();
        strings::str2my_decimal(
            self.thd,
            mysys::decimal::E_DEC_FATAL_ERROR,
            s.as_bytes(),
            s.charset(),
            &mut d,
        );
        d
    }

    fn warn_truncated(&mut self, type_name: &'static str, s: &SqlString) {
        let text = ErrConvString::from_bytes(s.as_bytes(), s.charset());
        self.thd.push_warning(
            Severity::Warning,
            errors::ER_TRUNCATED_WRONG_VALUE,
            &[type_name.into(), text.as_bytes().into()],
        );
    }

    fn warn_text(&mut self, text: &str) {
        self.thd.raise(session::SqlCondition::new(
            errors::ER_UNKNOWN_ERROR,
            Severity::Warning,
            text.into(),
        ));
    }

    /// `push_warning`, and `Err` when a handler of strict mode has made it an error.
    pub fn warn_checked(&mut self, code: u32, args: &[errors::Arg]) -> Result<(), Reported> {
        self.thd.push_warning(Severity::Warning, code, args);
        self.thd.check_error()
    }

    /// `Item::default_charset`
    pub fn default_charset(&self) -> &'static CharsetInfo {
        strings::find_by_id(self.thd.variables.collation_connection.0 as u32).expect("the variable holds a collation")
    }

    pub fn is_strict_mode(&self) -> bool {
        self.thd.variables.sql_mode & (session::MODE_STRICT_TRANS_TABLES | session::MODE_STRICT_ALL_TABLES) != 0
    }

    pub fn time_to_date(&mut self, t: TimeVal) -> DateVal {
        session::sql_time::time_to_date(self.thd, t)
    }

    pub fn time_to_datetime(&mut self, t: TimeVal) -> DatetimeVal {
        session::sql_time::time_to_datetime(self.thd, t)
    }

    /// `get_date_from_non_temporal`
    pub fn value_to_date(&mut self, v: &CachedValue, flags: u32) -> Val<DateVal> {
        Ok(match v {
            CachedValue::Int(v) => int_to_date_with_warn(self.thd, *v, flags)?,
            CachedValue::Real(v) => double_to_date_with_warn(self.thd, *v, flags)?,
            CachedValue::Decimal(v) => decimal_to_date_with_warn(self.thd, v, flags)?,
            CachedValue::String(s) => str_to_date_with_warn(self.thd, s, flags)?,
            _ => None,
        })
    }

    /// `get_datetime_from_non_temporal`
    pub fn value_to_datetime(&mut self, v: &CachedValue, flags: u32) -> Val<DatetimeVal> {
        Ok(match v {
            CachedValue::Int(v) => int_to_datetime_with_warn(self.thd, *v, flags)?,
            CachedValue::Real(v) => double_to_datetime_with_warn(self.thd, *v, flags)?,
            CachedValue::Decimal(v) => decimal_to_datetime_with_warn(self.thd, v, flags)?,
            CachedValue::String(s) => str_to_datetime_with_warn(self.thd, s, flags)?,
            _ => None,
        })
    }

    /// `get_time_from_non_temporal`
    pub fn value_to_time(&mut self, v: &CachedValue) -> Val<TimeVal> {
        Ok(match v {
            CachedValue::Int(v) => int_to_time_with_warn(self.thd, *v)?,
            CachedValue::Real(v) => double_to_time_with_warn(self.thd, *v)?,
            CachedValue::Decimal(v) => decimal_to_time_with_warn(self.thd, v)?,
            CachedValue::String(s) => str_to_time_with_warn(self.thd, s)?,
            _ => None,
        })
    }
}

/// `Item_hex_string::val_int`: the bytes as a big-endian number.
fn hex_to_int(cx: &mut EvalContext, s: &SqlString) -> i64 {
    let (lost, low) = s.as_bytes().split_at(s.len().saturating_sub(8));
    if lost.iter().any(|&b| b != 0) {
        let mut text = b"x'".to_vec();
        for b in s.as_bytes() {
            // As many digits as MySQL's buffer for a message takes.
            if text.len() > 512 - 4 {
                break;
            }
            text.extend(format!("{b:02x}").bytes());
        }
        text.push(b'\'');
        let args = ["BINARY".into(), (&text).into()];
        cx.thd
            .push_warning(Severity::Warning, errors::ER_TRUNCATED_WRONG_VALUE, &args);
        return 0;
    }
    low.iter().fold(0, |v, &b| v << 8 | b as u64) as i64
}

fn only_spaces(cs: &CharsetInfo, rest: &[u8]) -> bool {
    rest.is_empty() || cs.scan(rest, strings::Sequence::Spaces) == rest.len()
}

/// A literal, a kept value or a parameter, read as another type: the methods of `Item_int`, `Item_decimal`, `Item_string`, `Item_cache_…`.
impl CachedValue {
    pub(crate) fn to_int(&self, cx: &mut EvalContext, me: &ItemBase) -> Val<i64> {
        Ok(Some(match self {
            CachedValue::Null => return Ok(None),
            CachedValue::Int(v) => *v,
            // `Item_float::val_int`: clamped, as the cast does.
            CachedValue::Real(v) => v.round_ties_even() as i64,
            CachedValue::Decimal(v) => cx.decimal_to_int(v, me.unsigned_flag),
            CachedValue::String(s) => cx.string_to_int(s, true, -1),
            CachedValue::Date(d) => d.to_int() as i64,
            CachedValue::Time(t) => cx.time_to_int(*t),
            CachedValue::Datetime(dt) => return cx.datetime_to_int(dt),
            CachedValue::Json(v) => cx.json_to_int(JsonRef::Dom(v), b"")?,
        }))
    }

    pub(crate) fn to_real(&self, cx: &mut EvalContext, me: &ItemBase) -> Option<f64> {
        Some(match self {
            CachedValue::Null => return None,
            CachedValue::Int(v) => int_as_double(*v, me.unsigned_flag),
            CachedValue::Real(v) => *v,
            CachedValue::String(s) => cx.string_to_double(s, true),
            CachedValue::Json(v) => cx.json_to_real(JsonRef::Dom(v), b"").unwrap_or(0.0),
            _ => my_decimal2double(&self.to_decimal(cx, me)?),
        })
    }

    pub(crate) fn to_decimal(&self, cx: &mut EvalContext, me: &ItemBase) -> Option<MyDecimal> {
        Some(match self {
            CachedValue::Null => return None,
            CachedValue::Int(v) => cx.int_to_decimal(*v, me.unsigned_flag),
            CachedValue::Real(v) => cx.double_to_decimal(*v),
            CachedValue::Decimal(v) => *v,
            CachedValue::String(s) => cx.string_to_decimal(s),
            CachedValue::Date(d) => cx.date_to_decimal(*d),
            CachedValue::Time(t) => cx.time_to_decimal(*t),
            CachedValue::Datetime(dt) => cx.datetime_to_decimal(dt),
            CachedValue::Json(v) => cx.json_to_decimal(JsonRef::Dom(v), b"").unwrap_or_default(),
        })
    }

    pub(crate) fn write(&self, cx: &mut EvalContext, me: &ItemBase, out: &mut SqlString) -> Option<()> {
        let cs = me.collation.collation;
        match self {
            CachedValue::Null => return None,
            // `Item_cache_bit::val_str`
            CachedValue::Int(v) if me.data_type == FieldType::Bit => {
                let length = (me.max_length as usize).div_ceil(8).min(8);
                out.copy_from(&v.to_be_bytes()[8 - length..], cs);
            }
            CachedValue::Int(v) => out.set_int(*v, me.unsigned_flag, cs),
            CachedValue::Real(v) => out.set_real(*v, me.decimals as u32, my_charset_bin),
            CachedValue::Decimal(v) => {
                strings::my_decimal2string(cx.thd, mysys::decimal::E_DEC_FATAL_ERROR, v, 0, 0, out);
            }
            CachedValue::String(s) => out.copy_from(s.as_bytes(), s.charset()),
            CachedValue::Date(d) => cx.date_to_string(*d, out),
            CachedValue::Time(t) => cx.time_to_string(*t, me.decimals, out),
            CachedValue::Datetime(dt) => cx.datetime_to_string(dt, me.decimals, out),
            CachedValue::Json(v) => {
                return json_to_string(cx.thd, JsonRef::Dom(v), true, b"", out).unwrap_or(None);
            }
        }
        Some(())
    }

    // The methods of `Item_cache_…` where they differ: a kept string is read as a number without a warning, and text is in the character
    // set of the connection.

    pub(crate) fn cached_to_int(&self, cx: &mut EvalContext, me: &ItemBase) -> Val<i64> {
        match self {
            CachedValue::String(s) => Ok(Some(s.charset().strntoll(s.as_bytes(), 10).value)),
            _ => self.to_int(cx, me),
        }
    }

    pub(crate) fn cached_to_real(&self, cx: &mut EvalContext, me: &ItemBase) -> Option<f64> {
        match self {
            CachedValue::String(s) => Some(cx.string_to_double(s, false)),
            _ => self.to_real(cx, me),
        }
    }

    pub(crate) fn cached_to_decimal(&self, cx: &mut EvalContext, me: &ItemBase) -> Option<MyDecimal> {
        match self {
            CachedValue::String(s) => Some(cx.func_string_to_decimal(s)),
            _ => self.to_decimal(cx, me),
        }
    }

    pub(crate) fn cached_write(&self, cx: &mut EvalContext, me: &ItemBase, out: &mut SqlString) -> Option<()> {
        match self {
            CachedValue::Int(v) if me.data_type != FieldType::Bit => {
                out.set_int(*v, me.unsigned_flag, cx.default_charset());
            }
            CachedValue::Real(v) => out.set_real(*v, me.decimals as u32, cx.default_charset()),
            CachedValue::Decimal(v) => cx.decimal_to_string(v, me.decimals, my_charset_numeric, out),
            _ => return self.write(cx, me, out),
        }
        Some(())
    }

    pub(crate) fn to_date(&self, cx: &mut EvalContext, flags: u32) -> Val<DateVal> {
        match self {
            CachedValue::Date(d) => Ok((d.check_date(flags) == 0).then_some(*d)),
            CachedValue::Datetime(_) => Ok(self.to_datetime(cx, flags)?.map(|dt| DateVal::strip_time(&dt))),
            CachedValue::Time(t) => Ok(Some(cx.time_to_date(*t))),
            CachedValue::Json(v) => cx.json_to_date(JsonRef::Dom(v), flags, b""),
            _ => cx.value_to_date(self, flags),
        }
    }

    pub(crate) fn to_datetime(&self, cx: &mut EvalContext, flags: u32) -> Val<DatetimeVal> {
        match self {
            CachedValue::Date(d) => Ok((d.check_date(flags) == 0).then(|| d.to_datetime())),
            CachedValue::Datetime(dt) => Ok((!check_date(dt, non_zero_date(dt), flags, &mut 0)).then_some(*dt)),
            CachedValue::Time(t) => Ok(Some(cx.time_to_datetime(*t))),
            CachedValue::Json(v) => cx.json_to_datetime(JsonRef::Dom(v), flags, b""),
            _ => cx.value_to_datetime(self, flags),
        }
    }

    pub(crate) fn to_time(&self, cx: &mut EvalContext) -> Val<TimeVal> {
        match self {
            CachedValue::Date(_) => Ok(Some(TimeVal::default())),
            CachedValue::Datetime(dt) => Ok(Some(TimeVal::strip_date(dt))),
            CachedValue::Time(t) => Ok(Some(*t)),
            CachedValue::Json(v) => cx.json_to_time(JsonRef::Dom(v), b""),
            _ => cx.value_to_time(self),
        }
    }
}

/// The field that an item reads, and its row; `None`: it is NULL.
#[inline]
pub(crate) fn column<'t>(
    tables: &'t OpenTables,
    services: &'t dyn ExprServices,
    items: &'t Items,
    kind: &ItemKind,
) -> Option<(&'t Field, &'t Record)> {
    let of = |id: ItemId| match &items[items.real_item(id)].kind {
        ItemKind::Field(f) => (f.table.expect("the column is resolved"), f.field_index),
        _ => unreachable!("DEFAULT() and VALUES() are of a column"),
    };
    let (table, field_index, row) = match kind {
        ItemKind::Field(f) => {
            let table = &tables[f.table.expect("the column is resolved")];
            if table.null_row {
                return None;
            }
            (table, f.field_index, &table.record[0])
        }
        ItemKind::DefaultValue(Some(id)) => {
            let (table, field_index) = of(*id);
            (&tables[table], field_index, &tables[table].share.default_values)
        }
        ItemKind::InsertValue(id) => {
            let (table, field_index) = of(*id);
            (&tables[table], field_index, services.insert_values(tables, table))
        }
        _ => unreachable!("no column"),
    };
    let field = &table.share.fields[field_index as usize];
    (!field.is_null(row)).then_some((field, row))
}

/// Each value function: a function's own method, a column's field, or a value that lies in the item.
macro_rules! by_class {
    ($cx:ident, $id:ident, $what:literal, $f:ident, $base:ident => $func:expr, $v:ident => $value:expr, $kept:ident => $cached:expr, $r:ident => $recurse:expr,
     $s:ident, $imp:ident => $sum:expr, $field:ident, $row:ident => $column:expr) => {{
        let items = $cx.items;
        let Item { base: $base, kind } = &items[$id];
        match kind {
            ItemKind::Func($f) => $func,
            ItemKind::Sum($s) => {
                let held = $s.held.borrow();
                let $imp: &dyn SumImpl = match &*held {
                    Some(held) => &**held,
                    None => &*$s.imp,
                };
                $sum
            }
            ItemKind::Literal(Literal { value: $v, .. }) => $value,
            ItemKind::HexBin(s) => {
                // Dates and times are read from its bytes as text, numbers from those of the number.
                let v = if matches!($what, "val_date" | "val_datetime" | "val_time") {
                    CachedValue::String(s.clone())
                } else {
                    CachedValue::Int(hex_to_int($cx, s))
                };
                let $v = &v;
                $value
            }
            ItemKind::Ref(r) => {
                if $cx.is_null_row(r) {
                    return Ok(None);
                }
                let $r = items.ref_item(r);
                let result = $recurse;
                if let (RefKind::NullHelper(owner), Ok(None)) = (r.kind, &result) {
                    $cx.tell_null(owner);
                }
                result
            }
            ItemKind::NameConst { value: r, .. } | ItemKind::ValuesColumn(r) => {
                let $r = *r;
                $recurse
            }
            ItemKind::Cache(c) => {
                $cx.fill_cache($base, c)?;
                let held = c.value.borrow();
                let $kept = held.as_ref().expect("the cache was filled");
                $cached
            }
            ItemKind::Param(p) => {
                let held = p.value.borrow();
                let signed;
                #[allow(unused_variables)]
                let $base = if matches!(&*held, Some(CachedValue::Int(_)))
                    && (p.unsigned_actual.get() != $base.unsigned_flag || $base.data_type == FieldType::Bit)
                {
                    signed = ItemBase {
                        unsigned_flag: p.unsigned_actual.get(),
                        data_type: FieldType::Longlong,
                        ..$base.clone()
                    };
                    &signed
                } else {
                    $base
                };
                let $v = held.as_ref().unwrap_or(&CachedValue::Null);
                $value
            }
            ItemKind::Null => Ok(None),
            // Both read an `Item_cache_…`.
            ItemKind::Subselect(ItemSubselect {
                kind: SubselectKind::SingleRow,
                ..
            })
            | ItemKind::CaseExpr { .. } => {
                let v = $cx.computed_value($id)?;
                let $kept = &v;
                $cached
            }
            ItemKind::Subselect(_) | ItemKind::Cond(_) => {
                let v = $cx.computed_value($id)?;
                let $v = &v;
                $value
            }
            ItemKind::Row(_) => Err($cx.thd.my_error(errors::ER_OPERAND_COLUMNS, &[1.into()])),
            ItemKind::TypeHolder(..) | ItemKind::Asterisk { .. } | ItemKind::DefaultValue(None) => {
                unreachable!("{} of an item without a value", $what)
            }
            kind @ (ItemKind::Field(_) | ItemKind::DefaultValue(Some(_)) | ItemKind::InsertValue(_)) => {
                match column($cx.tables, $cx.services, items, kind) {
                    Some(($field, $row)) => $column,
                    None => Ok(None),
                }
            }
            kind @ (ItemKind::SpLocal { .. } | ItemKind::TriggerField { .. }) => {
                let frame = SpFrame::of($cx.thd).expect("a stored program runs");
                let ($field, held) = frame.column(kind);
                let $row = &*held;
                match $field.is_null($row) {
                    true => Ok(None),
                    false => $column,
                }
            }
        }
    }};
}

/// `Item::val_…`
impl EvalContext<'_> {
    pub fn val_int(&mut self, id: ItemId) -> Val<i64> {
        by_class!(self, id, "val_int", f, me => f.imp.val_int(self, me, &f.args), v => v.to_int(self, me),
            v => v.cached_to_int(self, me), r => self.val_int(r),
            s, imp => imp.val_int(self, me, s), field, row => field.val_int(self.thd, row).map(Some))
    }

    pub fn val_real(&mut self, id: ItemId) -> Val<f64> {
        by_class!(self, id, "val_real", f, me => f.imp.val_real(self, me, &f.args), v => Ok(v.to_real(self, me)),
            v => Ok(v.cached_to_real(self, me)), r => self.val_real(r),
            s, imp => imp.val_real(self, me), field, row => field.val_real(self.thd, row).map(Some))
    }

    pub fn val_decimal(&mut self, id: ItemId) -> Val<MyDecimal> {
        by_class!(self, id, "val_decimal", f, me => f.imp.val_decimal(self, me, &f.args), v => Ok(v.to_decimal(self, me)),
            v => Ok(v.cached_to_decimal(self, me)), r => self.val_decimal(r),
            s, imp => imp.val_decimal(self, me), field, row => field.val_decimal(self.thd, row).map(Some))
    }

    /// Writes the value into `out`, with its character set.
    pub fn val_str(&mut self, id: ItemId, out: &mut SqlString) -> Val<()> {
        if let ItemKind::HexBin(s) = &self.items[id].kind {
            out.copy_from(s.as_bytes(), s.charset());
            return Ok(Some(()));
        }
        by_class!(self, id, "val_str", f, me => f.imp.val_str(self, me, &f.args, out), v => Ok(v.write(self, me, out)),
            v => Ok(v.cached_write(self, me, out)), r => self.val_str(r, out),
            s, imp => imp.val_str(self, me, out), field, row => field.val_str_into(self.thd, row, out).map(Some))
    }

    pub fn val_date(&mut self, id: ItemId, flags: u32) -> Val<DateVal> {
        if let ItemKind::Param(p) = &self.items[id].kind
            && let Some(CachedValue::Datetime(dt)) = &*p.value.borrow()
        {
            return Ok(Some(DateVal::strip_time(dt)));
        }
        by_class!(self, id, "val_date", f, me => f.imp.val_date(self, me, &f.args, flags), v => v.to_date(self, flags),
            v => v.to_date(self, flags), r => self.val_date(r, flags),
            s, imp => imp.val_date(self, me, flags), field, row => field.val_date(self.thd, row, flags))
    }

    pub fn val_datetime(&mut self, id: ItemId, flags: u32) -> Val<DatetimeVal> {
        // `Item_param::val_datetime`: the value as it was given, whatever `flags` forbid.
        if let ItemKind::Param(p) = &self.items[id].kind {
            match &*p.value.borrow() {
                Some(CachedValue::Date(d)) => return Ok(Some(d.to_datetime())),
                Some(CachedValue::Datetime(dt)) => return Ok(Some(*dt)),
                _ => {}
            }
        }
        by_class!(self, id, "val_datetime", f, me => f.imp.val_datetime(self, me, &f.args, flags),
            v => v.to_datetime(self, flags), v => v.to_datetime(self, flags), r => self.val_datetime(r, flags),
            s, imp => imp.val_datetime(self, me, flags), field, row => field.val_datetime(self.thd, row, flags))
    }

    pub fn val_time(&mut self, id: ItemId) -> Val<TimeVal> {
        by_class!(self, id, "val_time", f, me => f.imp.val_time(self, me, &f.args), v => v.to_time(self),
            v => v.to_time(self), r => self.val_time(r),
            s, imp => imp.val_time(self, me), field, row => field.val_time(self.thd, row))
    }

    /// `val_date_temporal`: a date and time as one number that orders as it does; the SQL mode decides which dates are none.
    pub fn val_date_temporal(&mut self, id: ItemId) -> Val<i64> {
        let items = self.items;
        match &items[id].kind {
            kind @ ItemKind::Field(_) if items[id].base.is_temporal() => {
                return Ok(column(self.tables, self.services, items, kind)
                    .map(|(field, row)| field.val_date_temporal(self.thd, row, false)));
            }
            // `Item_datetime_literal`, `Item_datetime_with_ref`: whatever dates the SQL mode allows.
            ItemKind::Literal(Literal {
                value: CachedValue::Datetime(dt),
                ..
            }) => return Ok(Some(TIME_to_longlong_datetime_packed(dt))),
            ItemKind::Ref(r) if !self.is_null_row(r) => {
                let value = self.val_date_temporal(items.ref_item(r));
                if let (RefKind::NullHelper(owner), Ok(None)) = (r.kind, &value) {
                    self.tell_null(owner);
                }
                return value;
            }
            // What is kept has been looked at when it was read.
            ItemKind::Cache(c) => {
                self.fill_cache(&items[id].base, c)?;
                if let Some(CachedValue::Datetime(dt)) = &*c.value.borrow() {
                    return Ok(Some(TIME_to_longlong_datetime_packed(dt)));
                }
            }
            _ => {}
        }
        if let ItemKind::Func(f) = &items[id].kind
            && matches!(f.imp.base(), Base::Date | Base::Datetime)
        {
            // `Item_date_func`, `Item_datetime_func`: any date.
            return Ok(self
                .val_datetime(id, 0)?
                .map(|dt| TIME_to_longlong_datetime_packed(&dt)));
        }
        let mode = self.thd.variables.sql_mode;
        let mut flags = 0;
        for (on, flag) in [
            (mode & session::MODE_INVALID_DATES == 0, TIME_NO_INVALID_DATES),
            (mode & session::MODE_NO_ZERO_IN_DATE != 0, TIME_NO_ZERO_IN_DATE),
            (mode & session::MODE_NO_ZERO_DATE != 0, TIME_NO_ZERO_DATE),
        ] {
            if on {
                flags |= flag;
            }
        }
        let dt = self.val_datetime(id, flags)?;
        Ok(dt.map(|dt| TIME_to_longlong_datetime_packed(&dt)))
    }

    /// `get_timeval`: the moment in seconds since 1970; one that does not exist is 0, with a bit in `warnings`.
    pub fn get_timeval(&mut self, id: ItemId, warnings: &mut i32) -> Val<MyTimeval> {
        let items = self.items;
        if let kind @ ItemKind::Field(_) = &items[id].kind {
            return Ok(match column(self.tables, self.services, items, kind) {
                Some((field, row)) => Some(field.get_timestamp(self.thd, row, warnings)?.unwrap_or_default()),
                None => None,
            });
        }
        let Some(dt) = self.val_datetime(id, 0)? else {
            // What is no date is the moment 0.
            return Ok((!self.is_null(id)?).then(MyTimeval::default));
        };
        let tz = self.thd.time_zone();
        let tm = mysys::sql_time::datetime_to_timeval(&dt, &tz, warnings);
        Ok(Some(tm.unwrap_or_default()))
    }

    /// An `Item_view_ref` whose row an outer join has filled up with NULL (`has_null_row`).
    pub(crate) fn is_null_row(&self, r: &ItemRef) -> bool {
        matches!(r.kind, RefKind::View { first_inner_table: Some(table), .. } if self.tables[table].null_row)
    }

    fn tell_null(&self, owner: ItemId) {
        if let ItemKind::Subselect(s) = &self.items[owner].kind {
            s.was_null.set(true);
        }
    }

    /// `cache_value`
    pub fn fill_cache(&mut self, me: &ItemBase, c: &ItemCache) -> Result<(), Reported> {
        if c.value.borrow().is_none() {
            let v = self.value_to_cache(c.example, me)?;
            *c.value.borrow_mut() = Some(v);
        }
        Ok(())
    }

    /// The value as the cache of this type keeps it.
    pub fn value_to_cache(&mut self, id: ItemId, cache: &ItemBase) -> Result<CachedValue, Reported> {
        self.val_as(id, cache.data_type, cache.result_type())
    }

    /// `Item_cond_and::val_int`, `Item_cond_or::val_int`: the first operand that decides ends it.
    fn cond(&mut self, c: &ItemCond) -> Val<bool> {
        let mut null = false;
        for &arg in &c.list {
            match self.val_bool(arg)? {
                Some(v) if v != c.is_and => return Ok(Some(v)),
                Some(_) => {}
                None if c.is_and && c.ignore_unknown() => return Ok(Some(false)),
                None => null = true,
            }
        }
        Ok((!null).then_some(c.is_and))
    }

    /// `bring_value`: runs a subquery that is compared as a row, so that its columns (`Items::element_index`) have their values.
    pub fn bring_value(&mut self, id: ItemId) -> Result<(), Reported> {
        let items = self.items;
        let id = items.real_item(id);
        if let ItemKind::Subselect(s) = &items[id].kind
            && !s.assigned.get()
        {
            let services = self.services;
            services.exec_subquery(self, s.query, id)?;
        }
        Ok(())
    }

    /// The value of a class that computes it as a whole: a subquery, the value of a CASE.
    fn computed_value(&mut self, id: ItemId) -> Result<CachedValue, Reported> {
        let items = self.items;
        match &items[id].kind {
            ItemKind::Cond(c) => Ok(self.cond(c)?.map_or(CachedValue::Null, |v| CachedValue::Int(v as i64))),
            ItemKind::Subselect(s) => {
                let services = self.services;
                let found = s.assigned.get() || services.exec_subquery(self, s.query, id)?;
                Ok(match s.kind {
                    SubselectKind::SingleRow if !found => CachedValue::Null,
                    _ => s.row.borrow().first().cloned().unwrap_or(CachedValue::Null),
                })
            }
            ItemKind::CaseExpr { id } => {
                let frame = SpFrame::of(self.thd).expect("a stored program runs");
                let held = frame.case_exprs.borrow();
                Ok(held[*id as usize]
                    .as_ref()
                    .map_or(CachedValue::Null, |(_, value)| value.clone()))
            }
            _ => unreachable!("the caller looked"),
        }
    }

    pub fn val_bool(&mut self, id: ItemId) -> Val<bool> {
        let items = self.items;
        let item = &items[id];
        match &item.kind {
            ItemKind::Func(f) => return f.imp.val_bool(self, &item.base, &f.args),
            ItemKind::Cond(c) => return self.cond(c),
            _ => {}
        }
        match item.result_type() {
            ItemResult::Int => Ok(self.val_int(id)?.map(|v| v != 0)),
            ItemResult::Decimal => Ok(self.val_decimal(id)?.map(|v| !v.is_zero())),
            _ => Ok(self.val_real(id)?.map(|v| v != 0.0)),
        }
    }

    /// `is_null`
    pub fn is_null(&mut self, id: ItemId) -> Result<bool, Reported> {
        let items = self.items;
        match &items[id].kind {
            ItemKind::Null => Ok(true),
            ItemKind::Literal(l) => Ok(matches!(l.value, CachedValue::Null)),
            ItemKind::HexBin(_) => Ok(false),
            ItemKind::Ref(r) if matches!(r.kind, RefKind::Direct | RefKind::Aggregate) => {
                self.is_null(items.ref_item(r))
            }
            ItemKind::Row(_) => Ok(false),
            kind @ ItemKind::Field(_) => Ok(column(self.tables, self.services, items, kind).is_none()),
            kind @ (ItemKind::SpLocal { .. } | ItemKind::TriggerField { .. }) => {
                let frame = SpFrame::of(self.thd).expect("a stored program runs");
                let (field, row) = frame.column(kind);
                Ok(field.is_null(&row))
            }
            _ => Ok(matches!(self.val_native(id)?, CachedValue::Null)),
        }
    }

    /// `Item::evaluate`: the value in the type of the item, a BIT as a number (`Item_cache_bit`).
    pub fn val_native(&mut self, id: ItemId) -> Result<CachedValue, Reported> {
        let item = &self.items[id];
        self.val_as(id, item.base.data_type, item.result_type())
    }

    /// The value in a type of the caller's choice.
    fn val_as(&mut self, id: ItemId, data_type: FieldType, result_type: ItemResult) -> Result<CachedValue, Reported> {
        let v = match data_type {
            FieldType::Date | FieldType::Newdate => self.val_date(id, 0)?.map(CachedValue::Date),
            FieldType::Time => self.val_time(id)?.map(CachedValue::Time),
            FieldType::Datetime | FieldType::Timestamp => self.val_datetime(id, 0)?.map(CachedValue::Datetime),
            FieldType::Bit => self.val_int(id)?.map(CachedValue::Int),
            FieldType::Json => {
                let mut buf = Buf::new();
                let value = self.val_json(id, &mut buf)?;
                match value {
                    Some(JsonWrapper::Shared(dom)) => Some(CachedValue::Json(dom)),
                    Some(value) => Some(CachedValue::Json(Arc::new(self.into_dom(value)?))),
                    None => None,
                }
            }
            _ => match result_type {
                ItemResult::Int => self.val_int(id)?.map(CachedValue::Int),
                ItemResult::Real => self.val_real(id)?.map(CachedValue::Real),
                ItemResult::Decimal => self.val_decimal(id)?.map(CachedValue::Decimal),
                ItemResult::String => self.val_native_string(id)?,
                ItemResult::Row => unreachable!("a row has no value"),
            },
        };
        Ok(v.unwrap_or(CachedValue::Null))
    }

    /// `val_json`. `buf` takes the bytes of a column, so that the row can go on.
    pub fn val_json<'b>(&mut self, id: ItemId, buf: &'b mut SqlString) -> Val<JsonWrapper<'b>> {
        let items = self.items;
        let Item { base, kind } = &items[id];
        let kept = match kind {
            ItemKind::Func(f) => return f.imp.val_json(self, base, &f.args, buf),
            ItemKind::Ref(r) if self.is_null_row(r) => return Ok(None),
            ItemKind::Ref(r) => return self.val_json(items.ref_item(r), buf),
            ItemKind::NameConst { value: r, .. } | ItemKind::ValuesColumn(r) => return self.val_json(*r, buf),
            ItemKind::Null => return Ok(None),
            ItemKind::Field(_) | ItemKind::DefaultValue(Some(_)) | ItemKind::InsertValue(_) => {
                let Some((field, row)) = column(self.tables, self.services, items, kind) else {
                    return Ok(None);
                };
                field.val_json(self.thd, row)?;
                buf.copy_from(field.blob_data(row), my_charset_bin);
                return Ok(Some(json::parse_binary(buf.as_bytes()).into()));
            }
            ItemKind::SpLocal { .. } | ItemKind::TriggerField { .. } => {
                let frame = SpFrame::of(self.thd).expect("a stored program runs");
                let (field, row) = frame.column(kind);
                if field.is_null(&row) {
                    return Ok(None);
                }
                field.val_json(self.thd, &row)?;
                buf.copy_from(field.blob_data(&row), my_charset_bin);
                return Ok(Some(json::parse_binary(buf.as_bytes()).into()));
            }
            ItemKind::Cache(c) => {
                self.fill_cache(base, c)?;
                c.value.borrow().clone().expect("the cache was filled")
            }
            ItemKind::Param(p) => {
                return Ok(self
                    .sql_scalar_to_json(id, "cast_as_json", p.json_as_scalar)?
                    .map(JsonWrapper::Owned));
            }
            ItemKind::Sum(s) => {
                let held = s.held.borrow();
                match &*held {
                    Some(held) => held.value(self, base)?,
                    None => s.imp.value(self, base)?,
                }
            }
            ItemKind::Literal(l) => l.value.clone(),
            _ => self.computed_value(id)?,
        };
        Ok(match kept {
            CachedValue::Json(dom) => Some(JsonWrapper::Shared(dom)),
            CachedValue::Null => None,
            _ => unreachable!("an item of type JSON keeps JSON"),
        })
    }

    fn val_native_string(&mut self, id: ItemId) -> Val<CachedValue> {
        let mut s = SqlString::default();
        Ok(self.val_str(id, &mut s)?.map(|()| CachedValue::String(s)))
    }
}
