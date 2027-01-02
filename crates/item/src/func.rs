// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_func.h, sql/item_func.cc.

//! What all functions have in common. A new function is a type with [`FuncImpl`] in the file its C++ class stands in, and a line in the
//! name table (`item_create.rs`). It says which class of MySQL's it derives from (`base`) and implements the one operation in which that
//! class computes: `Base::Int` (`Item_int_func`) means `int_op`, and `val_real`, `val_str` and the others are derived from it here, by
//! the rules of that class. A function that overrides one of these in MySQL overrides it here.

use crate::eval::{int_as_double, round_to_i64};
use crate::*;
use handler::{Field, FieldType, ItemResult, json_to_string};
use session::Reported;
use smallvec::SmallVec;

/// `Item_func`: what every function has. `imp` is what differs.
pub struct ItemFunc {
    pub args: SmallVec<ItemId, 3>,
    pub imp: Box<dyn FuncImpl>,
}

/// The class of MySQL's that a function derives from: in what it computes, and so how its other values come about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Base {
    /// `Item_int_func`, `Item_bool_func`
    Int,
    /// `Item_real_func`
    Real,
    /// `Item_str_func`
    Str,
    /// `Item_decimal_…`: `decimal_op`
    Decimal,
    /// `Item_date_func`, `Item_time_func`, `Item_datetime_func`
    Date,
    Time,
    Datetime,
    /// `Item_json_func`
    Json,
    /// `Item_func_numhybrid`: in what `resolve_type` chose, which is the result type of its data type.
    Numhybrid,
}

/// How a function stands in the text of a query (`print`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notation {
    /// `name(a,b)`
    Call,
    /// `(a name b)`: `print_op`
    Operator,
}

macro_rules! no_op {
    ($self:ident, $op:literal) => {
        unreachable!("{} has no {}", $self.func_name(), $op)
    };
}

/// A function: MySQL's `Item_func_…` without what `Item_func` does for all of them.
///
/// `me` is the function's own base, `args` its arguments. A value function is only called on a resolved item. What a function remembers
/// from row to row lies in cells of its own.
pub trait FuncImpl: Send {
    /// As it is printed: `length`, `+`, …
    fn func_name(&self) -> &'static str;
    fn functype(&self) -> Functype {
        Functype::Unknown
    }
    fn base(&self) -> Base;
    fn notation(&self) -> Notation {
        Notation::Call
    }

    /// What the constructor sets. The base class sets its type first: see `Item::func`.
    fn init(&mut self, _me: &mut ItemBase) {}
    /// `null_on_null`: NULL in an argument makes the result NULL.
    fn null_on_null(&self) -> bool {
        true
    }
    /// `allowed_arg_cols`: 0 means as many as the first argument has.
    fn allowed_arg_cols(&self) -> u32 {
        1
    }
    /// `get_initial_pseudo_tables`: `RAND_TABLE_BIT` for what differs from row to row, `INNER_TABLE_BIT` from execution to execution.
    fn initial_pseudo_tables(&self) -> TableMap {
        0
    }
    /// `used_tables`, from those of the arguments and the pseudo tables.
    fn used_tables(&self, _items: &Items, _me: &ItemBase, _args: &[ItemId], gathered: TableMap) -> TableMap {
        gathered
    }
    /// `apply_is_true`: it stands where unknown and false are the same.
    fn apply_is_true(&mut self) {}
    /// `is_non_const_over_literals`: not to be taken for a constant although its arguments are literals, as `NOW()` or a user variable.
    fn is_non_const_over_literals(&self) -> bool {
        false
    }
    /// `is_bool_func`: it is a condition, and need not be compared with 0 where one is asked for.
    fn is_bool_func(&self) -> bool {
        false
    }
    /// Turns itself into its negation, if it has one of its own (`negated`).
    fn negate(&mut self) -> bool {
        false
    }
    /// Which arguments are asked for truth only: `apply_is_true` is called for them before they are resolved.
    fn condition_args(&self) -> std::ops::Range<usize> {
        0..0
    }
    /// What takes its place once it is resolved (`fix_fields` with another item in `ref`).
    /// `me` is its number, under which it stands in the arena again afterwards.
    fn replacement(
        &self,
        _cx: &mut ResolveContext,
        _me: ItemId,
        _args: &mut [ItemId],
    ) -> Result<Option<Item>, Reported> {
        Ok(None)
    }
    /// `tmp_table_field` of IFNULL: a column made for it has its type, whatever its length.
    fn keeps_data_type(&self) -> bool {
        false
    }
    /// `default_data_type`: what a parameter in its place becomes.
    fn default_data_type(&self) -> FieldType {
        if self.base() == Base::Numhybrid {
            FieldType::Double
        } else {
            FieldType::Varchar
        }
    }
    /// `resolve_type`: type, length, decimals, collation and nullability from those of the arguments. An argument may be replaced.
    /// What the constructor has set stands unless a function says otherwise; a parameter takes the type of another argument.
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        _me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_uses_non_param(args, FieldType::Varchar)
    }
    /// `resolve_type_inner`: the part that `propagate_type` calls once the types of parameters are known.
    fn resolve_type_inner(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        self.resolve_type(cx, me, args)
    }

    /// `Item_str_func::fix_fields`: in strict mode its value can be NULL, whatever its arguments are.
    fn nullable_in_strict_mode(&self) -> bool {
        self.base() == Base::Str
    }
    /// `charset_for_protocol`, where it is not the one of the type.
    fn charset_for_protocol(&self) -> Option<&'static strings::CharsetInfo> {
        None
    }
    /// `propagate_type` of a function that takes the type of its place itself, as a user variable without a value does.
    fn propagate_type(&mut self, _me: &mut ItemBase, _to: TypeProperties) -> bool {
        false
    }

    /// The operation the function computes in: the one its `base` names. `None` is SQL NULL.
    fn int_op(&self, _cx: &mut EvalContext, _me: &ItemBase, _args: &[ItemId]) -> Val<i64> {
        no_op!(self, "int_op")
    }
    fn real_op(&self, _cx: &mut EvalContext, _me: &ItemBase, _args: &[ItemId]) -> Val<f64> {
        no_op!(self, "real_op")
    }
    fn decimal_op(&self, _cx: &mut EvalContext, _me: &ItemBase, _args: &[ItemId]) -> Val<MyDecimal> {
        no_op!(self, "decimal_op")
    }
    /// Writes into `out`, its collation included; what was there is gone.
    fn str_op(&self, _cx: &mut EvalContext, _me: &ItemBase, _args: &[ItemId], _out: &mut SqlString) -> Val<()> {
        no_op!(self, "str_op")
    }
    fn date_op(&self, _cx: &mut EvalContext, _me: &ItemBase, _args: &[ItemId], _flags: u32) -> Val<DateVal> {
        no_op!(self, "date_op")
    }
    fn time_op(&self, _cx: &mut EvalContext, _me: &ItemBase, _args: &[ItemId]) -> Val<TimeVal> {
        no_op!(self, "time_op")
    }
    fn datetime_op(&self, _cx: &mut EvalContext, _me: &ItemBase, _args: &[ItemId], _flags: u32) -> Val<DatetimeVal> {
        no_op!(self, "datetime_op")
    }

    /// `result_type`
    fn result_type(&self, me: &ItemBase) -> ItemResult {
        match self.base() {
            Base::Int => ItemResult::Int,
            Base::Real => ItemResult::Real,
            Base::Decimal => ItemResult::Decimal,
            Base::Numhybrid => me.result_type(),
            _ => ItemResult::String,
        }
    }

    /// `val_int`
    fn val_int(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        func_val_int(self, cx, me, args)
    }

    /// `val_real`
    fn val_real(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        func_val_real(self, cx, me, args)
    }

    /// `val_decimal`
    fn val_decimal(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
        func_val_decimal(self, cx, me, args)
    }

    /// `val_str`
    fn val_str(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        func_val_str(self, cx, me, args, out)
    }

    /// `val_date`
    fn val_date(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DateVal> {
        func_val_date(self, cx, me, args, flags)
    }

    /// `val_datetime`
    fn val_datetime(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DatetimeVal> {
        func_val_datetime(self, cx, me, args, flags)
    }

    /// `val_time`
    fn val_time(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<TimeVal> {
        match self.native(me) {
            Base::Date => Ok(self.date_op(cx, me, args, 0)?.map(|_| TimeVal::default())),
            Base::Datetime => Ok(self.datetime_op(cx, me, args, 0)?.map(|dt| TimeVal::strip_date(&dt))),
            Base::Time => self.time_op(cx, me, args),
            Base::Json => {
                let mut buf = Buf::new();
                match self.val_json(cx, me, args, &mut buf)? {
                    Some(v) => cx.json_to_time(v.get(), self.func_name().as_bytes()),
                    None => Ok(None),
                }
            }
            _ => match self.untyped(cx, me, args)? {
                Some(v) => cx.value_to_time(&v),
                None => Ok(None),
            },
        }
    }

    /// `val_json`, of a function whose type is JSON.
    fn val_json<'b>(
        &self,
        _cx: &mut EvalContext,
        _me: &ItemBase,
        _args: &[ItemId],
        _buf: &'b mut SqlString,
    ) -> Val<json::JsonWrapper<'b>> {
        no_op!(self, "val_json")
    }

    /// `val_bool`
    fn val_bool(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<bool> {
        match self.result_type(me) {
            ItemResult::Int => Ok(self.val_int(cx, me, args)?.map(|v| v != 0)),
            ItemResult::Decimal => Ok(self.val_decimal(cx, me, args)?.map(|v| !v.is_zero())),
            _ => Ok(self.val_real(cx, me, args)?.map(|v| v != 0.0)),
        }
    }

    /// In what the function computes: `base`, with the choice of a hybrid one made.
    #[inline(always)]
    fn native(&self, me: &ItemBase) -> Base {
        match self.base() {
            Base::Numhybrid => match me.data_type {
                FieldType::Date => Base::Date,
                FieldType::Time => Base::Time,
                FieldType::Datetime | FieldType::Timestamp => Base::Datetime,
                _ => match me.result_type() {
                    ItemResult::Int => Base::Int,
                    ItemResult::Real => Base::Real,
                    ItemResult::Decimal => Base::Decimal,
                    _ => Base::Numhybrid,
                },
            },
            base => base,
        }
    }

    /// The value in the type the function computes in, which is no date or time: what `get_date_from_non_temporal` and the like read.
    fn untyped(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<CachedValue> {
        Ok(match self.native(me) {
            Base::Int => self.int_op(cx, me, args)?.map(CachedValue::Int),
            Base::Real => self.real_op(cx, me, args)?.map(CachedValue::Real),
            Base::Decimal => self.val_decimal(cx, me, args)?.map(CachedValue::Decimal),
            _ => {
                let mut buf = SqlString::default();
                self.str_op(cx, me, args, &mut buf)?.map(|()| CachedValue::String(buf))
            }
        })
    }

    /// `save_in_field_inner`, without storing: what goes into a field. `None`: the value as `Item::save_in_field_inner` takes it.
    fn to_store(
        &self,
        cx: &mut EvalContext,
        me: &ItemBase,
        args: &[ItemId],
        _to: &Field,
        _buf: &mut SqlString,
    ) -> Result<Option<ToStore>, Reported> {
        let value = match self.base() {
            Base::Date => self.date_op(cx, me, args, 0)?.map(ToStore::Date),
            Base::Time => self.time_op(cx, me, args)?.map(|t| ToStore::Time(t, me.decimals)),
            Base::Datetime => self
                .datetime_op(cx, me, args, 0)?
                .map(|dt| ToStore::Datetime(dt, me.decimals)),
            _ => return Ok(None),
        };
        Ok(Some(value.unwrap_or(ToStore::Null)))
    }

    /// `print`
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        match self.notation() {
            Notation::Call => {
                p.text(self.func_name());
                p.text("(");
                p.args(args);
            }
            Notation::Operator => {
                p.text("(");
                for (i, &arg) in args.iter().enumerate() {
                    if i > 0 {
                        p.text(" ");
                        p.text(self.func_name());
                        p.text(" ");
                    }
                    p.item(arg);
                }
            }
        }
        p.text(")");
    }
    /// `eq`'s part beyond name and arguments.
    fn eq_specific(&self, _other: &dyn FuncImpl) -> bool {
        true
    }
    /// `not_null_tables` where it is not the union of those of the arguments, which `null_on_null` asks for (`update_not_null_tables`).
    fn not_null_tables(&self, _items: &Items, _args: &[ItemId]) -> Option<TableMap> {
        None
    }
    /// `get_typelib`: the arguments whose values of ENUM or SET are those of the result.
    fn typelib_args<'a>(&self, _args: &'a [ItemId]) -> &'a [ItemId] {
        &[]
    }
    /// `get_geometry_type`
    fn geometry_type(&self) -> handler::GeometryType {
        handler::GeometryType::Geometry
    }
    /// `cast_to_int_type`
    fn cast_to_int_type(&self, me: &ItemBase) -> ItemResult {
        if self.base() == Base::Json {
            return ItemResult::Int;
        }
        self.result_type(me)
    }
    /// `cleanup`: the execution is over; what it remembered is forgotten.
    fn cleanup(&self) {}
    fn as_any(&self) -> &dyn std::any::Any;
    fn boxed_clone(&self) -> Box<dyn FuncImpl>;
}

/// The two methods of `FuncImpl` that are the same for every `Clone` type.
#[macro_export]
macro_rules! func_boilerplate {
    () => {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn boxed_clone(&self) -> Box<dyn $crate::FuncImpl> {
            Box::new(self.clone())
        }
    };
}

impl Item {
    /// The constructor of `Item_func` and its base classes: a call, not yet resolved.
    pub fn func(mut imp: Box<dyn FuncImpl>, args: impl IntoIterator<Item = ItemId>) -> Item {
        let mut me = ItemBase::default();
        match imp.base() {
            Base::Int => me.set_data_type_longlong(),
            Base::Real => me.set_data_type_double(),
            Base::Numhybrid => me.collation = DTCollation::numeric(),
            Base::Str => me.decimals = DECIMAL_NOT_SPECIFIED,
            Base::Date => me.set_data_type_date(),
            Base::Time => me.set_data_type_time(0),
            Base::Datetime => me.set_data_type_datetime(0),
            Base::Json => me.set_data_type_json(),
            Base::Decimal => {}
        }
        imp.init(&mut me);
        Item {
            base: me,
            kind: ItemKind::Func(ItemFunc {
                args: args.into_iter().collect(),
                imp,
            }),
        }
    }
}

/// `val_str` of the base classes, for a function that has one of its own beside it.
pub(crate) fn func_val_str(
    f: &(impl FuncImpl + ?Sized),
    cx: &mut EvalContext,
    me: &ItemBase,
    args: &[ItemId],
    out: &mut SqlString,
) -> Val<()> {
    let cs = me.collation.collation;
    match f.native(me) {
        Base::Int => Ok(f.int_op(cx, me, args)?.map(|v| out.set_int(v, me.unsigned_flag, cs))),
        Base::Real => Ok(f
            .real_op(cx, me, args)?
            .map(|v| out.set_real(v, me.decimals as u32, cs))),
        Base::Decimal => {
            let v = f.decimal_op(cx, me, args)?;
            Ok(v.map(|v| cx.decimal_to_string(&v, me.decimals, cs, out)))
        }
        Base::Date => Ok(f.date_op(cx, me, args, 0)?.map(|d| cx.date_to_string(d, out))),
        Base::Time => Ok(f.time_op(cx, me, args)?.map(|t| cx.time_to_string(t, me.decimals, out))),
        Base::Datetime => Ok(f
            .datetime_op(cx, me, args, 0)?
            .map(|dt| cx.datetime_to_string(&dt, me.decimals, out))),
        Base::Json => {
            let mut buf = Buf::new();
            match f.val_json(cx, me, args, &mut buf)? {
                Some(v) => json_to_string(cx.thd, v.get(), true, f.func_name().as_bytes(), out),
                None => Ok(None),
            }
        }
        _ => f.str_op(cx, me, args, out),
    }
}

/// `val_date` of the base classes, for a function that has one of its own beside it.
pub(crate) fn func_val_date(
    f: &(impl FuncImpl + ?Sized),
    cx: &mut EvalContext,
    me: &ItemBase,
    args: &[ItemId],
    flags: u32,
) -> Val<DateVal> {
    match f.native(me) {
        Base::Date => f.date_op(cx, me, args, flags),
        Base::Datetime => Ok(f.datetime_op(cx, me, args, flags)?.map(|dt| DateVal::strip_time(&dt))),
        Base::Time => Ok(f.time_op(cx, me, args)?.map(|t| cx.time_to_date(t))),
        Base::Json => {
            let mut buf = Buf::new();
            match f.val_json(cx, me, args, &mut buf)? {
                Some(v) => cx.json_to_date(v.get(), flags, f.func_name().as_bytes()),
                None => Ok(None),
            }
        }
        _ => match f.untyped(cx, me, args)? {
            Some(v) => cx.value_to_date(&v, flags),
            None => Ok(None),
        },
    }
}

/// `val_datetime` of the base classes, for a function that has one of its own beside it.
pub(crate) fn func_val_datetime(
    f: &(impl FuncImpl + ?Sized),
    cx: &mut EvalContext,
    me: &ItemBase,
    args: &[ItemId],
    flags: u32,
) -> Val<DatetimeVal> {
    match f.native(me) {
        Base::Date => Ok(f.date_op(cx, me, args, flags)?.map(DateVal::to_datetime)),
        Base::Datetime => f.datetime_op(cx, me, args, flags),
        Base::Time => Ok(f.time_op(cx, me, args)?.map(|t| cx.time_to_datetime(t))),
        Base::Json => {
            let mut buf = Buf::new();
            match f.val_json(cx, me, args, &mut buf)? {
                Some(v) => cx.json_to_datetime(v.get(), flags, f.func_name().as_bytes()),
                None => Ok(None),
            }
        }
        _ => match f.untyped(cx, me, args)? {
            Some(v) => cx.value_to_datetime(&v, flags),
            None => Ok(None),
        },
    }
}

/// `val_int` of the base classes, for a function that has one of its own beside it.
pub(crate) fn func_val_int(
    f: &(impl FuncImpl + ?Sized),
    cx: &mut EvalContext,
    me: &ItemBase,
    args: &[ItemId],
) -> Val<i64> {
    match f.native(me) {
        Base::Int => f.int_op(cx, me, args),
        Base::Real => match f.real_op(cx, me, args)? {
            Some(v) => round_to_i64(v).map(Some).ok_or_else(|| {
                raise_overflow(
                    f,
                    cx,
                    me,
                    args,
                    if me.unsigned_flag { "BIGINT UNSIGNED" } else { "BIGINT" },
                )
            }),
            None => Ok(None),
        },
        Base::Decimal => {
            let v = f.val_decimal(cx, me, args)?;
            Ok(v.map(|v| cx.decimal_to_int(&v, me.unsigned_flag)))
        }
        Base::Date => Ok(f.date_op(cx, me, args, 0)?.map(|d| d.to_int() as i64)),
        Base::Time => Ok(f.time_op(cx, me, args)?.map(|t| cx.time_to_int(t))),
        Base::Datetime => match f.datetime_op(cx, me, args, 0)? {
            Some(dt) => cx.datetime_to_int(&dt),
            None => Ok(None),
        },
        Base::Json => {
            let mut buf = Buf::new();
            match f.val_json(cx, me, args, &mut buf)? {
                Some(v) => cx.json_to_int(v.get(), f.func_name().as_bytes()).map(Some),
                None => Ok(None),
            }
        }
        _ => {
            let mut buf = Buf::new();
            let some = f.str_op(cx, me, args, &mut buf)?.is_some();
            Ok(some.then(|| cx.string_to_int(&buf, f.base() == Base::Str, me.unsigned_flag as i32)))
        }
    }
}

/// `val_real` of the base classes, for a function that has one of its own beside it.
pub(crate) fn func_val_real(
    f: &(impl FuncImpl + ?Sized),
    cx: &mut EvalContext,
    me: &ItemBase,
    args: &[ItemId],
) -> Val<f64> {
    match f.native(me) {
        Base::Int => Ok(f.int_op(cx, me, args)?.map(|v| int_as_double(v, me.unsigned_flag))),
        Base::Real => f.real_op(cx, me, args),
        Base::Json => {
            let mut buf = Buf::new();
            Ok(match f.val_json(cx, me, args, &mut buf)? {
                Some(v) => cx.json_to_real(v.get(), f.func_name().as_bytes()),
                None => None,
            })
        }
        Base::Decimal | Base::Date | Base::Time | Base::Datetime => Ok(f
            .val_decimal(cx, me, args)?
            .map(|v| mysys::my_decimal::my_decimal2double(&v))),
        _ => {
            let mut buf = Buf::new();
            let some = f.str_op(cx, me, args, &mut buf)?.is_some();
            Ok(some.then(|| cx.string_to_double(&buf, f.base() == Base::Str)))
        }
    }
}

/// `val_decimal` of the base classes, for a function that has one of its own beside it.
pub(crate) fn func_val_decimal(
    f: &(impl FuncImpl + ?Sized),
    cx: &mut EvalContext,
    me: &ItemBase,
    args: &[ItemId],
) -> Val<MyDecimal> {
    match f.native(me) {
        Base::Int => Ok(f.int_op(cx, me, args)?.map(|v| cx.int_to_decimal(v, me.unsigned_flag))),
        Base::Real => Ok(f.real_op(cx, me, args)?.map(|v| cx.double_to_decimal(v))),
        Base::Decimal => {
            let v = f.decimal_op(cx, me, args)?;
            Ok(v.map(|v| {
                if v.frac > me.decimals as i32 {
                    cx.round_decimal(&v, me.decimals)
                } else {
                    v
                }
            }))
        }
        Base::Date => Ok(f.date_op(cx, me, args, 0)?.map(|d| cx.date_to_decimal(d))),
        Base::Time => Ok(f.time_op(cx, me, args)?.map(|t| cx.time_to_decimal(t))),
        Base::Datetime => Ok(f.datetime_op(cx, me, args, 0)?.map(|dt| cx.datetime_to_decimal(&dt))),
        Base::Json => {
            let mut buf = Buf::new();
            Ok(match f.val_json(cx, me, args, &mut buf)? {
                Some(v) => cx.json_to_decimal(v.get(), f.func_name().as_bytes()),
                None => None,
            })
        }
        _ => {
            let mut buf = Buf::new();
            let some = f.str_op(cx, me, args, &mut buf)?.is_some();
            Ok(some.then(|| cx.func_string_to_decimal(&buf)))
        }
    }
}

/// `raise_numeric_overflow`: ER_DATA_OUT_OF_RANGE with the text of the function.
pub fn raise_overflow(
    f: &(impl FuncImpl + ?Sized),
    cx: &mut EvalContext,
    me: &ItemBase,
    args: &[ItemId],
    type_name: &'static str,
) -> Reported {
    let text = function_text(f, cx, me, args);
    cx.thd.my_error(
        errors::ER_DATA_OUT_OF_RANGE,
        &[type_name.into(), text.as_slice().into()],
    )
}

/// The text of a function in a message about it.
fn function_text(f: &(impl FuncImpl + ?Sized), cx: &EvalContext, me: &ItemBase, args: &[ItemId]) -> Vec<u8> {
    let mut text = Vec::new();
    let mut p = Printer::new(cx.items, cx.thd, &mut text, QT_NO_DATA_EXPANSION);
    p.services = Some(cx.services);
    f.print(&mut p, me, args);
    text
}

/// `raise_temporal_overflow`: a warning, and the result is NULL; in strict mode a handler may make it an error.
pub fn raise_temporal_overflow(
    f: &(impl FuncImpl + ?Sized),
    cx: &mut EvalContext,
    me: &ItemBase,
    args: &[ItemId],
    type_name: &'static str,
) -> Result<(), Reported> {
    let text = function_text(f, cx, me, args);
    let values = [type_name.into(), text.as_slice().into()];
    cx.warn_checked(errors::ER_TEMPORAL_FUNCTION_OVERFLOW, &values)
}

/// `signal_divide_by_null`: a division by zero gives NULL, with a warning where the SQL mode asks for it.
pub fn signal_divide_by_null(cx: &mut EvalContext) {
    if cx.thd.variables.sql_mode & session::MODE_ERROR_FOR_DIVISION_BY_ZERO != 0 {
        cx.thd
            .push_warning(session::Severity::Warning, errors::ER_DIVISION_BY_ZERO, &[]);
    }
}
