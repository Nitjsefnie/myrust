// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_const_folding.cc.

//! Comparisons of a column with a constant: the constant becomes one of the column's type, and where it lies outside the type's
//! range the comparison is always true or false.

use super::Conditions;
use super::{CondResult, Optimizer};
use handler::{DECIMAL_NOT_SPECIFIED, Field, FieldKind, FieldType, ItemResult};
use item::item_cmpfunc::{ItemFuncComparison, ItemFuncIf, ItemFuncIsnull, ItemMultiEq};
use item::*;
use mysys::decimal::*;
use mysys::my_decimal::*;
use mysys::my_time::*;
use mysys::sql_time::{actual_decimals, datetime_with_no_zero_in_date_to_timeval, max_fraction};
use mysys::tztime::TimeZone;
use session::sql_time::{convert_time_zone_displacement, datetime_conversion_flags, str_to_datetime};
use session::{Reported, STACK_MIN_SIZE};
use std::cmp::Ordering;
use strings::SqlString;

const TIMESTAMP_MAX_YEAR: u32 = 2038;

/// `Range_placement`: where a constant lies in the range of the column's type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    OutsideHigh,
    OutsideLow,
    /// The lowest and the highest value: of integers and YEAR only.
    OnMin,
    OnMax,
    Inside,
    /// Digits were cut: of DECIMAL, a date's time, and what is too small for a number with a fixed point.
    InsideTruncated,
    /// Between 0 and 1901.
    InsideYearHole,
    RoundedDown,
    RoundedUp,
}

/// What `analyze_field_constant` found.
struct Analysis {
    place: Place,
    /// The constant that takes the place of the one given.
    constant: Option<Item>,
    /// The constant was rounded to an integer, so that it is not equal to any value.
    discount_equal: bool,
    /// The decimal constant has a sign.
    negative: bool,
}

impl Analysis {
    fn at(place: Place) -> Analysis {
        Analysis {
            place,
            constant: None,
            discount_equal: false,
            negative: false,
        }
    }

    fn with(place: Place, constant: Item) -> Analysis {
        Analysis {
            constant: Some(constant),
            ..Analysis::at(place)
        }
    }
}

fn outside(below: bool) -> Analysis {
    Analysis::at(if below { Place::OutsideLow } else { Place::OutsideHigh })
}

fn precision(field: &Field) -> i32 {
    match field.kind {
        FieldKind::NewDecimal { precision, .. } => precision.into(),
        _ => unreachable!("a DECIMAL"),
    }
}

fn is_range(op: Functype) -> bool {
    matches!(op, Functype::Lt | Functype::Le | Functype::Gt | Functype::Ge)
}

/// `round_fold_or_convert_dec`, `fold_or_convert_dec`: the decimal as an integer.
fn decimal_to_int(d: &MyDecimal, unsigned: bool, op: Functype, left_has_field: bool) -> Analysis {
    let (mut floor, mut ceiling) = (MyDecimal::default(), MyDecimal::default());
    decimal_round(d, &mut floor, 0, DecimalRoundMode::Floor);
    decimal_round(d, &mut ceiling, 0, DecimalRoundMode::Ceiling);
    let has_fraction = my_decimal_cmp(&floor, &ceiling) != Ordering::Equal;
    if !is_range(op) && has_fraction {
        return outside(false);
    }
    let up = matches!(op, Functype::Lt | Functype::Le) == left_has_field;
    let (err, value) = my_decimal2int(&mut (), 0, if up { &ceiling } else { &floor }, unsigned);
    if err != E_DEC_OK {
        return outside(is_range(op) && d.sign);
    }
    Analysis {
        discount_equal: has_fraction,
        ..Analysis::with(Place::Inside, Item::int(value, unsigned, 21))
    }
}

/// The range of an integer type, as `analyze_int_field_constant` has it.
fn int_place(field: &Field, v: i64, value_unsigned: bool) -> Place {
    let bits = match field.field_type() {
        FieldType::Tiny => 8,
        FieldType::Short => 16,
        FieldType::Int24 => 24,
        FieldType::Long => 32,
        _ => 64,
    };
    let (min, max) = match field.is_unsigned() {
        true => (0, (1i128 << bits) - 1),
        false => (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1),
    };
    let v = if value_unsigned {
        i128::from(v as u64)
    } else {
        i128::from(v)
    };
    match v {
        _ if v < min => Place::OutsideLow,
        _ if v > max => Place::OutsideHigh,
        _ if v == min => Place::OnMin,
        _ if v == max => Place::OnMax,
        _ => Place::Inside,
    }
}

/// `analyze_decimal_field_constant`, once the constant is a decimal; `as_is`: it is one in the statement.
fn analyze_decimal(field: &Field, d: &MyDecimal, op: Functype, as_is: bool) -> Analysis {
    let f_frac = i32::from(field.dec);
    let f_intg = precision(field) - f_frac;
    let (actual_frac, actual_intg) = (decimal_actual_fraction(d), decimal_intg(d));
    if actual_intg > f_intg {
        return outside(d.sign);
    }
    let mut new = *d;
    if actual_frac > f_frac {
        if !is_range(op) {
            return outside(false);
        }
        let mode = if d.sign {
            DecimalRoundMode::Ceiling
        } else {
            DecimalRoundMode::Floor
        };
        decimal_round(d, &mut new, f_frac, mode);
        return Analysis {
            negative: d.sign,
            ..Analysis::with(Place::InsideTruncated, Item::decimal(new))
        };
    }
    if d.frac > f_frac {
        decimal_round(d, &mut new, f_frac, DecimalRoundMode::Truncate);
    } else if actual_frac < f_frac {
        widen_fraction(f_frac, &mut new);
    } else if as_is {
        return Analysis::at(Place::Inside);
    }
    Analysis::with(Place::Inside, Item::decimal(new))
}

/// `analyze_real_field_constant`
fn analyze_real(field: &Field, orig: f64, is_real_item: bool) -> Analysis {
    let is_float = matches!(field.kind, FieldKind::Float { .. });
    let not_fixed = matches!(
        field.kind,
        FieldKind::Float { not_fixed: true } | FieldKind::Double { not_fixed: true }
    );
    let (mut v, overflow) = field.truncate_real(orig);
    if let Some(side) = overflow {
        return outside(side == Ordering::Less);
    }
    let mut place = Place::Inside;
    if !not_fixed {
        let mut compared = orig;
        if is_float {
            (v, compared) = (f64::from(v as f32), f64::from(orig as f32));
        }
        if v != compared {
            place = if v > orig { Place::RoundedUp } else { Place::RoundedDown };
        }
    }
    if v == orig && is_real_item {
        return Analysis::at(place);
    }
    Analysis::with(place, Item::float(v, DECIMAL_NOT_SPECIFIED, 23))
}

/// `map_less_to_greater`
fn map_less_to_greater(place: Place) -> Place {
    match place {
        Place::OutsideHigh => Place::OutsideLow,
        Place::OutsideLow => Place::OutsideHigh,
        Place::OnMin => Place::OnMax,
        Place::OnMax => Place::OnMin,
        same => same,
    }
}

impl Optimizer<'_, '_> {
    fn const_real(&mut self, constant: ItemId) -> Result<f64, Reported> {
        let value = self.r.eval(|cx| cx.val_real(constant))?;
        self.r.thd.check_error()?;
        Ok(value.unwrap_or(0.0))
    }

    fn const_decimal(&mut self, constant: ItemId) -> Result<Option<MyDecimal>, Reported> {
        let value = self.r.eval(|cx| cx.val_decimal(constant))?;
        self.r.thd.check_error()?;
        Ok(value)
    }

    /// `analyze_int_field_constant`
    fn analyze_int(
        &mut self,
        field: &Field,
        constant: ItemId,
        op: Functype,
        left_has_field: bool,
    ) -> Result<Analysis, Reported> {
        let item = &self.r.items[constant];
        let is_hex = matches!(item.kind, ItemKind::HexBin(_));
        let d = match item.result_type() {
            ItemResult::Int => None,
            ItemResult::String if is_hex => None,
            ItemResult::String | ItemResult::Real => {
                let v = self.const_real(constant)?;
                let mut d = MyDecimal::default();
                let err = double2decimal(v, &mut d);
                if err & E_DEC_OVERFLOW != 0 {
                    return Ok(outside(v < 0.0));
                }
                if err & E_DEC_TRUNCATED != 0 {
                    // It is next to 0 but not 0: any fraction will do, since it is rounded.
                    let text: &[u8] = if v > 0.0 { b"0.1" } else { b"-0.1" };
                    str2my_decimal(&mut (), E_DEC_FATAL_ERROR, text, &mut d);
                }
                Some(d)
            }
            ItemResult::Decimal => match self.const_decimal(constant)? {
                Some(d) => Some(d),
                None => return Ok(Analysis::at(Place::Inside)),
            },
            _ => return Ok(Analysis::at(Place::Inside)),
        };
        let Some(d) = d else {
            let unsigned = self.r.items[constant].base.unsigned_flag;
            let v = self.r.eval(|cx| cx.val_int(constant))?.unwrap_or(0);
            self.r.thd.check_error()?;
            return Ok(Analysis::at(int_place(field, v, unsigned)));
        };
        let mut found = decimal_to_int(&d, field.is_unsigned(), op, left_has_field);
        if let Some(ItemKind::Literal(Literal {
            value: CachedValue::Int(v),
            ..
        })) = found.constant.as_ref().map(|item| &item.kind)
        {
            found.place = int_place(field, *v, field.is_unsigned());
        }
        Ok(found)
    }

    fn analyze_decimal_constant(
        &mut self,
        field: &Field,
        constant: ItemId,
        op: Functype,
    ) -> Result<Analysis, Reported> {
        let item = &self.r.items[constant];
        let is_hex = matches!(item.kind, ItemKind::HexBin(_));
        let result_type = item.result_type();
        if result_type == ItemResult::Real {
            let v = self.const_real(constant)?;
            let mut d = MyDecimal::default();
            let err = double2decimal(v, &mut d);
            if err & E_DEC_OVERFLOW != 0 {
                return Ok(outside(v < 0.0));
            }
            if err & E_DEC_TRUNCATED != 0 {
                let mut zero = MyDecimal::default();
                longlong2decimal(0, &mut zero);
                widen_fraction(field.dec.into(), &mut zero);
                return Ok(Analysis {
                    negative: v < 0.0,
                    ..Analysis::with(Place::InsideTruncated, Item::decimal(zero))
                });
            }
        }
        let Some(d) = self.const_decimal(constant)? else {
            return Ok(Analysis::at(Place::Inside));
        };
        if result_type == ItemResult::Int || is_hex {
            if decimal_intg(&d) > precision(field) - i32::from(field.dec) {
                return Ok(outside(d.sign));
            }
            let mut new = MyDecimal::default();
            decimal_round(&d, &mut new, field.dec.into(), DecimalRoundMode::Floor);
            return Ok(Analysis::with(Place::Inside, Item::decimal(new)));
        }
        Ok(analyze_decimal(field, &d, op, result_type == ItemResult::Decimal))
    }

    /// `analyze_year_field_constant`
    fn analyze_year(&mut self, constant: ItemId) -> Result<Analysis, Reported> {
        const MIN_YEAR: f64 = 1901.0;
        const MAX_YEAR: f64 = 2155.0;
        let (is_year, is_int) = {
            let item = &self.r.items[constant];
            (
                item.base.data_type == FieldType::Year,
                item.result_type() == ItemResult::Int,
            )
        };
        let year = self.const_real(constant)?;
        if is_year {
            return Ok(Analysis::at(match year {
                0.0 => Place::OnMin,
                MAX_YEAR => Place::OnMax,
                _ => Place::Inside,
            }));
        }
        if year > MAX_YEAR || year < 0.0 {
            return Ok(outside(year < 0.0));
        }
        let place = if year > 0.0 && year < MIN_YEAR {
            Place::InsideYearHole
        } else {
            Place::Inside
        };
        Ok(match is_int {
            true => Analysis::at(place),
            false => Analysis::with(place, Item::int(year as i64, false, 21)),
        })
    }

    /// `analyze_timestamp_field_constant`
    fn analyze_timestamp(&mut self, field: &Field, constant: ItemId) -> Result<Analysis, Reported> {
        let untouched = Ok(Analysis::at(Place::Inside));
        let item = &self.r.items[constant];
        let mut is_literal = false;
        let mut ltime = match &item.kind {
            ItemKind::Literal(Literal {
                value: CachedValue::Datetime(dt),
                typed,
                ..
            }) => {
                is_literal = *typed;
                *dt
            }
            _ if item.result_type() != ItemResult::String => return untouched,
            _ => {
                let mut text = SqlString::default();
                if self.r.eval(|cx| cx.val_str(constant, &mut text))?.is_none() {
                    return untouched;
                }
                let mut ltime = MysqlTime::ZERO_DATETIME;
                let mut status = MysqlTimeStatus::default();
                let flags = datetime_conversion_flags(self.r.thd);
                if str_to_datetime(text.as_bytes(), text.charset(), &mut ltime, flags, &mut status) {
                    return untouched;
                }
                ltime
            }
        };
        if ltime.time_type == TimestampType::Date {
            ltime.time_type = TimestampType::Datetime;
        }
        let field_type = field.field_type();
        if field_type == FieldType::Timestamp {
            let zeros = [ltime.year, ltime.month, ltime.day].iter().filter(|&&p| p == 0).count();
            let mut seconds = None;
            if zeros == 0 || zeros == 3 {
                let mut warnings = 0;
                let tz = self.r.thd.time_zone();
                seconds = datetime_with_no_zero_in_date_to_timeval(&ltime, &tz, &mut warnings);
                if warnings & MYSQL_TIME_WARN_OUT_OF_RANGE != 0 {
                    return Ok(outside(ltime.year < 1971));
                }
            }
            if let Some(tm) = seconds.filter(|tm| tm.tv_sec != 0) {
                let mut utc = TimeZone::Utc.gmt_sec_to_TIME(tm.tv_sec);
                utc.second_part = tm.tv_usec as u32;
                let fraction = max_fraction(field.dec.into());
                let max = MysqlTime::datetime(TIMESTAMP_MAX_YEAR, 1, 19, 3, 14, 7, fraction);
                let min = MysqlTime::datetime(1970, 1, 1, 0, 0, 1, 0);
                let packed = TIME_to_longlong_datetime_packed(&utc);
                if packed > TIME_to_longlong_datetime_packed(&max) {
                    return Ok(outside(false));
                }
                if packed < TIME_to_longlong_datetime_packed(&min) {
                    return Ok(outside(true));
                }
            }
        }
        if is_literal {
            return untouched;
        }
        if field_type == FieldType::Date {
            let has_time = (ltime.hour, ltime.minute, ltime.second, ltime.second_part) != (0, 0, 0, 0);
            let place = if has_time {
                Place::InsideTruncated
            } else {
                Place::Inside
            };
            let date = CachedValue::Date(DateVal::strip_time(&ltime));
            return Ok(Analysis::with(place, Item::temporal_literal(date, 0)));
        }
        let decimals = actual_decimals(&ltime) as u8;
        convert_time_zone_displacement(self.r.thd, &mut ltime)?;
        let literal = Item::temporal_literal(CachedValue::Datetime(ltime), decimals);
        Ok(Analysis::with(Place::Inside, literal))
    }

    /// `analyze_field_constant`
    fn analyze_field_constant(
        &mut self,
        column: ItemId,
        constant: ItemId,
        op: Functype,
        left_has_field: bool,
    ) -> Result<Analysis, Reported> {
        let untouched = Ok(Analysis::at(Place::Inside));
        if self.r.eval_item(constant, |cx| cx.is_null(constant))?? {
            self.r.thd.check_error()?;
            return untouched;
        }
        self.r.thd.check_error()?;
        let real = self.r.items.real_item(column);
        let data_type = self.r.items[real].base.data_type;
        let Some(field) = self.r.items.field_of(real).cloned() else {
            return untouched;
        };
        match data_type {
            FieldType::Tiny | FieldType::Short | FieldType::Int24 | FieldType::Long | FieldType::Longlong => {
                self.analyze_int(&field, constant, op, left_has_field)
            }
            FieldType::Newdecimal => self.analyze_decimal_constant(&field, constant, op),
            FieldType::Float | FieldType::Double => {
                let is_real = matches!(
                    self.kind(constant),
                    ItemKind::Literal(Literal {
                        value: CachedValue::Real(_),
                        ..
                    })
                );
                let orig = self.const_real(constant)?;
                Ok(analyze_real(&field, orig, is_real))
            }
            FieldType::Year => self.analyze_year(constant),
            FieldType::Timestamp | FieldType::Datetime | FieldType::Date => self.analyze_timestamp(&field, constant),
            // A constant that is a TIME became a literal when the comparison was resolved.
            _ => untouched,
        }
    }

    fn ignores_unknown(&self, comparison: ItemId) -> bool {
        matches!(self.kind(comparison), ItemKind::Func(f)
            if f.imp.as_any().downcast_ref::<ItemFuncComparison>().is_some_and(|c| c.ignore_unknown()))
    }

    /// `fold_or_simplify`: the value of the constant decides the comparison, but for a column that is NULL.
    fn fold_or_simplify(
        &mut self,
        cond: ItemId,
        column: ItemId,
        op: Functype,
        always_true: bool,
        manifest_result: bool,
    ) -> Result<(Option<ItemId>, CondResult), Reported> {
        let is_top_level = op == Functype::MultiEq || self.ignores_unknown(cond);
        let nullable = self.r.items[column].base.nullable;
        let goes_away = is_top_level && !manifest_result;
        let mut new = if always_true && nullable {
            if is_top_level {
                let imp = ItemFuncIsnull::new(true);
                self.r.items.add(Item::func(Box::new(imp), [column]))
            } else {
                let imp = ItemFuncIsnull::new(false);
                let is_null = self.r.items.add(Item::func(Box::new(imp), [column]));
                let null = self.r.items.add(Item::null());
                let one = self.r.items.add(Item::int(1, false, 1));
                self.r.items.add(Item::func(Box::new(ItemFuncIf), [is_null, null, one]))
            }
        } else if goes_away {
            let result = if always_true {
                CondResult::True
            } else {
                CondResult::False
            };
            return Ok((None, result));
        } else if !always_true && nullable && op != Functype::Equal {
            let imp = ItemFuncComparison::new(Functype::Ne);
            self.r.items.add(Item::func(Box::new(imp), [column, column]))
        } else {
            self.bool_item(always_true)
        };
        self.r.fix_fields(&mut new)?;
        Ok((Some(new), CondResult::Ok))
    }

    /// A comparison that takes the place of another.
    fn changed_comparison(&mut self, op: Functype, a: ItemId, b: ItemId) -> Result<ItemId, Reported> {
        let mut new = self
            .r
            .items
            .add(Item::func(Box::new(ItemFuncComparison::new(op)), [a, b]));
        self.r.fix_fields(&mut new)?;
        Ok(new)
    }

    /// `adjust_cmp_op`: the constant was rounded, so that the comparison has to include or to leave out the value it has now.
    fn adjust_cmp_op(
        &mut self,
        cond: ItemId,
        op: Functype,
        left_has_field: bool,
        inverse: bool,
        column: ItemId,
        constant: ItemId,
    ) -> Result<ItemId, Reported> {
        let first = left_has_field != inverse;
        let (field, constant) = if inverse {
            (constant, column)
        } else {
            (column, constant)
        };
        match (op, first) {
            (Functype::Lt, true) => self.changed_comparison(Functype::Le, field, constant),
            (Functype::Gt, false) => self.changed_comparison(Functype::Ge, constant, field),
            (Functype::Le, false) => self.changed_comparison(Functype::Lt, constant, field),
            (Functype::Ge, true) => self.changed_comparison(Functype::Gt, field, constant),
            _ => Ok(cond),
        }
    }

    /// `fold_arguments`
    fn fold_arguments(&mut self, cond: ItemId) -> Result<(Option<ItemId>, CondResult), Reported> {
        let args = match self.kind(cond) {
            ItemKind::Func(f) => f.args.to_vec(),
            ItemKind::Cond(c) => c.list.clone(),
            _ => Vec::new(),
        };
        for (i, arg) in args.into_iter().enumerate() {
            let (new, _) = self.fold_condition(arg, true)?;
            if let Some(new) = new.filter(|&new| new != arg) {
                self.r.items.set_child(cond, i, new);
            }
        }
        self.r.items.gather_used_tables(cond);
        Ok((Some(cond), CondResult::Ok))
    }

    /// Whether the constant is one that `fold_condition` looks at: no subquery, and of functions only a minus and a date with its time.
    fn is_foldable_constant(&self, id: ItemId) -> bool {
        if !self.r.items[id].base.const_for_execution() {
            return false;
        }
        match self.kind(id) {
            ItemKind::Subselect(_) => false,
            ItemKind::Literal(l) => !l.typed || matches!(l.value, CachedValue::Datetime(_)),
            ItemKind::Func(f) => f.imp.functype() == Functype::Neg && self.r.items[f.args[0]].basic_const_item(),
            _ => true,
        }
    }

    /// `fold_condition`. With `manifest_result` the result is always an item, else a condition that is always true or false is `None`.
    pub(crate) fn fold_condition(
        &mut self,
        mut cond: ItemId,
        manifest_result: bool,
    ) -> Result<(Option<ItemId>, CondResult), Reported> {
        self.r.thd.check_stack_overrun(2 * STACK_MIN_SIZE)?;
        let op = match self.kind(cond) {
            ItemKind::Cond(_) => return self.fold_arguments(cond),
            ItemKind::Func(f) => f.imp.functype(),
            _ => return Ok((Some(cond), CondResult::Ok)),
        };
        if op == Functype::Isnotnull && !self.r.items[self.args(cond)[0]].base.nullable {
            return Ok(match manifest_result {
                true => (Some(self.bool_item(true)), CondResult::Ok),
                false => (None, CondResult::True),
            });
        }
        let is_multi_eq = op == Functype::MultiEq;
        let pair = if is_multi_eq {
            let (fields, constant) = self.multi_eq(cond);
            (fields.first().copied(), constant)
        } else if is_range(op) || matches!(op, Functype::Eq | Functype::Ne | Functype::Equal) {
            let args = self.args(cond);
            (args.first().copied(), args.get(1).copied())
        } else {
            return self.fold_arguments(cond);
        };
        let (Some(a), Some(b)) = pair else {
            return Ok((Some(cond), CondResult::Ok));
        };
        let is_column = |o: &Self, id: ItemId| matches!(o.kind(o.r.items.real_item(id)), ItemKind::Field(_));
        let left_has_field = is_column(self, a);
        let (column, mut constant) = if left_has_field { (a, b) } else { (b, a) };
        if !is_column(self, column) || is_column(self, constant) || !self.is_foldable_constant(constant) {
            return match is_multi_eq {
                true => Ok((Some(cond), CondResult::Ok)),
                false => self.fold_arguments(cond),
            };
        }
        let analysis = self.analyze_field_constant(column, constant, op, left_has_field)?;
        let (mut given, original) = (cond, constant);
        if let Some(new) = analysis.constant {
            constant = self.r.items.add(new);
            if !is_multi_eq {
                self.r.items.set_child(cond, usize::from(left_has_field), constant);
            }
        }
        let mut op = op;
        if analysis.discount_equal && matches!(op, Functype::Le | Functype::Ge) {
            let ignores_unknown = self.ignores_unknown(cond);
            op = if op == Functype::Le { Functype::Lt } else { Functype::Gt };
            let (a, b) = if left_has_field {
                (column, constant)
            } else {
                (constant, column)
            };
            cond = self.changed_comparison(op, a, b)?;
            if ignores_unknown {
                self.r.items.apply_is_true(cond);
            }
        }
        let mut place = analysis.place;
        let as_less = match op {
            Functype::Gt | Functype::Ge => {
                place = map_less_to_greater(place);
                if op == Functype::Gt { Functype::Lt } else { Functype::Le }
            }
            op => op,
        };
        let fold = |o: &mut Self, always_true| o.fold_or_simplify(cond, column, as_less, always_true, manifest_result);
        let outside = matches!(
            place,
            Place::OutsideHigh
                | Place::OutsideLow
                | Place::InsideTruncated
                | Place::InsideYearHole
                | Place::RoundedDown
                | Place::RoundedUp
        );
        let (new, result) = match (as_less, place) {
            (Functype::Eq | Functype::Equal | Functype::Ne | Functype::MultiEq, _) => match outside {
                true => fold(self, op == Functype::Ne)?,
                false => (Some(cond), CondResult::Ok),
            },
            (_, Place::OutsideHigh) => fold(self, left_has_field)?,
            (_, Place::OutsideLow) => fold(self, !left_has_field)?,
            (Functype::Lt, Place::OnMin) if left_has_field => fold(self, false)?,
            (Functype::Le, Place::OnMin) if !left_has_field => fold(self, true)?,
            (Functype::Lt, Place::OnMax) if !left_has_field => fold(self, false)?,
            (Functype::Le, Place::OnMax) if left_has_field => fold(self, true)?,
            (Functype::Le, Place::OnMin) => (
                Some(self.changed_comparison(Functype::Eq, column, constant)?),
                CondResult::Ok,
            ),
            (Functype::Le, Place::OnMax) => (
                Some(self.changed_comparison(Functype::Eq, constant, column)?),
                CondResult::Ok,
            ),
            (_, Place::RoundedDown | Place::RoundedUp | Place::InsideTruncated) => {
                let inverse = match place {
                    Place::RoundedDown => false,
                    Place::RoundedUp => true,
                    _ => analysis.negative,
                };
                let new = self.adjust_cmp_op(cond, op, left_has_field, inverse, column, constant)?;
                (Some(new), CondResult::Ok)
            }
            _ => (Some(cond), CondResult::Ok),
        };
        if is_multi_eq {
            if new == Some(cond)
                && constant != original
                && let ItemKind::Func(f) = &mut self.r.items[cond].kind
            {
                let multi_eq = f.imp.as_any().downcast_ref::<ItemMultiEq>();
                let always_false = multi_eq.is_some_and(|m| m.always_false);
                f.imp = Box::new(ItemMultiEq::with(Some(constant), always_false));
            }
        } else if new == Some(given) && constant != original {
            // `set_cmp_func`
            self.r.items[given].base.fixed = false;
            self.r.fix_fields(&mut given)?;
        }
        Ok((new, result))
    }

    /// `fold_condition_exec`
    pub(crate) fn fold_condition_exec(&mut self, cond: ItemId) -> Result<(Option<ItemId>, CondResult), Reported> {
        // What was constant before is one that is not to be evaluated now.
        let was_const = self.r.items[cond].base.const_for_execution();
        let (new, result) = self.fold_condition(cond, false)?;
        match new {
            Some(new) if !was_const && self.r.items[new].base.const_for_execution() => self.remove_eq_conds(new),
            new => Ok((new, result)),
        }
    }
}
