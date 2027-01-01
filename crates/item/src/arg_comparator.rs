// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_cmpfunc.cc (Arg_comparator, cmp_item), sql/item_cmpfunc.h.

//! Comparing two items: `ArgComparator` chooses once in which type, `CmpItem` compares one value with many.

use crate::*;
use handler::{FieldType, ItemResult};
use mysys::my_decimal::my_decimal_cmp;
use mysys::my_time::*;
use session::sql_time::*;
use session::{Reported, Severity};
use std::cmp::Ordering;
use strings::CharsetInfo;

/// `get_value_a_func`: how an operand of a comparison of datetimes becomes a number.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Moment {
    Datetime,
    Year,
}

#[derive(Clone, Debug)]
enum Compare {
    String(&'static CharsetInfo),
    Int,
    Decimal,
    Real,
    /// `compare_real_fixed`: numbers of known decimals are equal when they differ by less than this.
    RealFixed(f64),
    Time,
    Date,
    Datetime(Moment, Moment),
    /// `compare_json`
    Json,
    Row(Vec<ArgComparator>),
}

/// `Arg_comparator`. An operand is the argument of the function, which may be replaced later, unless a kept form of it is used.
#[derive(Clone, Debug)]
pub struct ArgComparator {
    how: Compare,
    left: Option<ItemId>,
    right: Option<ItemId>,
}

fn is_temporal_with_date(b: &ItemBase) -> bool {
    b.data_type.is_temporal_with_date()
}

/// `can_compare_as_dates`
fn can_compare_as_dates(a: &Item, b: &Item) -> bool {
    let string = |i: &Item| i.result_type() == ItemResult::String;
    is_temporal_with_date(&a.base) && (string(b) || is_temporal_with_date(&b.base))
        || string(a) && is_temporal_with_date(&b.base)
}

/// What a comparison of two types casts its operands to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CastTo {
    Double,
    Datetime,
    Date,
    Time,
}

impl ArgComparator {
    /// `inject_cast_nodes`: what each operand is to be cast to.
    pub(crate) fn casts(&self, cx: &ResolveContext, left: ItemId, right: ItemId) -> [Option<CastTo>; 2] {
        let sides = [left, right].map(|id| &cx.items[cx.items.real_item(id)]);
        let varies = |item: &Item| {
            !item.base.const_for_execution()
                && matches!(item.kind, ItemKind::Field(_) | ItemKind::Func(_) | ItemKind::Sum(_))
        };
        if !sides.iter().all(|s| varies(s)) {
            return [None; 2];
        }
        let types = sides.map(|s| s.base.data_type);
        match self.how {
            Compare::Real | Compare::RealFixed(_) => {
                let results = sides.map(Item::result_type);
                let is_number = |r| matches!(r, ItemResult::Int | ItemResult::Real | ItemResult::Decimal);
                let mixed = results.contains(&ItemResult::String) && results.into_iter().any(is_number);
                if !mixed || types.contains(&FieldType::Year) && types.contains(&FieldType::Time) {
                    return [None; 2];
                }
                results.map(|r| (r != ItemResult::Real).then_some(CastTo::Double))
            }
            Compare::Datetime(..) | Compare::Date if types[0] != types[1] && !types.contains(&FieldType::Year) => {
                let is_datetime = types.map(|t| matches!(t, FieldType::Datetime | FieldType::Timestamp));
                let is_date = types.map(|t| t.is_temporal_with_date());
                let is_time = types.map(|t| t == FieldType::Time);
                let other = |known: bool, to| if known { [None, Some(to)] } else { [Some(to), None] };
                match (is_datetime, is_date) {
                    ([true, true], _) => [None; 2],
                    ([a, b], _) if a || b => other(a, CastTo::Datetime),
                    (_, [true, _]) if is_time[1] => [Some(CastTo::Datetime); 2],
                    (_, [_, true]) if is_time[0] => [Some(CastTo::Datetime); 2],
                    (_, [a, b]) if a || b => other(a, CastTo::Date),
                    _ => other(is_time[0], CastTo::Time),
                }
            }
            _ => [None; 2],
        }
    }

    /// `can_use_as_hash_key`: equal operands have the same key, others another one.
    pub fn is_hashable(&self) -> bool {
        !matches!(self.how, Compare::Row(_) | Compare::RealFixed(_) | Compare::Json)
            && self.left.is_none()
            && self.right.is_none()
    }

    /// `append_join_key_for_hash_join`: the left or the right operand as bytes that are the same for equal values only.
    pub fn append_join_key(
        &self,
        cx: &mut EvalContext,
        (left, right): (ItemId, ItemId),
        of_left: bool,
        out: &mut Vec<u8>,
    ) -> Val<()> {
        let (item, other) = if of_left { (left, right) } else { (right, left) };
        let number = match &self.how {
            Compare::String(cs) => {
                let mut text = Buf::new();
                if cx.eval_string_arg(cs, item, &mut text)?.is_none() {
                    return Ok(None);
                }
                let mut bytes = text.as_bytes();
                if cs.pad_attribute == strings::Pad::PadSpace {
                    bytes = &bytes[..cs.lengthsp(bytes)];
                }
                let start = out.len() + 4;
                out.resize(start + cs.strnxfrmlen(bytes.len().max(1) * cs.mbmaxlen as usize), 0);
                let length = cs.strnxfrm(&mut out[start..], bytes.len() as u32, bytes, 0);
                out.truncate(start + length);
                out[start - 4..start].copy_from_slice(&(length as u32).to_le_bytes());
                return Ok(Some(()));
            }
            Compare::Int => cx.val_int(item)?,
            Compare::Decimal => {
                let Some(value) = cx.val_decimal(item)? else {
                    return Ok(None);
                };
                // Without the zeros at its end, which make no difference.
                let mut text = Buf::new();
                cx.decimal_to_string(&value, 30, my_charset_bin, &mut text);
                out.extend(text.as_bytes());
                out.push(0);
                return Ok(Some(()));
            }
            Compare::Real => cx.val_real(item)?.map(|v| (v + 0.0).to_bits() as i64),
            Compare::Time => cx.val_time(item)?.map(|v| v.for_comparison()),
            Compare::Date => cx.val_date(item, 0)?.map(|v| v.for_comparison().into()),
            Compare::Datetime(of_l, of_r) => {
                let how = if of_left { *of_l } else { *of_r };
                moment(cx, how, item, other)?
            }
            Compare::RealFixed(_) | Compare::Row(_) | Compare::Json => unreachable!("asked by is_hashable"),
        };
        Ok(number.map(|n| out.extend(n.to_le_bytes())))
    }

    /// `set_cmp_func`: `name` and `null_safe` are of the function that compares. Constant operands may be converted.
    pub fn new(
        cx: &mut ResolveContext,
        name: &str,
        left: &mut ItemId,
        right: &mut ItemId,
    ) -> Result<ArgComparator, Reported> {
        let compare_type = item_cmp_type(cx.result_type(*left), cx.result_type(*right));
        ArgComparator::with_type(cx, name, left, right, compare_type)
    }

    pub fn with_type(
        cx: &mut ResolveContext,
        name: &str,
        left: &mut ItemId,
        right: &mut ItemId,
        mut compare_type: ItemResult,
    ) -> Result<ArgComparator, Reported> {
        let done = |how| {
            Ok(ArgComparator {
                how,
                left: None,
                right: None,
            })
        };
        if compare_type == ItemResult::Row {
            return done(Compare::Row(ArgComparator::columns(cx, name, *left, *right)?));
        }
        let (a, b) = (&cx.items[*left], &cx.items[*right]);
        let types = (a.base.data_type, b.base.data_type);
        if types.0 == FieldType::Json || types.1 == FieldType::Json {
            return done(Compare::Json);
        }
        if types == (FieldType::Time, FieldType::Time) {
            return done(Compare::Time);
        }
        if types == (FieldType::Date, FieldType::Date) {
            return done(Compare::Date);
        }
        if can_compare_as_dates(a, b) {
            let (left, right) = if !is_temporal_with_date(&a.base) {
                (get_date_from_const(cx, *right, *left)?, None)
            } else if !is_temporal_with_date(&b.base) {
                (None, get_date_from_const(cx, *left, *right)?)
            } else {
                (None, None)
            };
            return Ok(ArgComparator {
                how: Compare::Datetime(Moment::Datetime, Moment::Datetime),
                left,
                right,
            });
        }
        let results = (a.result_type(), b.result_type());
        if compare_type == ItemResult::String {
            let mut coll = a.base.collation;
            if coll.aggregate(&b.base.collation, MY_COLL_FOR_COMPARISON) {
                cx.convert_const_strings(&coll, std::slice::from_mut(left))?;
                cx.convert_const_strings(&coll, std::slice::from_mut(right))?;
            }
        } else if let Some(how) = year_comparison(a, b) {
            return done(how);
        } else if compare_type == ItemResult::Real {
            let exact = |x: &Item, y: &Item| {
                let types = (x.result_type(), y.result_type());
                types == (ItemResult::Decimal, ItemResult::String) && !x.base.const_item() && y.base.const_item()
            };
            if exact(a, b) || exact(b, a) {
                compare_type = ItemResult::Decimal;
            }
        }
        debug_assert!(results.0 != ItemResult::Row && results.1 != ItemResult::Row);
        // `cache_converted_constant`: a constant is converted once.
        let mut kept = |id: ItemId| {
            let item = &cx.items[id];
            let convert =
                !cx.view_context_analysis && item.base.const_for_execution() && compare_type != item.result_type();
            convert.then(|| cx.items.new_cache_as(id, compare_type))
        };
        let (kept_left, kept_right) = (kept(*left), kept(*right));
        let (l, r) = (kept_left.unwrap_or(*left), kept_right.unwrap_or(*right));
        let how = match compare_type {
            ItemResult::String => {
                let (x, y) = (cx.base(l).collation, cx.base(r).collation);
                let mut coll = x;
                if !coll.aggregate(&y, MY_COLL_FOR_COMPARISON) || coll.derivation == Derivation::None {
                    let args = [
                        x.collation.m_coll_name.into(),
                        derivation_name(x.derivation).into(),
                        y.collation.m_coll_name.into(),
                        derivation_name(y.derivation).into(),
                        name.into(),
                    ];
                    return Err(cx.thd.my_error(errors::ER_CANT_AGGREGATE_2COLLATIONS, &args));
                }
                for id in [l, r] {
                    if cx.base(id).collation.collation != coll.collation {
                        cx.items.disable_constant_propagation(id);
                    }
                }
                Compare::String(coll.collation)
            }
            ItemResult::Int => Compare::Int,
            ItemResult::Decimal => Compare::Decimal,
            _ => match cx.base(l).decimals.max(cx.base(r).decimals) {
                DECIMAL_NOT_SPECIFIED.. => Compare::Real,
                decimals => Compare::RealFixed(5.0 / 10f64.powi(decimals as i32 + 1)),
            },
        };
        Ok(ArgComparator {
            how,
            left: kept_left,
            right: kept_right,
        })
    }

    fn columns(
        cx: &mut ResolveContext,
        name: &str,
        left: ItemId,
        right: ItemId,
    ) -> Result<Vec<ArgComparator>, Reported> {
        let n = cx.items.cols(left);
        cx.check_cols(right, n)?;
        let mut columns = Vec::with_capacity(n as usize);
        for i in 0..n as usize {
            let (mut l, mut r) = (cx.items.element_index(left, i), cx.items.element_index(right, i));
            let cols = cx.items.cols(l);
            cx.check_cols(r, cols)?;
            columns.push(ArgComparator::new(cx, name, &mut l, &mut r)?);
            for (row, new) in [(left, l), (right, r)] {
                if matches!(cx.items[row].kind, ItemKind::Row(_)) {
                    cx.items.set_child(row, i, new);
                }
            }
        }
        Ok(columns)
    }

    /// `set_datetime_cmp_func`
    pub fn datetimes() -> ArgComparator {
        ArgComparator {
            how: Compare::Datetime(Moment::Datetime, Moment::Datetime),
            left: None,
            right: None,
        }
    }

    /// `cmp_collation`
    pub fn collation(&self) -> &'static CharsetInfo {
        match self.how {
            Compare::String(cs) => cs,
            Compare::Datetime(..) => my_charset_numeric,
            _ => my_charset_bin,
        }
    }

    /// `*left`, `*right`: the operands, or what is kept of them.
    pub fn operands(&self, left: ItemId, right: ItemId) -> (ItemId, ItemId) {
        (self.left.unwrap_or(left), self.right.unwrap_or(right))
    }

    /// `compare`: `None` when it is unknown. The right operand is not evaluated when the left one is NULL. `owner` decides what a NULL in a row means.
    pub fn compare(
        &self,
        cx: &mut EvalContext,
        owner: Functype,
        ignore_unknown: bool,
        left: ItemId,
        right: ItemId,
    ) -> Val<Ordering> {
        let (left, right) = self.operands(left, right);
        macro_rules! both {
            ($get:expr) => {{
                let get = $get;
                let Some(a) = get(cx, left)? else {
                    return Ok(None);
                };
                let Some(b) = get(cx, right)? else {
                    return Ok(None);
                };
                (a, b)
            }};
        }
        Ok(Some(match &self.how {
            Compare::String(cs) => {
                let (mut a, mut b) = (Buf::new(), Buf::new());
                if cx.eval_string_arg(cs, left, &mut a)?.is_none() || cx.eval_string_arg(cs, right, &mut b)?.is_none() {
                    return Ok(None);
                }
                strings::sortcmp(&a, &b, cs).cmp(&0)
            }
            Compare::Int => {
                let (a, b) = both!(|cx: &mut EvalContext, id| cx.val_int(id));
                match (cx.items[left].base.unsigned_flag, cx.items[right].base.unsigned_flag) {
                    (false, false) => a.cmp(&b),
                    (true, true) => (a as u64).cmp(&(b as u64)),
                    (false, true) => (a as i128).cmp(&(b as u64 as i128)),
                    (true, false) => (a as u64 as i128).cmp(&(b as i128)),
                }
            }
            Compare::Decimal => {
                let (a, b) = both!(|cx: &mut EvalContext, id| cx.val_decimal(id));
                my_decimal_cmp(&a, &b)
            }
            Compare::Real => {
                let (a, b) = both!(|cx: &mut EvalContext, id| cx.val_real(id));
                // MySQL answers 1 for what does not compare, as a NaN.
                a.partial_cmp(&b).unwrap_or(Ordering::Greater)
            }
            Compare::RealFixed(precision) => {
                let (a, b) = both!(|cx: &mut EvalContext, id| cx.val_real(id));
                if a == b || (a - b).abs() < *precision {
                    Ordering::Equal
                } else if a < b {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            Compare::Time => {
                let (a, b) = both!(|cx: &mut EvalContext, id| cx.val_time(id));
                a.for_comparison().cmp(&b.for_comparison())
            }
            Compare::Date => {
                let (a, b) = both!(|cx: &mut EvalContext, id| cx.val_date(id, 0));
                a.for_comparison().cmp(&b.for_comparison())
            }
            Compare::Datetime(of_left, of_right) => {
                let Some(a) = moment(cx, *of_left, left, right)? else {
                    return Ok(None);
                };
                let Some(b) = moment(cx, *of_right, right, left)? else {
                    return Ok(None);
                };
                a.cmp(&b)
            }
            Compare::Json => {
                let (mut a, mut b) = (Buf::new(), Buf::new());
                let Some(a) = cx.json_atom(left, "<=", &mut a)? else {
                    return Ok(None);
                };
                let Some(b) = cx.json_atom(right, "<=", &mut b)? else {
                    return Ok(None);
                };
                a.get().compare(b.get(), None)
            }
            Compare::Row(columns) => return compare_row(cx, columns, owner, ignore_unknown, left, right),
        }))
    }
}

/// `compare_row`
fn compare_row(
    cx: &mut EvalContext,
    columns: &[ArgComparator],
    owner: Functype,
    ignore_unknown: bool,
    left: ItemId,
    right: ItemId,
) -> Val<Ordering> {
    cx.bring_value(left)?;
    cx.bring_value(right)?;
    let mut was_null = false;
    for (i, column) in columns.iter().enumerate() {
        let (a, b) = (cx.items.element_index(left, i), cx.items.element_index(right, i));
        match column.compare(cx, owner, ignore_unknown, a, b)? {
            Some(Ordering::Equal) => {}
            Some(unequal) => return Ok(Some(unequal)),
            None => match owner {
                Functype::Equal => {
                    let (a, b) = column.operands(a, b);
                    if !cx.compare_null_values(a, b)? {
                        return Ok(Some(Ordering::Greater));
                    }
                }
                Functype::Lt | Functype::Le | Functype::Gt | Functype::Ge => return Ok(None),
                Functype::Eq if ignore_unknown => return Ok(None),
                _ => was_null = true,
            },
        }
    }
    Ok((!was_null).then_some(Ordering::Equal))
}

/// `try_year_cmp_func`: a year with a year or a date.
fn year_comparison(a: &Item, b: &Item) -> Option<Compare> {
    let year = |i: &Item| i.base.data_type == FieldType::Year;
    Some(match (year(a), year(b)) {
        (true, true) => Compare::Datetime(Moment::Year, Moment::Year),
        (true, false) if is_temporal_with_date(&b.base) => Compare::Datetime(Moment::Year, Moment::Datetime),
        (false, true) if is_temporal_with_date(&a.base) => Compare::Datetime(Moment::Datetime, Moment::Year),
        _ => return None,
    })
}

/// `get_date_from_const`: a constant string that is compared with a date, as a datetime. One that is no date is an error.
fn get_date_from_const(cx: &mut ResolveContext, date: ItemId, string: ItemId) -> Result<Option<ItemId>, Reported> {
    if !cx.may_evaluate_const(string) {
        return Ok(None);
    }
    let packed = if cx.base(string).data_type == FieldType::Time {
        cx.eval().val_date_temporal(string)?
    } else {
        let mut text = SqlString::default();
        if cx.eval().val_str(string, &mut text)?.is_none() {
            return Ok(None);
        }
        let to = cx.base(date).data_type;
        let name = cx.items[date].base.item_name.name.as_deref();
        let value = get_date_from_str(cx.thd, &text, to, name)?;
        if value.is_none() {
            let type_name = match to {
                FieldType::Date => "DATE",
                FieldType::Datetime => "DATETIME",
                _ => "TIMESTAMP",
            };
            let shown = ErrConvString::from_bytes(text.as_bytes(), text.charset());
            let args = [type_name.into(), shown.as_bytes().into()];
            return Err(cx.thd.my_error(errors::ER_WRONG_VALUE, &args));
        }
        value
    };
    let Some(packed) = packed else {
        return Ok(None);
    };
    let cache = cx.items.new_cache(string);
    let base = &mut cx.items[cache].base;
    base.data_type = FieldType::Datetime;
    base.decimals = crate::DATETIME_MAX_DECIMALS;
    base.used_tables = 1;
    if let ItemKind::Cache(c) = &cx.items[cache].kind {
        let dt = TIME_from_longlong_datetime_packed(packed);
        *c.value.borrow_mut() = Some(CachedValue::Datetime(dt));
    }
    Ok(Some(cache))
}

/// `get_date_from_str`: `None` when the string is no date, after a warning that names the item it is compared with.
pub(crate) fn get_date_from_str(
    thd: &mut session::Thd,
    text: &SqlString,
    data_type: FieldType,
    name: Option<&[u8]>,
) -> Val<i64> {
    let mut dt = MysqlTime::ZERO_DATETIME;
    let mut status = MysqlTimeStatus::default();
    let failed = session::sql_time::str_to_datetime(
        text.as_bytes(),
        text.charset(),
        &mut dt,
        datetime_conversion_flags(thd),
        &mut status,
    );
    propagate_datetime_overflow(thd, &mut status.warnings);
    let good = !failed
        && matches!(
            dt.time_type,
            TimestampType::Datetime | TimestampType::DatetimeTz | TimestampType::Date
        );
    if good {
        check_deprecated_datetime_format(thd, text.charset(), &mut status);
    } else {
        status.warnings = MYSQL_TIME_WARN_TRUNCATED;
    }
    if status.warnings > 0 {
        let time_type = if data_type == FieldType::Date {
            TimestampType::Date
        } else {
            TimestampType::Datetime
        };
        let shown = ErrConvString::from_bytes(text.as_bytes(), text.charset());
        make_truncated_value_warning(thd, Severity::Warning, &shown, time_type, name)?;
    }
    Ok(good.then(|| TIME_to_longlong_datetime_packed(&dt)))
}

fn moment(cx: &mut EvalContext, how: Moment, id: ItemId, other: ItemId) -> Val<i64> {
    match how {
        Moment::Datetime => cx.get_datetime_value(id, other),
        Moment::Year => Ok(cx.val_int(id)?.map(year_to_longlong_datetime_packed)),
    }
}

impl EvalContext<'_> {
    /// `get_datetime_value`: the item as a datetime in a comparison with `warn_item`, whose name and type stand in the warning.
    pub fn get_datetime_value(&mut self, id: ItemId, warn_item: ItemId) -> Val<i64> {
        let item = &self.items[id];
        if item.base.is_temporal() && item.base.data_type != FieldType::Year {
            return self.val_date_temporal(id);
        }
        if item.result_type() == ItemResult::String {
            let mut text = Buf::new();
            if self.val_str(id, &mut text)?.is_none() {
                return Ok(None);
            }
            let warn = &self.items[warn_item].base;
            let packed = get_date_from_str(self.thd, &text, warn.data_type, warn.item_name.name.as_deref())?;
            return Ok(Some(packed.unwrap_or(0)));
        }
        let packed = self
            .val_datetime(id, 0)?
            .map(|dt| TIME_to_longlong_datetime_packed(&dt));
        self.zero_if_not_null(id, packed)
    }

    /// A value that could not be converted counts as 0; only an item that is NULL is unknown.
    pub(crate) fn zero_if_not_null<T: Default>(&mut self, id: ItemId, value: Option<T>) -> Val<T> {
        if value.is_none() && !self.is_null(id)? {
            return Ok(Some(T::default()));
        }
        Ok(value)
    }

    /// `get_time_internal`
    fn get_time_value(&mut self, id: ItemId) -> Val<i64> {
        let time = if matches!(self.items[id].base.data_type, FieldType::Time | FieldType::Null) {
            self.val_time(id)?
        } else {
            let mut text = Buf::new();
            if self.val_str(id, &mut text)?.is_none() {
                return Ok(None);
            }
            str_to_time_with_warn(self.thd, &text)?
        };
        Ok(time.map(|t| t.for_comparison()))
    }

    /// `compare_null_values`: whether both are NULL, column by column in a row; `false` when none is.
    pub fn compare_null_values(&mut self, a: ItemId, b: ItemId) -> Result<bool, Reported> {
        Ok(self.compare_pair_for_nulls(a, b)?.unwrap_or(false))
    }

    /// `None`: no NULL on either side.
    fn compare_pair_for_nulls(&mut self, a: ItemId, b: ItemId) -> Val<bool> {
        if self.items[a].result_type() == ItemResult::Row {
            let mut found = None;
            for i in 0..self.items.cols(a) as usize {
                let (x, y) = (self.items.element_index(a, i), self.items.element_index(b, i));
                match self.compare_pair_for_nulls(x, y)? {
                    Some(false) => return Ok(Some(false)),
                    Some(true) => found = Some(true),
                    None => {}
                }
            }
            return Ok(found);
        }
        let null = |cx: &mut Self, id: ItemId| Ok(cx.items[id].base.nullable && cx.is_null(id)?);
        let (a, b) = (null(self, a)?, null(self, b)?);
        Ok((a || b).then_some(a == b))
    }
}

/// `cmp_item`: how one value is compared with the elements of a list.
#[derive(Clone, Debug)]
pub enum CmpItem {
    String(&'static CharsetInfo),
    Int,
    Real,
    Decimal,
    /// `cmp_item_datetime`, with its `warn_item`.
    Datetime(ItemId),
    Time,
    Json,
    Row(Vec<CmpItem>),
}

/// The value it compares with (`store_value`).
pub enum Stored {
    Null,
    String(SqlString),
    Int(i64),
    Real(f64),
    Decimal(Box<MyDecimal>),
    Json(json::JsonWrapper<'static>),
    Row(Vec<Stored>),
}

impl CmpItem {
    /// `new_comparator`
    pub fn new(cx: &ResolveContext, result_type: ItemResult, item: ItemId, cs: &'static CharsetInfo) -> CmpItem {
        match result_type {
            ItemResult::String if cx.base(item).is_temporal() => CmpItem::temporal(cx, item),
            ItemResult::String => CmpItem::String(cs),
            ItemResult::Int => CmpItem::Int,
            ItemResult::Real => CmpItem::Real,
            ItemResult::Decimal => CmpItem::Decimal,
            ItemResult::Row => {
                let columns = (0..cx.items.cols(item) as usize).map(|i| cx.items.element_index(item, i));
                let one = |c| CmpItem::new(cx, cx.result_type(c), c, cx.base(c).collation.collation);
                CmpItem::Row(columns.map(one).collect())
            }
        }
    }

    pub fn temporal(cx: &ResolveContext, warn_item: ItemId) -> CmpItem {
        if is_temporal_with_date(cx.base(warn_item)) {
            CmpItem::Datetime(warn_item)
        } else {
            CmpItem::Time
        }
    }

    /// `store_value`
    pub fn store(&self, cx: &mut EvalContext, id: ItemId) -> Result<Stored, Reported> {
        Ok(match self {
            CmpItem::String(cs) => {
                let mut s = SqlString::default();
                match cx.eval_string_arg(cs, id, &mut s)? {
                    Some(()) => Stored::String(s),
                    None => Stored::Null,
                }
            }
            CmpItem::Int => cx.val_int(id)?.map_or(Stored::Null, Stored::Int),
            CmpItem::Real => cx.val_real(id)?.map_or(Stored::Null, Stored::Real),
            CmpItem::Decimal => cx
                .val_decimal(id)?
                .map_or(Stored::Null, |d| Stored::Decimal(Box::new(d))),
            CmpItem::Datetime(warn) => cx.get_datetime_value(id, *warn)?.map_or(Stored::Null, Stored::Int),
            CmpItem::Time => match cx.get_time_value(id)? {
                Some(v) => Stored::Int(v),
                // What is no time is equal to none; only NULL is unknown.
                None if !cx.is_null(id)? => Stored::Int(-1),
                None => Stored::Null,
            },
            CmpItem::Json => {
                let mut buf = Buf::new();
                match cx.json_atom(id, "IN", &mut buf)? {
                    Some(v) => Stored::Json(v.into_owned().expect("it was looked at when it was read")),
                    None => Stored::Null,
                }
            }
            CmpItem::Row(columns) => {
                cx.bring_value(id)?;
                let mut row = Vec::with_capacity(columns.len());
                for (i, c) in columns.iter().enumerate() {
                    row.push(c.store(cx, cx.items.element_index(id, i))?);
                }
                Stored::Row(row)
            }
        })
    }

    /// `cmp`: whether the item is equal to the stored value; `None` when that is unknown.
    pub fn eq(&self, cx: &mut EvalContext, stored: &Stored, id: ItemId) -> Val<bool> {
        if let (CmpItem::Row(columns), Stored::Row(row)) = (self, stored) {
            if cx.items.cols(id) as usize != columns.len() {
                return Err(cx
                    .thd
                    .my_error(errors::ER_OPERAND_COLUMNS, &[(columns.len() as u32).into()]));
            }
            cx.bring_value(id)?;
            let mut unknown = false;
            for (i, (c, v)) in columns.iter().zip(row).enumerate() {
                match c.eq(cx, v, cx.items.element_index(id, i))? {
                    Some(true) => {}
                    Some(false) => return Ok(Some(false)),
                    None => unknown = true,
                }
            }
            return Ok((!unknown).then_some(true));
        }
        // The value of the list is evaluated although the stored one is NULL, but for a string.
        if let (CmpItem::String(_), Stored::Null) = (self, stored) {
            return Ok(None);
        }
        let other = self.store(cx, id)?;
        Ok(Some(match (stored, &other) {
            (Stored::Null, _) | (_, Stored::Null) => return Ok(None),
            (Stored::String(a), Stored::String(b)) => {
                let CmpItem::String(cs) = self else {
                    unreachable!("strings are compared as strings");
                };
                strings::sortcmp(a, b, cs) == 0
            }
            (Stored::Int(a), Stored::Int(b)) => a == b,
            (Stored::Json(a), Stored::Json(b)) => a.get().compare(b.get(), None).is_eq(),
            (Stored::Real(a), Stored::Real(b)) => a == b,
            (Stored::Decimal(a), Stored::Decimal(b)) => my_decimal_cmp(a, b).is_eq(),
            _ => unreachable!("both are stored in the same way"),
        }))
    }
}
