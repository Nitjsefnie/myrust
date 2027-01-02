// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_sum.cc, sql/item_sum.h.

//! Aggregates: `clear` before a group, `add` for each of its rows, then the value. Every state lies in cells of the function.
//!
//! What MySQL gathers in temporary tables and trees on disk for DISTINCT and ORDER BY lies in memory here.
//! shortcut: a group of DISTINCT or GROUP_CONCAT(... ORDER BY) larger than memory fails, spill as `Unique` does when temporary tables exist.
//! Not here yet: aggregates over a window. Those kept in the row of a temporary table: `item_sum/field.rs`.

use crate::eval::round_to_i64;
use crate::item_func::{BitOp, real_to_string};
use crate::*;
use handler::{CreateField, Field, FieldKind, FieldPlace, FieldType, ItemResult, Record};
use json::{JsonDom, JsonObject};
use mysys::decimal::{E_DEC_FATAL_ERROR, E_DEC_OK};
use mysys::my_decimal::*;
use mysys::my_time::TIME_to_longlong_datetime_packed;
use session::{CheckFields, Reported, Severity};
use smallvec::SmallVec;
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use strings::{CharsetInfo, my_charset_bin};

mod collect;
mod field;
pub use collect::ItemSumCollect;
pub use field::{ItemAggrField, SumField};

/// What an aggregate or window function does: `Item_sum_…`. `me` is its base, `sum` the item with its arguments.
pub trait SumImpl: Send + std::any::Any {
    fn func_name(&self) -> &'static str;
    fn functype(&self) -> Sumfunctype;
    /// `resolve_type`, and what `fix_fields` of the class does beyond that of `Item_sum`.
    fn resolve_type(&mut self, cx: &mut ResolveContext, me: &mut ItemBase, args: &mut [ItemId])
    -> Result<(), Reported>;
    /// `set_aggregator`: whether an aggregate of DISTINCT values has to tell apart those that it has seen; an index can give each once.
    fn set_aggregator(&self, _need_distinct: bool) {}
    /// Forgets the group. Then its value is that of a group without rows.
    fn clear(&self);
    /// Takes in one row.
    fn add(&self, cx: &mut EvalContext, me: &ItemBase, sum: &ItemSum) -> Result<(), Reported>;
    /// The value of the group, in the type of the result.
    fn value(&self, cx: &mut EvalContext, me: &ItemBase) -> Result<CachedValue, Reported>;

    // The values in the other types, as `Item_sum_num` has them.
    fn val_int(&self, cx: &mut EvalContext, me: &ItemBase, sum: &ItemSum) -> Val<i64> {
        match self.value(cx, me)? {
            CachedValue::Json(v) => cx
                .json_to_int(json::JsonRef::Dom(&v), self.func_name().as_bytes())
                .map(Some),
            CachedValue::Real(v) => round_to_i64(v)
                .map(Some)
                .ok_or_else(|| raise_sum_overflow(cx, me, sum, "BIGINT")),
            v => v.to_int(cx, me),
        }
    }
    fn val_real(&self, cx: &mut EvalContext, me: &ItemBase) -> Val<f64> {
        Ok(self.value(cx, me)?.to_real(cx, me))
    }
    fn val_decimal(&self, cx: &mut EvalContext, me: &ItemBase) -> Val<MyDecimal> {
        Ok(self.value(cx, me)?.to_decimal(cx, me))
    }
    fn val_str(&self, cx: &mut EvalContext, me: &ItemBase, out: &mut SqlString) -> Val<()> {
        match self.value(cx, me)? {
            CachedValue::Real(v) => real_to_string(v, me.data_type, out),
            CachedValue::Decimal(v) => cx.decimal_to_string(&v, me.decimals, my_charset_bin, out),
            v => return Ok(v.write(cx, me, out)),
        }
        Ok(Some(()))
    }
    fn val_date(&self, cx: &mut EvalContext, me: &ItemBase, flags: u32) -> Val<DateVal> {
        self.value(cx, me)?.to_date(cx, flags)
    }
    fn val_datetime(&self, cx: &mut EvalContext, me: &ItemBase, flags: u32) -> Val<DatetimeVal> {
        self.value(cx, me)?.to_datetime(cx, flags)
    }
    fn val_time(&self, cx: &mut EvalContext, me: &ItemBase) -> Val<TimeVal> {
        self.value(cx, me)?.to_time(cx)
    }

    /// `Item_sum::print`, with what follows `OVER` from the crate above.
    fn print(&self, p: &mut Printer, sum: &ItemSum) {
        p.text(self.func_name());
        p.text(if sum.distinct { "(distinct " } else { "(" });
        p.args(&sum.args);
        p.text(")");
        if let Some(window) = sum.window {
            p.text(" OVER ");
            if let Some(services) = p.services {
                services.print_window(p, window);
            }
        }
    }
    fn boxed_clone(&self) -> Box<dyn SumImpl>;
    /// `copy_or_same`, `make_unique`: another one with a state of its own.
    fn make_unique(&self, _cx: &mut ResolveContext, _args: &mut [ItemId]) -> Result<Box<dyn SumImpl>, Reported> {
        Ok(self.boxed_clone())
    }
    /// `eq_specific`
    fn eq_specific(&self, _other: &dyn SumImpl) -> bool {
        true
    }
    /// `keep_field_type`: it is of the type of the column it takes, ENUM and SET included.
    fn keep_field_type(&self) -> bool {
        false
    }
    /// `make_string_field` of GROUP_CONCAT: how long its column is, in bytes, if not as long as its value is announced.
    fn string_field_length(&self, _me: &ItemBase) -> Option<u32> {
        None
    }
    /// How it keeps a group in a row of a temporary table, if it can.
    fn in_field(&self) -> Option<&dyn SumField> {
        None
    }
}

impl Item {
    /// `Item_sum(…)`: an aggregate, or with a window a window function; not resolved.
    pub fn sum(imp: Box<dyn SumImpl>, args: Vec<ItemId>, distinct: bool, window: Option<u32>) -> Item {
        // `mark_as_sum_func`
        let property = if window.is_some() {
            PROP_WINDOW_FUNCTION
        } else {
            PROP_AGGREGATION
        };
        Item {
            base: ItemBase {
                accum_properties: property,
                ..Default::default()
            },
            kind: ItemKind::Sum(ItemSum {
                functype: imp.functype(),
                args,
                distinct,
                window,
                base_query_block: None,
                aggr_query_block: None,
                aggr_level: -1,
                max_aggr_level: -1,
                max_sum_func_level: -1,
                in_sum_func: None,
                aggr_tables: 0,
                forced_const: false,
                allow_group_via_temp_table: !distinct && imp.in_field().is_some(),
                held: RefCell::default(),
                imp,
            }),
        }
    }
}

/// `Item_aggr_…_field`: the value of an aggregate, read again.
#[derive(Clone)]
pub struct HeldValue {
    functype: Sumfunctype,
    value: CachedValue,
    /// Whose value it is, if not its own: `m_value` and `m_default` of a window function are caches of the type of an argument.
    of: Option<ItemId>,
}

impl SumImpl for HeldValue {
    fn boxed_clone(&self) -> Box<dyn SumImpl> {
        Box::new(self.clone())
    }
    fn func_name(&self) -> &'static str {
        "held"
    }
    fn functype(&self) -> Sumfunctype {
        self.functype
    }
    fn resolve_type(&mut self, _: &mut ResolveContext, _: &mut ItemBase, _: &mut [ItemId]) -> Result<(), Reported> {
        Ok(())
    }
    fn clear(&self) {}
    fn add(&self, _: &mut EvalContext, _: &ItemBase, _: &ItemSum) -> Result<(), Reported> {
        unreachable!("the group is complete")
    }
    fn value(&self, _: &mut EvalContext, _: &ItemBase) -> Result<CachedValue, Reported> {
        Ok(self.value.clone())
    }
    fn val_int(&self, cx: &mut EvalContext, me: &ItemBase, sum: &ItemSum) -> Val<i64> {
        match (&self.value, self.of) {
            (CachedValue::Real(v), None) => round_to_i64(*v)
                .map(Some)
                .ok_or_else(|| raise_sum_overflow(cx, me, sum, "BIGINT")),
            (v, None) => v.cached_to_int(cx, me),
            (v, Some(id)) => v.cached_to_int(cx, &cx.items[id].base),
        }
    }
    fn val_real(&self, cx: &mut EvalContext, me: &ItemBase) -> Val<f64> {
        let base = self.of.map_or(me, |id| &cx.items[id].base);
        Ok(self.value.cached_to_real(cx, base))
    }
    fn val_decimal(&self, cx: &mut EvalContext, me: &ItemBase) -> Val<MyDecimal> {
        let base = self.of.map_or(me, |id| &cx.items[id].base);
        Ok(self.value.cached_to_decimal(cx, base))
    }
    fn val_str(&self, cx: &mut EvalContext, me: &ItemBase, out: &mut SqlString) -> Val<()> {
        let Some(id) = self.of else {
            return match &self.value {
                CachedValue::Real(v) => {
                    real_to_string(*v, me.data_type, out);
                    Ok(Some(()))
                }
                v => Ok(v.cached_write(cx, me, out)),
            };
        };
        if self.value.cached_write(cx, &cx.items[id].base, out).is_none() {
            return Ok(None);
        }
        // `Item_lead_lag::val_str`: `eval_string_arg` with the character set of both arguments.
        let to = me.collation.collation;
        if strings::needs_conversion(0, out.charset(), Some(to)).0 {
            let text = std::mem::take(out);
            if out.copy_converted(text.as_bytes(), text.charset(), to) != 0 {
                return Err(cx.report_conversion_error(&text, to));
            }
        }
        out.set_charset(to);
        Ok(Some(()))
    }
}

impl ItemSum {
    /// Lets the aggregate have this value, or, with `None`, that of its rows again.
    pub fn hold(&self, value: Option<CachedValue>) {
        let functype = self.functype;
        let held = |value| {
            Box::new(HeldValue {
                functype,
                value,
                of: None,
            })
        };
        *self.held.borrow_mut() = value.map(held);
    }

    /// Lets a window function have the value of this argument.
    pub fn hold_argument(&self, value: CachedValue, argument: ItemId) {
        let functype = self.functype;
        *self.held.borrow_mut() = Some(Box::new(HeldValue {
            functype,
            value,
            of: Some(argument),
        }));
    }
}

impl Items {
    /// The aggregates in an expression, those of other queries included: who runs a query clears them and adds the rows.
    pub fn aggregates(&self, id: ItemId, out: &mut Vec<ItemId>) {
        self.walk(id, Walk::Postfix, &mut |items, id| {
            if matches!(&items[id].kind, ItemKind::Sum(s) if s.window.is_none()) && !out.contains(&id) {
                out.push(id);
            }
            false
        });
    }
}

impl EvalContext<'_> {
    /// `aggregator_add`: a row of the group.
    pub fn add_row(&mut self, id: ItemId) -> Result<(), Reported> {
        let Item { base, kind } = &self.items[id];
        let ItemKind::Sum(sum) = kind else {
            unreachable!("only aggregates take rows");
        };
        sum.imp.add(self, base, sum)
    }
}

fn raise_sum_overflow(cx: &mut EvalContext, me: &ItemBase, sum: &ItemSum, type_name: &str) -> Reported {
    let mut text = Vec::new();
    let mut p = Printer::new(cx.items, cx.thd, &mut text, QT_NO_DATA_EXPANSION);
    p.services = Some(cx.services);
    sum.imp.print(&mut p, sum);
    let type_name = if me.unsigned_flag && type_name == "BIGINT" {
        "BIGINT UNSIGNED"
    } else {
        type_name
    };
    let args = [type_name.into(), text.as_slice().into()];
    cx.thd.my_error(errors::ER_DATA_OUT_OF_RANGE, &args)
}

/// `copy_fields`: a date that a column of a temporary table gets is looked at again, so that a zero one gives a warning.
fn check_copied_date(cx: &mut EvalContext, id: ItemId, value: &CachedValue) -> Result<(), Reported> {
    let suspect = match value {
        CachedValue::Date(d) => d.month() == 0 || d.day() == 0,
        CachedValue::Datetime(dt) => dt.month == 0 || dt.day == 0,
        _ => false,
    };
    let items = cx.items;
    if suspect
        && let ItemKind::Field(ItemField {
            share: Some(share),
            field_index,
            ..
        }) = &items[items.real_item(id)].kind
    {
        let field = &share.fields[*field_index as usize];
        let _ = cx.save_in_field(id, field, Place::Row(&mut share.new_record()), Saving::default());
        cx.thd.check_error()?;
    }
    Ok(())
}

/// Appends bytes that are the same for two values of an item exactly if DISTINCT takes them for one.
fn distinct_key(cx: &mut EvalContext, me: &ItemBase, value: &CachedValue, key: &mut Vec<u8>) {
    match value {
        CachedValue::Null => {}
        CachedValue::Int(v) => key.extend(v.to_le_bytes()),
        // Both zeros are one value.
        CachedValue::Real(v) => key.extend((v + 0.0).to_bits().to_le_bytes()),
        CachedValue::Decimal(v) => {
            let scale = me.decimals.min(DECIMAL_MAX_SCALE as u8);
            let rounded = cx.round_decimal(v, scale);
            let start = key.len();
            let (precision, scale) = (crate::DECIMAL_MAX_PRECISION, scale as u32);
            key.resize(start + my_decimal_get_binary_size(precision, scale), 0);
            my_decimal2binary(
                cx.thd,
                E_DEC_OK,
                &rounded,
                &mut key[start..],
                precision as i32,
                scale as i32,
            );
        }
        CachedValue::String(s) => {
            let start = key.len() + 4;
            key.extend([0; 4]);
            me.collation.collation.append_distinct_key(s.as_bytes(), key);
            let length = (key.len() - start) as u32;
            key[start - 4..start].copy_from_slice(&length.to_le_bytes());
        }
        CachedValue::Json(v) => {
            json::JsonRef::Dom(v).append_distinct_key(key);
        }
        CachedValue::Date(d) => key.extend(d.for_comparison().to_le_bytes()),
        CachedValue::Time(t) => key.extend(t.for_comparison().to_le_bytes()),
        CachedValue::Datetime(dt) => key.extend(TIME_to_longlong_datetime_packed(dt).to_le_bytes()),
    }
}

/// `COUNT`
#[derive(Clone, Default)]
pub struct ItemSumCount {
    pub distinct: bool,
    count: Cell<i64>,
    key: RefCell<Vec<u8>>,
    /// Of DISTINCT: the rows seen.
    seen: RefCell<HashSet<Box<[u8]>>>,
    /// Of DISTINCT with constants only: whether none is NULL (`const_distinct`).
    constants: Cell<Option<bool>>,
    gets_distinct: Cell<bool>,
}

impl ItemSumCount {
    pub fn new(distinct: bool) -> ItemSumCount {
        ItemSumCount {
            distinct,
            ..Default::default()
        }
    }

    /// `Aggregator_distinct::add`
    fn add_distinct(&self, cx: &mut EvalContext, args: &[ItemId]) -> Result<(), Reported> {
        if args.iter().all(|&a| cx.items[a].base.const_item()) {
            let known = match self.constants.get() {
                Some(known) => known,
                None => {
                    let mut known = true;
                    for &arg in args {
                        known &= !cx.is_null(arg)?;
                    }
                    self.constants.set(Some(known));
                    known
                }
            };
            self.count.set(known as i64);
            return Ok(());
        }
        // One buffer for all rows: only a key that is new gets memory of its own.
        let mut key = self.key.take();
        key.clear();
        let mut has_null = false;
        for &arg in args {
            let value = cx.val_native(arg)?;
            check_copied_date(cx, arg, &value)?;
            has_null |= matches!(value, CachedValue::Null);
            distinct_key(cx, &cx.items[arg].base, &value, &mut key);
        }
        let mut seen = self.seen.borrow_mut();
        if !has_null && !seen.contains(&key[..]) {
            seen.insert(key[..].into());
            self.count.set(self.count.get() + 1);
        }
        self.key.replace(key);
        Ok(())
    }
}

impl SumImpl for ItemSumCount {
    fn boxed_clone(&self) -> Box<dyn SumImpl> {
        Box::new(self.clone())
    }
    fn in_field(&self) -> Option<&dyn SumField> {
        Some(self)
    }
    fn func_name(&self) -> &'static str {
        "count"
    }
    fn functype(&self) -> Sumfunctype {
        if self.distinct {
            Sumfunctype::CountDistinct
        } else {
            Sumfunctype::Count
        }
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Varchar)?;
        me.set_data_type_longlong();
        me.nullable = false;
        Ok(())
    }
    fn clear(&self) {
        self.count.set(0);
        self.seen.borrow_mut().clear();
    }
    fn set_aggregator(&self, need_distinct: bool) {
        self.gets_distinct.set(!need_distinct);
    }
    fn add(&self, cx: &mut EvalContext, _me: &ItemBase, sum: &ItemSum) -> Result<(), Reported> {
        if self.distinct && !self.gets_distinct.get() {
            return self.add_distinct(cx, &sum.args);
        }
        for &arg in &sum.args {
            if cx.items[arg].base.nullable && cx.is_null(arg)? {
                return Ok(());
            }
        }
        self.count.set(self.count.get() + 1);
        Ok(())
    }
    fn value(&self, _cx: &mut EvalContext, _me: &ItemBase) -> Result<CachedValue, Reported> {
        Ok(CachedValue::Int(self.count.get()))
    }
}

/// `Aggregator_distinct` of SUM and AVG: the values in a column of the type of the result.
#[derive(Clone)]
struct DistinctValues {
    field: Field,
    row: RefCell<Record>,
    decimals: RefCell<HashSet<Box<[u8]>>>,
    /// Doubles are added up in their order: their sum depends on it. The bits are turned so that they order as the numbers do.
    reals: RefCell<BTreeSet<u64>>,
}

impl DistinctValues {
    fn new(me: &ItemBase) -> Option<DistinctValues> {
        let is_decimal = me.result_type() == ItemResult::Decimal;
        let field_type = if is_decimal {
            FieldType::Newdecimal
        } else {
            FieldType::Double
        };
        let decimals = if is_decimal {
            me.decimals.min(DECIMAL_MAX_SCALE as u8)
        } else {
            me.decimals
        };
        let created = CreateField::init_for_tmp_table(
            field_type,
            me.max_length,
            decimals as u32,
            true,
            me.unsigned_flag,
            0,
            "",
        );
        let field = created.make_field(FieldPlace {
            offset: 1,
            null_offset: 0,
            null_bit: 0,
            blob_index: 0,
        })?;
        let row = Record::new(1 + field.pack_length() as usize, 0);
        Some(DistinctValues {
            field,
            row: RefCell::new(row),
            decimals: RefCell::default(),
            reals: RefCell::default(),
        })
    }

    fn clear(&self) {
        self.decimals.borrow_mut().clear();
        self.reals.borrow_mut().clear();
    }

    fn turned(v: f64) -> u64 {
        let bits = (v + 0.0).to_bits();
        if v < 0.0 { !bits } else { bits | 1 << 63 }
    }

    fn real_of(turned: u64) -> f64 {
        f64::from_bits(if turned >> 63 == 0 {
            !turned
        } else {
            turned & !(1 << 63)
        })
    }

    /// Takes the value in; a decimal that is new comes back.
    fn add(&self, cx: &mut EvalContext, arg: ItemId) -> Val<MyDecimal> {
        let mut row = self.row.borrow_mut();
        let check = std::mem::replace(&mut cx.thd.check_for_truncated_fields, CheckFields::Warn);
        let _ = cx.save_in_field(arg, &self.field, Place::Row(&mut row), Saving::default());
        cx.thd.check_for_truncated_fields = check;
        cx.thd.check_error()?;
        if self.field.is_null(&row) {
            return Ok(None);
        }
        if self.field.field_type() == FieldType::Double {
            let value = self.field.val_real(cx.thd, &row)?;
            self.reals.borrow_mut().insert(DistinctValues::turned(value));
            return Ok(None);
        }
        if self.decimals.borrow_mut().insert(row.buf[1..].into()) {
            return self.field.val_decimal(cx.thd, &row).map(Some);
        }
        Ok(None)
    }
}

/// `SUM` and `AVG`
#[derive(Clone, Default)]
pub struct ItemSumSum {
    is_avg: bool,
    distinct: Option<DistinctValues>,
    is_distinct: bool,
    gets_distinct: Cell<bool>,
    /// `div_precision_increment`
    prec_increment: u32,
    sum: Cell<f64>,
    dec_sum: Cell<MyDecimal>,
    /// How many values were not NULL.
    count: Cell<u64>,
}

impl ItemSumSum {
    pub fn sum(distinct: bool) -> ItemSumSum {
        ItemSumSum {
            is_distinct: distinct,
            ..Default::default()
        }
    }
    pub fn avg(distinct: bool) -> ItemSumSum {
        ItemSumSum {
            is_avg: true,
            ..ItemSumSum::sum(distinct)
        }
    }

    fn add_decimal(&self, cx: &mut EvalContext, v: &MyDecimal) {
        let mut sum = MyDecimal::default();
        my_decimal_add(cx.thd, E_DEC_FATAL_ERROR, &mut sum, v, &self.dec_sum.get());
        self.dec_sum.set(sum);
        self.count.set(self.count.get() + 1);
    }

    /// `Aggregator_distinct`, if it is not `Aggregator_simple` that has to add up the values.
    fn aggregator(&self) -> Option<&DistinctValues> {
        self.distinct.as_ref().filter(|_| !self.gets_distinct.get())
    }

    /// Sum and number of the values, once all rows are in (`endup`).
    fn reals(&self) -> (f64, u64) {
        match self.aggregator() {
            Some(d) => {
                let reals = d.reals.borrow();
                (
                    reals
                        .iter()
                        .map(|&v| DistinctValues::real_of(v))
                        .fold(0.0, |a, b| a + b),
                    reals.len() as u64,
                )
            }
            None => (self.sum.get(), self.count.get()),
        }
    }
}

impl SumImpl for ItemSumSum {
    fn boxed_clone(&self) -> Box<dyn SumImpl> {
        Box::new(self.clone())
    }
    fn in_field(&self) -> Option<&dyn SumField> {
        Some(self)
    }
    fn func_name(&self) -> &'static str {
        if self.is_avg { "avg" } else { "sum" }
    }
    fn functype(&self) -> Sumfunctype {
        match (self.is_avg, self.is_distinct) {
            (false, false) => Sumfunctype::Sum,
            (false, true) => Sumfunctype::SumDistinct,
            (true, false) => Sumfunctype::Avg,
            (true, true) => Sumfunctype::AvgDistinct,
        }
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Double)?;
        cx.reject_args(self.func_name(), args, FieldType::Vector)?;
        cx.reject_args(self.func_name(), args, FieldType::Geometry)?;
        me.nullable = true;
        self.prec_increment = cx.thd.variables.div_precision_increment as u32;
        let arg = &cx.items[args[0]];
        let is_decimal = arg.numeric_context_result_type() != ItemResult::Real;
        if is_decimal {
            let precision = arg.decimal_precision() + DECIMAL_LONGLONG_DIGITS as u32;
            me.set_data_type_decimal(precision.min(crate::DECIMAL_MAX_PRECISION), arg.base.decimals);
        } else {
            me.set_data_type_double();
            if arg.base.decimals != DECIMAL_NOT_SPECIFIED {
                me.decimals = arg.base.decimals;
                me.max_length = me.float_length(me.decimals);
            }
        }
        if self.is_avg && is_decimal {
            let precision = (arg.decimal_precision() + self.prec_increment).min(crate::DECIMAL_MAX_PRECISION);
            let scale = (arg.base.decimals as u32 + self.prec_increment).min(DECIMAL_MAX_SCALE);
            me.set_data_type_decimal(precision, scale as u8);
        } else if self.is_avg && me.decimals != DECIMAL_NOT_SPECIFIED {
            me.decimals = (me.decimals as u32 + self.prec_increment).min(DECIMAL_NOT_SPECIFIED as u32) as u8;
            me.max_length = me.float_length(me.decimals);
        }
        if self.is_distinct {
            self.distinct = DistinctValues::new(me);
        }
        Ok(())
    }
    fn clear(&self) {
        self.sum.set(0.0);
        self.dec_sum.set(MyDecimal::default());
        self.count.set(0);
        if let Some(d) = &self.distinct {
            d.clear();
        }
    }
    fn set_aggregator(&self, need_distinct: bool) {
        self.gets_distinct.set(!need_distinct);
    }
    fn add(&self, cx: &mut EvalContext, me: &ItemBase, sum: &ItemSum) -> Result<(), Reported> {
        let arg = sum.args[0];
        if let Some(d) = self.aggregator() {
            if let Some(v) = d.add(cx, arg)? {
                self.add_decimal(cx, &v);
            }
        } else if me.result_type() == ItemResult::Decimal {
            if let Some(v) = cx.val_decimal(arg)? {
                self.add_decimal(cx, &v);
            }
        } else if let Some(v) = cx.val_real(arg)? {
            self.sum.set(self.sum.get() + v);
            self.count.set(self.count.get() + 1);
        }
        Ok(())
    }
    fn value(&self, cx: &mut EvalContext, me: &ItemBase) -> Result<CachedValue, Reported> {
        if me.result_type() != ItemResult::Decimal {
            let (sum, count) = self.reals();
            return Ok(match count {
                0 => CachedValue::Null,
                _ if self.is_avg => CachedValue::Real(sum / count as f64),
                _ => CachedValue::Real(sum),
            });
        }
        let count = self.count.get();
        if count == 0 {
            return Ok(CachedValue::Null);
        }
        let mut value = self.dec_sum.get();
        if self.is_avg {
            let divisor = cx.int_to_decimal(count as i64, false);
            let increment = self.prec_increment as i32;
            my_decimal_div(
                cx.thd,
                E_DEC_FATAL_ERROR,
                &mut value,
                &self.dec_sum.get(),
                &divisor,
                increment,
            );
        }
        Ok(CachedValue::Decimal(value))
    }
    // An average is divided as a double here, not taken from the decimal.
    fn val_real(&self, cx: &mut EvalContext, me: &ItemBase) -> Val<f64> {
        if self.is_avg && me.result_type() == ItemResult::Decimal {
            let count = self.count.get();
            return Ok((count > 0).then(|| my_decimal2double(&self.dec_sum.get()) / count as f64));
        }
        Ok(self.value(cx, me)?.to_real(cx, me))
    }
    fn val_int(&self, cx: &mut EvalContext, me: &ItemBase, sum: &ItemSum) -> Val<i64> {
        if !self.is_avg && me.result_type() == ItemResult::Decimal {
            return self.value(cx, me)?.to_int(cx, me);
        }
        let Some(v) = self.val_real(cx, me)? else {
            return Ok(None);
        };
        round_to_i64(v)
            .map(Some)
            .ok_or_else(|| raise_sum_overflow(cx, me, sum, "BIGINT"))
    }
}

/// `VARIANCE`, `VAR_SAMP`, `STD`, `STDDEV_SAMP`
#[derive(Clone)]
pub struct ItemSumVariance {
    is_sample: bool,
    is_std: bool,
    count: Cell<u64>,
    recurrence_m: Cell<f64>,
    recurrence_s: Cell<f64>,
}

impl ItemSumVariance {
    pub fn new(is_std: bool, is_sample: bool) -> ItemSumVariance {
        ItemSumVariance {
            is_sample,
            is_std,
            count: Cell::new(0),
            recurrence_m: Cell::new(0.0),
            recurrence_s: Cell::new(0.0),
        }
    }
}

impl SumImpl for ItemSumVariance {
    fn boxed_clone(&self) -> Box<dyn SumImpl> {
        Box::new(self.clone())
    }
    fn in_field(&self) -> Option<&dyn SumField> {
        Some(self)
    }
    fn func_name(&self) -> &'static str {
        match (self.is_std, self.is_sample) {
            (false, false) => "variance",
            (false, true) => "var_samp",
            (true, false) => "std",
            (true, true) => "stddev_samp",
        }
    }
    fn functype(&self) -> Sumfunctype {
        if self.is_std {
            Sumfunctype::Std
        } else {
            Sumfunctype::Variance
        }
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Newdecimal)?;
        me.nullable = true;
        me.set_data_type_double();
        cx.reject_args(self.func_name(), args, FieldType::Vector)?;
        cx.reject_args(self.func_name(), args, FieldType::Geometry)
    }
    fn clear(&self) {
        self.count.set(0);
    }
    /// `variance_fp_recurrence_next`: Welford's recurrence, which loses no digits.
    fn add(&self, cx: &mut EvalContext, me: &ItemBase, sum: &ItemSum) -> Result<(), Reported> {
        let Some(nr) = cx.val_real(sum.args[0])? else {
            return Ok(());
        };
        let count = self.count.get() + 1;
        self.count.set(count);
        let (m, s) = if count == 1 {
            (nr, 0.0)
        } else {
            let before = self.recurrence_m.get();
            let m = before + (nr - before) / count as f64;
            (m, self.recurrence_s.get() + (nr - before) * (nr - m))
        };
        if !m.is_finite() || !s.is_finite() {
            return Err(raise_sum_overflow(cx, me, sum, "DOUBLE"));
        }
        self.recurrence_m.set(m);
        self.recurrence_s.set(s);
        Ok(())
    }
    fn value(&self, _cx: &mut EvalContext, _me: &ItemBase) -> Result<CachedValue, Reported> {
        let count = self.count.get();
        if count <= self.is_sample as u64 {
            return Ok(CachedValue::Null);
        }
        let variance = match count {
            1 => 0.0,
            _ => self.recurrence_s.get() / (count - self.is_sample as u64) as f64,
        };
        Ok(CachedValue::Real(if self.is_std { variance.sqrt() } else { variance }))
    }
}

/// `MIN` and `MAX`: `Item_sum_hybrid`
#[derive(Clone)]
pub struct ItemSumHybrid {
    is_min: bool,
    /// `value`, `arg_cache`, and how they compare; `None` until it is resolved. The caches are read in the type of the argument.
    cmp: Option<(ItemId, ItemId, ArgComparator)>,
    /// `!null_value`
    has_value: Cell<bool>,
}

impl ItemSumHybrid {
    pub fn new(is_min: bool) -> ItemSumHybrid {
        ItemSumHybrid {
            is_min,
            cmp: None,
            has_value: Cell::new(false),
        }
    }

    /// The cache that holds the value; `None`: it is NULL.
    fn best(&self) -> Option<ItemId> {
        let (value, ..) = self.cmp.as_ref().expect("it is resolved");
        self.has_value.get().then_some(*value)
    }
}

fn cell_of(items: &Items, cache: ItemId) -> &RefCell<Option<CachedValue>> {
    match &items[cache].kind {
        ItemKind::Cache(c) => &c.value,
        _ => unreachable!("the function made it"),
    }
}

impl SumImpl for ItemSumHybrid {
    fn boxed_clone(&self) -> Box<dyn SumImpl> {
        Box::new(self.clone())
    }
    fn make_unique(&self, cx: &mut ResolveContext, args: &mut [ItemId]) -> Result<Box<dyn SumImpl>, Reported> {
        // Its values lie in items.
        let mut new = ItemSumHybrid::new(self.is_min);
        new.resolve_type(cx, &mut ItemBase::default(), args)?;
        Ok(Box::new(new))
    }
    fn in_field(&self) -> Option<&dyn SumField> {
        Some(self)
    }
    fn func_name(&self) -> &'static str {
        if self.is_min { "min" } else { "max" }
    }
    fn functype(&self) -> Sumfunctype {
        if self.is_min {
            Sumfunctype::Min
        } else {
            Sumfunctype::Max
        }
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Varchar)?;
        let (mut value, mut arg_cache) = (cx.items.new_cache(args[0]), cx.items.new_cache(args[0]));
        let cmp = ArgComparator::new(cx, self.func_name(), &mut arg_cache, &mut value)?;
        self.cmp = Some((value, arg_cache, cmp));
        me.nullable = true;
        cx.reject_args(self.func_name(), args, FieldType::Geometry)?;
        cx.reject_args(self.func_name(), args, FieldType::Vector)?;
        me.set_data_type_from_item(cx.base(cx.items.real_item(args[0])));
        Ok(())
    }
    fn clear(&self) {
        self.has_value.set(false);
    }
    fn add(&self, cx: &mut EvalContext, _me: &ItemBase, sum: &ItemSum) -> Result<(), Reported> {
        let (value, arg_cache, cmp) = self.cmp.as_ref().expect("it is resolved");
        let items = cx.items;
        let v = cx.value_to_cache(sum.args[0], &items[*arg_cache].base)?;
        if matches!(v, CachedValue::Null) {
            return Ok(());
        }
        let arg_cell = cell_of(items, *arg_cache);
        *arg_cell.borrow_mut() = Some(v);
        if self.has_value.get() {
            let order = cmp.compare(cx, Functype::Unknown, false, *arg_cache, *value)?;
            let better = if self.is_min { Ordering::Less } else { Ordering::Greater };
            if order != Some(better) {
                return Ok(());
            }
        }
        // The old best goes where the next row will be put.
        cell_of(items, *value).swap(arg_cell);
        self.has_value.set(true);
        Ok(())
    }
    fn value(&self, cx: &mut EvalContext, _me: &ItemBase) -> Result<CachedValue, Reported> {
        let held = self.best().map(|value| cell_of(cx.items, value).borrow().clone());
        Ok(held.flatten().unwrap_or(CachedValue::Null))
    }
    fn val_int(&self, cx: &mut EvalContext, _me: &ItemBase, _sum: &ItemSum) -> Val<i64> {
        self.best().map_or(Ok(None), |value| cx.val_int(value))
    }
    fn val_real(&self, cx: &mut EvalContext, _me: &ItemBase) -> Val<f64> {
        self.best().map_or(Ok(None), |value| cx.val_real(value))
    }
    fn val_decimal(&self, cx: &mut EvalContext, _me: &ItemBase) -> Val<MyDecimal> {
        self.best().map_or(Ok(None), |value| cx.val_decimal(value))
    }
    fn val_str(&self, cx: &mut EvalContext, _me: &ItemBase, out: &mut SqlString) -> Val<()> {
        self.best().map_or(Ok(None), |value| cx.val_str(value, out))
    }
    fn val_date(&self, cx: &mut EvalContext, _me: &ItemBase, flags: u32) -> Val<DateVal> {
        self.best().map_or(Ok(None), |value| cx.val_date(value, flags))
    }
    fn val_datetime(&self, cx: &mut EvalContext, _me: &ItemBase, flags: u32) -> Val<DatetimeVal> {
        self.best().map_or(Ok(None), |value| cx.val_datetime(value, flags))
    }
    fn val_time(&self, cx: &mut EvalContext, _me: &ItemBase) -> Val<TimeVal> {
        self.best().map_or(Ok(None), |value| cx.val_time(value))
    }
    fn keep_field_type(&self) -> bool {
        true
    }
}

/// `BIT_AND`, `BIT_OR`, `BIT_XOR`: `Item_sum_bit`
#[derive(Clone)]
pub struct ItemSumBit {
    op: BitOp,
    bits: Cell<u64>,
    /// `value_buff`: the bytes of a group of binary strings; `None`: it had none yet.
    value: RefCell<Option<Vec<u8>>>,
}

/// `CONVERT_IF_BIGGER_TO_BLOB - 1`
const LONGEST_BIT_OPERAND: u32 = 511;

impl ItemSumBit {
    /// `op`: And, Or or Xor.
    pub fn new(op: BitOp) -> ItemSumBit {
        ItemSumBit {
            op,
            bits: Cell::new(0),
            value: RefCell::new(None),
        }
    }

    /// `reset_bits`: what a group without values has.
    fn reset_bits(&self) -> u64 {
        if self.op == BitOp::And { !0 } else { 0 }
    }

    fn apply(&self, a: u64, b: u64) -> u64 {
        match self.op {
            BitOp::And => a & b,
            BitOp::Or => a | b,
            _ => a ^ b,
        }
    }

    fn text(&self, me: &ItemBase) -> SqlString {
        let value = self.value.borrow();
        let bytes = value
            .clone()
            .unwrap_or_else(|| vec![self.reset_bits() as u8; me.max_length as usize - 1]);
        SqlString::from_vec(bytes, my_charset_bin)
    }
}

impl SumImpl for ItemSumBit {
    fn boxed_clone(&self) -> Box<dyn SumImpl> {
        Box::new(self.clone())
    }
    fn in_field(&self) -> Option<&dyn SumField> {
        Some(self)
    }
    fn func_name(&self) -> &'static str {
        match self.op {
            BitOp::And => "bit_and",
            BitOp::Or => "bit_or",
            _ => "bit_xor",
        }
    }
    fn functype(&self) -> Sumfunctype {
        Sumfunctype::SumBit
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.reject_args(self.func_name(), args, FieldType::Vector)?;
        if cx.base(args[0]).data_type == FieldType::Invalid {
            let to = TypeProperties {
                data_type: FieldType::Varchar,
                unsigned_flag: false,
                collation: DTCollation::new(my_charset_bin, Derivation::Coercible),
            };
            cx.propagate_type(args[0], to)?;
            cx.items[args[0]].base.max_length = LONGEST_BIT_OPERAND;
        }
        if cx.items.bit_func_returns_binary(args[0], None) {
            let length = cx.base(args[0]).max_length;
            if length > LONGEST_BIT_OPERAND {
                let args = [self.func_name().into()];
                return Err(cx
                    .thd
                    .my_error(errors::ER_INVALID_BITWISE_AGGREGATE_OPERANDS_SIZE, &args));
            }
            me.max_length = length + 1;
            me.data_type = FieldType::Varchar;
        } else {
            me.max_length = 21;
            me.data_type = FieldType::Longlong;
        }
        me.nullable = false;
        me.decimals = 0;
        me.unsigned_flag = true;
        cx.reject_args(self.func_name(), args, FieldType::Geometry)
    }
    fn clear(&self) {
        self.bits.set(self.reset_bits());
        *self.value.borrow_mut() = None;
    }
    fn add(&self, cx: &mut EvalContext, me: &ItemBase, sum: &ItemSum) -> Result<(), Reported> {
        if me.result_type() == ItemResult::Int {
            if let Some(v) = cx.val_int(sum.args[0])? {
                self.bits.set(self.apply(self.bits.get(), v as u64));
            }
            return Ok(());
        }
        let mut buf = Buf::new();
        if cx.val_str(sum.args[0], &mut buf)?.is_none() {
            return Ok(());
        }
        let mut value = self.value.borrow_mut();
        match &mut *value {
            None => *value = Some(buf.as_bytes().to_vec()),
            Some(v) if v.len() != buf.len() => {
                let args = [self.func_name().into()];
                return Err(cx.thd.my_error(errors::ER_INVALID_BITWISE_OPERANDS_SIZE, &args));
            }
            Some(v) => {
                for (v, &b) in v.iter_mut().zip(buf.as_bytes()) {
                    *v = self.apply(*v as u64, b as u64) as u8;
                }
            }
        }
        Ok(())
    }
    fn value(&self, _cx: &mut EvalContext, me: &ItemBase) -> Result<CachedValue, Reported> {
        Ok(match me.result_type() {
            ItemResult::Int => CachedValue::Int(self.bits.get() as i64),
            _ => CachedValue::String(self.text(me)),
        })
    }
    // Bytes that are no number are read without a warning.
    fn val_int(&self, cx: &mut EvalContext, me: &ItemBase, _sum: &ItemSum) -> Val<i64> {
        Ok(Some(match me.result_type() {
            ItemResult::Int => self.bits.get() as i64,
            _ => cx.string_to_int(&self.text(me), false, -1),
        }))
    }
    fn val_real(&self, cx: &mut EvalContext, me: &ItemBase) -> Val<f64> {
        Ok(Some(match me.result_type() {
            ItemResult::Int => self.bits.get() as f64,
            _ => cx.string_to_double(&self.text(me), false),
        }))
    }
}

/// A row that GROUP_CONCAT keeps until the group is complete.
#[derive(Clone)]
struct ConcatRow {
    text: Vec<u8>,
    /// What it is sorted by.
    keys: SmallVec<CachedValue, 2>,
}

/// `GROUP_CONCAT`: the first arguments are joined, those behind them it is ordered by.
#[derive(Clone)]
pub struct ItemFuncGroupConcat {
    /// `m_field_arg_count`
    fields: usize,
    /// For each argument of ORDER BY whether it is DESC, and which argument it is: a position names one of the first.
    order: Vec<(bool, usize)>,
    distinct: bool,
    separator: SqlString,
    group_concat_max_len: usize,
    /// `None` is NULL: no row yet.
    result: RefCell<Option<SqlString>>,
    seen: RefCell<HashSet<Box<[u8]>>>,
    rows: RefCell<Vec<ConcatRow>>,
    /// Of all groups of the statement: the warning names a row by it.
    row_count: Cell<u32>,
    /// `warning_for_row`: it has been cut; the rest of the group is left out.
    is_cut: Cell<bool>,
}

impl ItemFuncGroupConcat {
    /// `fields` arguments to join, and as many to order by as `order` has; `true` is DESC.
    pub fn new(fields: usize, order: &[bool], distinct: bool, separator: SqlString) -> ItemFuncGroupConcat {
        ItemFuncGroupConcat {
            fields,
            order: order.iter().enumerate().map(|(i, &desc)| (desc, fields + i)).collect(),
            distinct,
            separator,
            group_concat_max_len: 0,
            result: RefCell::default(),
            seen: RefCell::default(),
            rows: RefCell::default(),
            row_count: Cell::new(0),
            is_cut: Cell::new(false),
        }
    }

    /// `dump_leaf_key`: another row behind the result.
    fn append(&self, cx: &mut EvalContext, cs: &'static CharsetInfo, text: &[u8]) -> Result<(), Reported> {
        let mut result = self.result.borrow_mut();
        let old_length = result.as_ref().map_or(0, SqlString::len);
        match &mut *result {
            Some(r) => r.append(self.separator.as_bytes()),
            None => *result = Some(SqlString::from_bytes(b"", cs)),
        }
        let r = result.as_mut().expect("just made");
        r.append(text);
        self.row_count.set(self.row_count.get() + 1);
        if r.len() > self.group_concat_max_len {
            let kept = &r.as_bytes()[old_length.min(self.group_concat_max_len)..self.group_concat_max_len];
            let length = old_length + cs.well_formed_len(kept, usize::MAX).0;
            r.truncate(length);
            self.is_cut.set(true);
            let args = [self.row_count.get().into()];
            cx.thd
                .push_warning(Severity::Warning, errors::ER_CUT_VALUE_GROUP_CONCAT, &args);
            cx.thd.check_error()?;
        }
        Ok(())
    }

    /// The arguments that rows are sorted by, and whether each is DESC. DISTINCT without ORDER BY gives the order of the values.
    fn sorted_by(&self) -> SmallVec<(bool, usize), 4> {
        if self.order.is_empty() && self.distinct {
            return (0..self.fields).map(|i| (false, i)).collect();
        }
        self.order.iter().copied().collect()
    }

    /// What a row is sorted by: ENUM and SET by number, a constant by nothing.
    fn sort_value(&self, cx: &mut EvalContext, id: ItemId, value: &CachedValue) -> Result<CachedValue, Reported> {
        if cx.items[id].base.const_item() {
            return Ok(CachedValue::Null);
        }
        let numbered = |f: &Field| matches!(f.kind, FieldKind::Enum { .. } | FieldKind::Set { .. });
        if cx.items.field_of(id).is_some_and(numbered) {
            return Ok(CachedValue::Int(cx.val_int(id)?.unwrap_or(0)));
        }
        Ok(match (value, cx.items[id].result_type()) {
            // Without a sign: turned so that it orders as one that has it.
            (CachedValue::Int(v), _) if cx.items[id].base.unsigned_flag => CachedValue::Int(v ^ i64::MIN),
            (CachedValue::Null, ItemResult::Int) if cx.items[id].base.unsigned_flag => CachedValue::Int(i64::MIN),
            _ => value.clone(),
        })
    }

    /// Puts the rows that were kept behind each other.
    fn finish(&self, cx: &mut EvalContext, me: &ItemBase) -> Result<(), Reported> {
        let mut rows = std::mem::take(&mut *self.rows.borrow_mut());
        let by = self.sorted_by();
        // The tree puts a row before those it is equal to.
        rows.reverse();
        rows.sort_by(|a, b| {
            let keys = a.keys.iter().zip(&b.keys).zip(&by);
            keys.map(|((a, b), (desc, _))| {
                let order = compare_stored(a, b);
                if *desc { order.reverse() } else { order }
            })
            .find(|o| o.is_ne())
            .unwrap_or(Ordering::Equal)
        });
        for row in rows {
            if self.is_cut.get() {
                break;
            }
            self.append(cx, me.collation.collation, &row.text)?;
        }
        Ok(())
    }
}

/// The bytes of a JSON column. A document too large for one has none.
fn stored_json(value: &JsonDom) -> Vec<u8> {
    let mut bytes = Vec::new();
    let _ = json::JsonRef::Dom(value).to_binary(&mut bytes);
    bytes
}

/// `Field::cmp` of two values of one column; NULL has the bytes of an empty value there.
fn compare_stored(a: &CachedValue, b: &CachedValue) -> Ordering {
    use CachedValue::*;
    match (a, b) {
        (Null, Null) => Ordering::Equal,
        (Null, b) => compare_stored(b, a).reverse(),
        // `Field_blob::cmp`: by the bytes that are stored, not by what they mean.
        (Json(a), Json(b)) => stored_json(a).cmp(&stored_json(b)),
        (Json(_), _) => Ordering::Greater,
        (Int(a), b) => a.cmp(&if let Int(b) = b { *b } else { 0 }),
        (Real(a), b) => a.total_cmp(&if let Real(b) = b { *b } else { 0.0 }),
        (Decimal(a), Decimal(b)) => my_decimal_cmp(a, b),
        (Decimal(a), _) => my_decimal_cmp(a, &MyDecimal::default()),
        (String(a), String(b)) => strings::sortcmp(a, b, a.charset()).cmp(&0),
        (String(a), _) => a.charset().strnncollsp(a.as_bytes(), b"").cmp(&0),
        (Date(a), b) => a
            .for_comparison()
            .cmp(&if let Date(b) = b { b.for_comparison() } else { 0 }),
        (Time(a), b) => a.for_comparison().cmp(&if let Time(b) = b {
            b.for_comparison()
        } else {
            TimeVal::default().for_comparison()
        }),
        (Datetime(a), b) => {
            let other = if let Datetime(b) = b {
                TIME_to_longlong_datetime_packed(b)
            } else {
                0
            };
            TIME_to_longlong_datetime_packed(a).cmp(&other)
        }
    }
}

impl SumImpl for ItemFuncGroupConcat {
    fn boxed_clone(&self) -> Box<dyn SumImpl> {
        Box::new(self.clone())
    }
    fn func_name(&self) -> &'static str {
        "group_concat"
    }
    fn string_field_length(&self, me: &ItemBase) -> Option<u32> {
        let cs = me.collation.collation;
        let max_chars = self.group_concat_max_len as u64 / u64::from(cs.mbminlen);
        let length = max_chars * u64::from(cs.mbmaxlen);
        Some(length.min(u32::MAX.into()) as u32)
    }
    fn functype(&self) -> Sumfunctype {
        Sumfunctype::GroupConcat
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        me.nullable = true;
        self.row_count.set(0);
        cx.param_type_is_default(args, FieldType::Varchar)?;
        me.collation = cx.agg_for_string_result("group_concat", &mut args[..self.fields])?;
        let cs = me.collation.collation;
        let max_len = cx.thd.variables.group_concat_max_len.min(u32::MAX as u64) as u32;
        self.group_concat_max_len = max_len as usize;
        let max_chars = max_len / cs.mbminlen;
        if max_chars > LONGEST_BIT_OPERAND + 1 {
            me.set_data_type_blob(FieldType::LongBlob, max_chars.saturating_mul(cs.mbmaxlen));
        } else {
            me.set_data_type_string_32(max_chars);
        }
        if self.separator.needs_conversion(Some(cs)) {
            let mut converted = SqlString::default();
            converted.copy_converted(self.separator.as_bytes(), self.separator.charset(), cs);
            self.separator = converted;
        }
        // `setup_order`: a number is the position of one of the values.
        for (_, arg) in &mut self.order {
            let item = &cx.items[args[*arg]];
            if let ItemKind::Literal(Literal {
                value: CachedValue::Int(position),
                typed: false,
                ..
            }) = item.kind
            {
                if position < 1 || position as u64 > self.fields as u64 {
                    let name = position.to_string();
                    let args = [name.as_str().into(), "order clause".into()];
                    return Err(cx.thd.my_error(errors::ER_BAD_FIELD_ERROR, &args));
                }
                *arg = position as usize - 1;
            }
        }
        Ok(())
    }
    fn clear(&self) {
        *self.result.borrow_mut() = None;
        self.seen.borrow_mut().clear();
        self.rows.borrow_mut().clear();
        self.is_cut.set(false);
    }
    fn add(&self, cx: &mut EvalContext, me: &ItemBase, sum: &ItemSum) -> Result<(), Reported> {
        let items = cx.items;
        let by = self.sorted_by();
        // Each is evaluated once, so that a warning comes once.
        let mut order_values: SmallVec<CachedValue, 4> = SmallVec::new();
        for &arg in &sum.args[self.fields..] {
            let value = cx.val_native(arg)?;
            // A column stands in the temporary table once.
            if !sum.args[..self.fields].iter().any(|&field| items.eq(field, arg)) {
                check_copied_date(cx, arg, &value)?;
            }
            order_values.push(value);
        }
        let mut keys: SmallVec<CachedValue, 2> = by.iter().map(|_| CachedValue::Null).collect();
        for (key, &(_, arg)) in keys.iter_mut().zip(&by) {
            if arg >= self.fields {
                *key = self.sort_value(cx, sum.args[arg], &order_values[arg - self.fields])?;
            }
        }
        let (mut text, mut value) = (Buf::new(), Buf::new());
        text.set_charset(me.collation.collation);
        let mut distinct = Vec::new();
        let mut has_null = false;
        for (i, &arg) in sum.args[..self.fields].iter().enumerate() {
            let base = &items[arg].base;
            if by.is_empty() && !base.is_temporal() {
                has_null |= cx.val_str(arg, &mut value)?.is_none();
            } else {
                let native = cx.val_native(arg)?;
                check_copied_date(cx, arg, &native)?;
                match &native {
                    CachedValue::Null => has_null = true,
                    // A column has its own text: a YEAR, or a number that is filled up with zeros.
                    _ if items.field_of(arg).is_some() => {
                        cx.val_str(arg, &mut value)?;
                    }
                    CachedValue::Decimal(v) => cx.decimal_to_string(v, base.decimals, my_charset_numeric, &mut value),
                    CachedValue::Real(v)
                        if base.data_type == FieldType::Float && base.decimals == DECIMAL_NOT_SPECIFIED =>
                    {
                        real_to_string(*v, FieldType::Float, &mut value);
                    }
                    _ => {
                        native.write(cx, base, &mut value);
                    }
                }
                for (key, _) in keys.iter_mut().zip(&by).filter(|(_, (_, by))| *by == i) {
                    *key = self.sort_value(cx, arg, &native)?;
                }
                match &native {
                    _ if !self.distinct || base.const_item() => {}
                    CachedValue::Json(v) => distinct.extend(stored_json(v)),
                    native => distinct_key(cx, base, native, &mut distinct),
                }
            }
            if !has_null {
                text.append_converted(value.as_bytes(), value.charset());
            }
        }
        if has_null || self.distinct && !self.seen.borrow_mut().insert(distinct.into()) {
            return Ok(());
        }
        if !by.is_empty() {
            let text = text.as_bytes().to_vec();
            self.rows.borrow_mut().push(ConcatRow { text, keys });
        } else if !self.is_cut.get() {
            self.append(cx, me.collation.collation, text.as_bytes())?;
        }
        Ok(())
    }
    fn value(&self, cx: &mut EvalContext, me: &ItemBase) -> Result<CachedValue, Reported> {
        if !self.rows.borrow().is_empty() {
            self.finish(cx, me)?;
        }
        let result = self.result.borrow();
        Ok(result.clone().map_or(CachedValue::Null, CachedValue::String))
    }
    fn val_int(&self, cx: &mut EvalContext, me: &ItemBase, _sum: &ItemSum) -> Val<i64> {
        Ok(match self.value(cx, me)? {
            CachedValue::String(s) => Some(cx.string_to_int(&s, false, -1)),
            _ => None,
        })
    }
    fn print(&self, p: &mut Printer, sum: &ItemSum) {
        p.text("group_concat(");
        if self.distinct {
            p.text("distinct ");
        }
        p.args(&sum.args[..self.fields]);
        for (i, (&(desc, _), &arg)) in self.order.iter().zip(&sum.args[self.fields..]).enumerate() {
            p.text(if i == 0 { " order by " } else { "," });
            p.item(arg);
            p.text(if desc { " DESC" } else { " ASC" });
        }
        p.text(" separator '");
        p.escaped(&self.separator);
        p.text("')");
    }
}

/// `Item_sum_json_array`, `Item_sum_json_object`: `JSON_ARRAYAGG(value)`, `JSON_OBJECTAGG(key, value)`.
#[derive(Clone)]
pub struct ItemSumJson {
    is_object: bool,
    /// `m_wrapper`; `None`: the group has no rows, and the value is NULL.
    gathered: RefCell<Option<Arc<JsonDom>>>,
}

impl ItemSumJson {
    pub fn new(is_object: bool) -> ItemSumJson {
        ItemSumJson {
            is_object,
            gathered: RefCell::default(),
        }
    }
}

impl SumImpl for ItemSumJson {
    fn boxed_clone(&self) -> Box<dyn SumImpl> {
        Box::new(self.clone())
    }
    fn func_name(&self) -> &'static str {
        if self.is_object {
            "json_objectagg"
        } else {
            "json_arrayagg"
        }
    }
    fn functype(&self) -> Sumfunctype {
        if self.is_object {
            Sumfunctype::JsonObjectagg
        } else {
            Sumfunctype::JsonArrayagg
        }
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Varchar)?;
        cx.reject_args(self.func_name(), args, FieldType::Geometry)?;
        cx.reject_args(self.func_name(), args, FieldType::Vector)?;
        me.set_data_type_json();
        me.nullable = true;
        Ok(())
    }
    fn clear(&self) {
        *self.gathered.borrow_mut() = None;
    }
    fn add(&self, cx: &mut EvalContext, _me: &ItemBase, sum: &ItemSum) -> Result<(), Reported> {
        let mut gathered = self.gathered.borrow_mut();
        if self.is_object {
            let key = cx.json_member_name(sum.args[0])?;
            let value = cx.json_atom_or_null(sum.args[1], self.func_name())?;
            let object = gathered.get_or_insert_with(|| Arc::new(JsonDom::Object(JsonObject::default())));
            if let JsonDom::Object(object) = Arc::make_mut(object) {
                object.add(key, value);
            }
        } else {
            let value = cx.json_atom_or_null(sum.args[0], self.func_name())?;
            if let JsonDom::Array(array) =
                Arc::make_mut(gathered.get_or_insert_with(|| Arc::new(JsonDom::Array(Vec::new()))))
            {
                array.push(value);
            }
        }
        Ok(())
    }
    fn value(&self, _: &mut EvalContext, _: &ItemBase) -> Result<CachedValue, Reported> {
        Ok(self
            .gathered
            .borrow()
            .clone()
            .map_or(CachedValue::Null, CachedValue::Json))
    }
}
