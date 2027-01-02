// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_func.h, sql/item_func.cc.

//! Arithmetic, mathematics, bit operations, casts to numbers, LEAST and GREATEST.

use crate::*;
use handler::{FieldType, ItemResult};
use mysys::decimal::{E_DEC_DIV_ZERO, E_DEC_FATAL_ERROR, E_DEC_OK, E_DEC_OVERFLOW, E_DEC_TRUNCATED};
use mysys::dtoa::{GcvtArg, my_gcvt};
use mysys::my_decimal::*;
use mysys::my_time::*;
use session::Reported;
use std::cell::Cell;
use std::f64::consts::PI;
use std::hash::{BuildHasher, RandomState};
use std::sync::LazyLock;

/// `Item_func_numhybrid::resolve_type`: a parameter takes the type of the other operand, or waits for one.
fn numhybrid_resolve_type(
    f: &mut (impl FuncImpl + ?Sized),
    cx: &mut ResolveContext,
    me: &mut ItemBase,
    args: &mut [ItemId],
) -> Result<(), Reported> {
    if args.iter().all(|&a| cx.base(a).data_type == FieldType::Invalid) {
        return Ok(());
    }
    if let [a, b] = *args {
        let (to_a, to_b) = (TypeProperties::from(cx.base(b)), TypeProperties::from(cx.base(a)));
        if to_b.data_type == FieldType::Invalid {
            cx.propagate_type(a, to_a)?;
        } else if to_a.data_type == FieldType::Invalid {
            cx.propagate_type(b, to_b)?;
        }
    }
    f.resolve_type_inner(cx, me, args)?;
    cx.reject_args(f.func_name(), args, FieldType::Geometry)?;
    cx.reject_args(f.func_name(), args, FieldType::Vector)
}

/// `Item_num_op::set_numeric_type`, without `result_precision`; `true`: that is to be called.
fn num_op_numeric_type(cx: &ResolveContext, me: &mut ItemBase, args: &[ItemId]) -> bool {
    let types = args.iter().map(|&a| cx.items[a].numeric_context_result_type());
    if types.clone().any(|t| t == ItemResult::Real) {
        cx.aggregate_float_properties(me, FieldType::Double, args);
        return false;
    }
    if types.clone().any(|t| t == ItemResult::Decimal) {
        me.data_type = FieldType::Newdecimal;
    } else {
        me.data_type = FieldType::Longlong;
        me.decimals = 0;
    }
    true
}

/// An operation on integers is unsigned when one operand is, one on decimals when both are.
fn set_unsigned(cx: &ResolveContext, me: &mut ItemBase, args: &[ItemId]) {
    let (a, b) = (cx.base(args[0]).unsigned_flag, cx.base(args[1]).unsigned_flag);
    me.unsigned_flag = if me.result_type() == ItemResult::Int {
        a | b
    } else {
        a & b
    };
}

/// An operand as the number it is, whatever its sign flag.
fn exact(cx: &EvalContext, arg: ItemId, v: i64) -> i128 {
    if cx.items[arg].base.unsigned_flag {
        v as u64 as i128
    } else {
        v as i128
    }
}

/// Both operands. Both are evaluated even when the first is NULL.
fn int_args(cx: &mut EvalContext, args: &[ItemId]) -> Val<(i128, i128)> {
    let a = cx.val_int(args[0])?;
    let b = cx.val_int(args[1])?;
    Ok(a.zip(b).map(|(a, b)| (exact(cx, args[0], a), exact(cx, args[1], b))))
}

fn real_args(cx: &mut EvalContext, args: &[ItemId]) -> Val<(f64, f64)> {
    let a = cx.val_real(args[0])?;
    let b = cx.val_real(args[1])?;
    Ok(a.zip(b))
}

/// Here the second operand is not evaluated when the first is NULL.
fn decimal_args(cx: &mut EvalContext, args: &[ItemId]) -> Val<(MyDecimal, MyDecimal)> {
    let Some(a) = cx.val_decimal(args[0])? else {
        return Ok(None);
    };
    Ok(cx.val_decimal(args[1])?.map(|b| (a, b)))
}

/// `check_integer_overflow`
fn fit_int(f: &impl FuncImpl, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], v: i128) -> Val<i64> {
    let fits = if me.unsigned_flag {
        u64::try_from(v).is_ok()
    } else {
        i64::try_from(v).is_ok()
    };
    if fits {
        Ok(Some(v as i64))
    } else {
        Err(raise_integer_overflow(f, cx, me, args))
    }
}

pub fn raise_integer_overflow(f: &impl FuncImpl, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Reported {
    raise_overflow(
        f,
        cx,
        me,
        args,
        if me.unsigned_flag { "BIGINT UNSIGNED" } else { "BIGINT" },
    )
}

/// `check_float_overflow`
pub fn check_float(f: &impl FuncImpl, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], v: f64) -> Val<f64> {
    if v.is_finite() {
        Ok(Some(v))
    } else {
        Err(raise_overflow(f, cx, me, args, "DOUBLE"))
    }
}

fn raise_decimal_overflow(f: &impl FuncImpl, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Reported {
    raise_overflow(
        f,
        cx,
        me,
        args,
        if me.unsigned_flag {
            "DECIMAL UNSIGNED"
        } else {
            "DECIMAL"
        },
    )
}

/// `check_decimal_overflow`, and what every `decimal_op` makes of the other codes: NULL.
fn check_decimal(
    f: &impl FuncImpl,
    cx: &mut EvalContext,
    me: &ItemBase,
    args: &[ItemId],
    err: i32,
    v: MyDecimal,
) -> Val<MyDecimal> {
    match err {
        E_DEC_OVERFLOW => Err(raise_decimal_overflow(f, cx, me, args)),
        E_DEC_DIV_ZERO => {
            signal_divide_by_null(cx);
            Ok(None)
        }
        ..=3 => Ok(Some(v)),
        _ => Ok(None),
    }
}

/// Reported by the operator itself.
const NOT_OVERFLOW: i32 = E_DEC_FATAL_ERROR & !E_DEC_OVERFLOW;

macro_rules! num_op {
    ($name:literal, $functype:ident) => {
        fn func_name(&self) -> &'static str {
            $name
        }
        fn functype(&self) -> Functype {
            Functype::$functype
        }
        fn base(&self) -> Base {
            Base::Numhybrid
        }
        fn notation(&self) -> Notation {
            Notation::Operator
        }
        $crate::func_boilerplate!();
    };
}

/// `Item_func_additive_op::result_precision`
fn additive_precision(cx: &ResolveContext, me: &mut ItemBase, args: &[ItemId]) {
    let (a, b) = (&cx.items[args[0]], &cx.items[args[1]]);
    me.decimals = a.base.decimals.max(b.base.decimals);
    let int = |x: &Item| x.decimal_precision() as i32 - x.base.decimals as i32;
    let precision = int(a).max(int(b)) + 1 + me.decimals as i32;
    set_unsigned(cx, me, args);
    me.set_decimal_length(precision as u32);
}

#[derive(Clone)]
pub struct ItemFuncPlus;

impl FuncImpl for ItemFuncPlus {
    num_op!("+", Plus);
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        numhybrid_resolve_type(self, cx, me, args)
    }
    fn resolve_type_inner(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        if num_op_numeric_type(cx, me, args) {
            additive_precision(cx, me, args);
        }
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        match int_args(cx, args)? {
            Some((a, b)) => fit_int(self, cx, me, args, a + b),
            None => Ok(None),
        }
    }
    fn real_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        match real_args(cx, args)? {
            Some((a, b)) => check_float(self, cx, me, args, a + b),
            None => Ok(None),
        }
    }
    fn decimal_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
        let Some((a, b)) = decimal_args(cx, args)? else {
            return Ok(None);
        };
        let mut v = MyDecimal::default();
        let err = my_decimal_add(cx.thd, NOT_OVERFLOW, &mut v, &a, &b);
        check_decimal(self, cx, me, args, err, v)
    }
}

#[derive(Clone)]
pub struct ItemFuncMinus;

impl FuncImpl for ItemFuncMinus {
    num_op!("-", Minus);
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        numhybrid_resolve_type(self, cx, me, args)?;
        if cx.thd.variables.sql_mode & session::MODE_NO_UNSIGNED_SUBTRACTION != 0 {
            me.unsigned_flag = false;
        }
        Ok(())
    }
    fn resolve_type_inner(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        if num_op_numeric_type(cx, me, args) {
            additive_precision(cx, me, args);
        }
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        match int_args(cx, args)? {
            Some((a, b)) => fit_int(self, cx, me, args, a - b),
            None => Ok(None),
        }
    }
    fn real_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        match real_args(cx, args)? {
            Some((a, b)) => check_float(self, cx, me, args, a - b),
            None => Ok(None),
        }
    }
    fn decimal_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
        let Some((a, b)) = decimal_args(cx, args)? else {
            return Ok(None);
        };
        let mut v = MyDecimal::default();
        let err = my_decimal_sub(cx.thd, NOT_OVERFLOW, &mut v, &a, &b);
        if err <= 3 && err != E_DEC_OVERFLOW && me.unsigned_flag && v.sign {
            return Err(raise_decimal_overflow(self, cx, me, args));
        }
        check_decimal(self, cx, me, args, err, v)
    }
}

#[derive(Clone)]
pub struct ItemFuncMul;

impl FuncImpl for ItemFuncMul {
    num_op!("*", Mul);
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        numhybrid_resolve_type(self, cx, me, args)
    }
    fn resolve_type_inner(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        if num_op_numeric_type(cx, me, args) {
            set_unsigned(cx, me, args);
            let (a, b) = (&cx.items[args[0]], &cx.items[args[1]]);
            me.decimals = (a.base.decimals as u32 + b.base.decimals as u32).min(DECIMAL_MAX_SCALE) as u8;
            me.set_decimal_length((a.decimal_precision() + b.decimal_precision()).min(crate::DECIMAL_MAX_PRECISION));
        }
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let Some((a, b)) = int_args(cx, args)? else {
            return Ok(None);
        };
        // MySQL multiplies without the signs, so that the lowest number is only reached from itself.
        let v = a.saturating_mul(b);
        if v == i64::MIN as i128 && a != 1 && b != 1 {
            return Err(raise_integer_overflow(self, cx, me, args));
        }
        fit_int(self, cx, me, args, v)
    }
    fn real_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        match real_args(cx, args)? {
            Some((a, b)) => check_float(self, cx, me, args, a * b),
            None => Ok(None),
        }
    }
    fn decimal_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
        let Some((a, b)) = decimal_args(cx, args)? else {
            return Ok(None);
        };
        let mut v = MyDecimal::default();
        let err = my_decimal_mul(cx.thd, NOT_OVERFLOW, &mut v, &a, &b);
        check_decimal(self, cx, me, args, err, v)
    }
}

/// `check_integer_overflow`: a value whose sign is told beside it must fit the sign of the result.
fn check_int(
    f: &impl FuncImpl,
    cx: &mut EvalContext,
    me: &ItemBase,
    args: &[ItemId],
    v: i64,
    unsigned: bool,
) -> Val<i64> {
    if v < 0 && me.unsigned_flag != unsigned {
        return Err(raise_integer_overflow(f, cx, me, args));
    }
    Ok(Some(v))
}

/// `Item_func_div_base::decimal_op`
fn div_decimal(
    f: &impl FuncImpl,
    cx: &mut EvalContext,
    me: &ItemBase,
    args: &[ItemId],
    increment: u32,
) -> Val<MyDecimal> {
    let Some((a, b)) = decimal_args(cx, args)? else {
        return Ok(None);
    };
    let mut v = MyDecimal::default();
    let err = my_decimal_div(cx.thd, NOT_OVERFLOW & !E_DEC_DIV_ZERO, &mut v, &a, &b, increment as i32);
    check_decimal(f, cx, me, args, err, v)
}

/// `Item_func_div_base::real_op`
fn div_real(f: &impl FuncImpl, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<f64> {
    let Some((a, b)) = real_args(cx, args)? else {
        return Ok(None);
    };
    if b == 0.0 {
        signal_divide_by_null(cx);
        return Ok(None);
    }
    check_float(f, cx, me, args, a / b)
}

/// `/`
#[derive(Clone, Default)]
pub struct ItemFuncDiv {
    /// `div_precision_increment`, as it was when the statement was resolved.
    prec_increment: u32,
}

impl ItemFuncDiv {
    /// `Item_func_div::result_precision`
    fn result_precision(&self, cx: &ResolveContext, me: &mut ItemBase, args: &[ItemId]) {
        let (a, b) = (&cx.items[args[0]], &cx.items[args[1]]);
        let precision = a.decimal_precision() + b.base.decimals as u32 + self.prec_increment;
        set_unsigned(cx, me, args);
        me.decimals = (a.base.decimals as u32 + self.prec_increment).min(DECIMAL_MAX_SCALE) as u8;
        me.set_decimal_length(precision.min(crate::DECIMAL_MAX_PRECISION));
    }
}

impl FuncImpl for ItemFuncDiv {
    num_op!("/", Div);
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        self.prec_increment = cx.thd.variables.div_precision_increment as u32;
        numhybrid_resolve_type(self, cx, me, args)?;
        match me.result_type() {
            ItemResult::Int => {
                me.data_type = FieldType::Newdecimal;
                self.result_precision(cx, me, args);
            }
            ItemResult::Decimal => self.result_precision(cx, me, args),
            _ => {
                let (a, b) = (cx.base(args[0]), cx.base(args[1]));
                let decimals = (a.decimals.max(b.decimals) as u32 + self.prec_increment) as u8;
                me.decimals = decimals.min(DECIMAL_NOT_SPECIFIED);
                let length = me.float_length(me.decimals);
                me.max_length = if me.decimals == DECIMAL_NOT_SPECIFIED {
                    length
                } else {
                    (a.max_length
                        .wrapping_sub(a.decimals as u32)
                        .wrapping_add(me.decimals as u32))
                    .min(length)
                };
            }
        }
        me.nullable = true;
        Ok(())
    }
    fn resolve_type_inner(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        if num_op_numeric_type(cx, me, args) {
            self.result_precision(cx, me, args);
        }
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        div_int(self, cx, me, args)
    }
    fn real_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        div_real(self, cx, me, args)
    }
    fn decimal_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
        div_decimal(self, cx, me, args, self.prec_increment)
    }
}

/// `Item_func_div_base::int_op`: the quotient without its fraction.
fn div_int(f: &impl FuncImpl, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
    if args.iter().any(|&a| cx.items[a].result_type() != ItemResult::Int) {
        let Some((a, b)) = decimal_args(cx, args)? else {
            return Ok(None);
        };
        let mut v = MyDecimal::default();
        let err = my_decimal_div(cx.thd, E_DEC_FATAL_ERROR & !E_DEC_DIV_ZERO, &mut v, &a, &b, 0);
        if err > 3 {
            if err == E_DEC_DIV_ZERO {
                signal_divide_by_null(cx);
            }
            return Ok(None);
        }
        let mut truncated = MyDecimal::default();
        my_decimal_round(cx.thd, E_DEC_FATAL_ERROR, &v, 0, true, &mut truncated);
        let (err, v) = my_decimal2int(cx.thd, E_DEC_FATAL_ERROR, &truncated, me.unsigned_flag);
        if err & E_DEC_OVERFLOW != 0 {
            return Err(raise_integer_overflow(f, cx, me, args));
        }
        return Ok(Some(v));
    }
    let Some((a, b)) = int_args(cx, args)? else {
        return Ok(None);
    };
    if b == 0 {
        signal_divide_by_null(cx);
        return Ok(None);
    }
    let v = a / b;
    if (a < 0) != (b < 0) && v < -(i64::MAX as i128) {
        return Err(raise_integer_overflow(f, cx, me, args));
    }
    check_int(f, cx, me, args, v as i64, (a < 0) == (b < 0))
}

/// `DIV`
#[derive(Clone, Default)]
pub struct ItemFuncDivInt {
    prec_increment: u32,
}

impl FuncImpl for ItemFuncDivInt {
    num_op!("DIV", Div);
    fn default_data_type(&self) -> FieldType {
        FieldType::Longlong
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_uses_non_param(args, FieldType::Longlong)?;
        numhybrid_resolve_type(self, cx, me, args)?;
        me.nullable = true;
        Ok(())
    }
    fn resolve_type_inner(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        me.set_data_type_longlong();
        let (a, b) = (&cx.items[args[0]], &cx.items[args[1]]);
        me.unsigned_flag = a.base.unsigned_flag | b.base.unsigned_flag;
        let of = |item: &Item, unspecified: u32| match item.base.decimals {
            DECIMAL_NOT_SPECIFIED => unspecified,
            decimals => decimals as u32,
        };
        let precision = a.decimal_precision() - of(a, 0) + of(b, b.decimal_precision());
        me.decimals = 0;
        me.set_decimal_length(precision.min(21));
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        div_int(self, cx, me, args)
    }
    fn real_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        div_real(self, cx, me, args)
    }
    fn decimal_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
        div_decimal(self, cx, me, args, self.prec_increment)
    }
}

/// `%`, `MOD()`
#[derive(Clone)]
pub struct ItemFuncMod;

impl FuncImpl for ItemFuncMod {
    num_op!("%", Mod);
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        numhybrid_resolve_type(self, cx, me, args)?;
        me.nullable = true;
        me.unsigned_flag = cx.base(args[0]).unsigned_flag;
        Ok(())
    }
    fn resolve_type_inner(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        if num_op_numeric_type(cx, me, args) {
            let (a, b) = (&cx.items[args[0]], &cx.items[args[1]]);
            me.decimals = a.base.decimals.max(b.base.decimals);
            me.set_decimal_length(a.decimal_precision().max(b.decimal_precision()));
            // -1 % 0.9 has a sign for which 0.9 leaves no room.
            if !a.base.unsigned_flag
                && b.base.unsigned_flag
                && a.base.max_length <= b.base.max_length
                && b.base.decimals as u32 == b.decimal_precision()
            {
                me.max_length += 1;
            }
        }
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let Some((a, b)) = int_args(cx, args)? else {
            return Ok(None);
        };
        if b == 0 {
            signal_divide_by_null(cx);
            return Ok(None);
        }
        check_int(self, cx, me, args, (a % b) as i64, a >= 0)
    }
    fn real_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        let Some((a, b)) = real_args(cx, args)? else {
            return Ok(None);
        };
        if b == 0.0 {
            signal_divide_by_null(cx);
            return Ok(None);
        }
        Ok(Some(a % b))
    }
    fn decimal_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
        let Some((a, b)) = decimal_args(cx, args)? else {
            return Ok(None);
        };
        let mut v = MyDecimal::default();
        match my_decimal_mod(cx.thd, E_DEC_FATAL_ERROR & !E_DEC_DIV_ZERO, &mut v, &a, &b) {
            E_DEC_OK | E_DEC_TRUNCATED => return Ok(Some(v)),
            E_DEC_DIV_ZERO => signal_divide_by_null(cx),
            _ => {}
        }
        Ok(None)
    }
}

/// `Item_func_num1::set_numeric_type`: the type of the argument, text counting as a double.
fn num1_numeric_type(cx: &ResolveContext, me: &mut ItemBase, args: &[ItemId]) {
    let arg = &cx.items[args[0]];
    let data_type = match arg.result_type() {
        ItemResult::Int => FieldType::Longlong,
        ItemResult::Decimal => FieldType::Newdecimal,
        _ => {
            me.data_type = FieldType::Double;
            me.max_length = me.float_length(me.decimals);
            return;
        }
    };
    me.data_type = data_type;
    me.unsigned_flag = arg.base.unsigned_flag;
}

/// `-a`
#[derive(Clone)]
pub struct ItemFuncNeg;

impl FuncImpl for ItemFuncNeg {
    fn func_name(&self) -> &'static str {
        "-"
    }
    fn functype(&self) -> Functype {
        Functype::Neg
    }
    fn base(&self) -> Base {
        Base::Numhybrid
    }
    crate::func_boilerplate!();

    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        numhybrid_resolve_type(self, cx, me, args)?;
        if me.result_type() == ItemResult::Int && cx.may_eval_const_item(args[0]) {
            // The negation of what is beyond the least integer is a decimal; the literal 9223372036854775808 has the least one.
            let value = cx.eval_const(&[args[0]], |cx| cx.val_int(args[0]))?.unwrap_or(0) as u64;
            let is_int_literal =
                matches!(&cx.items[args[0]].kind, ItemKind::Literal(l) if matches!(l.value, CachedValue::Int(_)));
            if value > 1 << 63 || value == 1 << 63 && !is_int_literal {
                me.unsigned_flag = false;
                me.set_data_type_decimal(cx.items[args[0]].decimal_precision(), 0);
            }
        }
        me.unsigned_flag = false;
        Ok(())
    }
    fn resolve_type_inner(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        let arg = cx.base(args[0]);
        me.decimals = arg.decimals;
        me.max_length = match arg.max_length + arg.unsigned_flag as u32 {
            1 => 2,
            length => length,
        };
        num1_numeric_type(cx, me, args);
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let Some(v) = cx.val_int(args[0])? else {
            return Ok(None);
        };
        let v = -exact(cx, args[0], v);
        fit_int(self, cx, me, args, v)
    }
    fn real_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        Ok(cx.val_real(args[0])?.map(|v| -v))
    }
    fn decimal_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
        Ok(cx.val_decimal(args[0])?.map(|mut v| {
            my_decimal_neg(&mut v);
            v
        }))
    }
}

/// `ABS()`
#[derive(Clone)]
pub struct ItemFuncAbs;

impl FuncImpl for ItemFuncAbs {
    fn func_name(&self) -> &'static str {
        "abs"
    }
    fn functype(&self) -> Functype {
        Functype::Abs
    }
    fn base(&self) -> Base {
        Base::Numhybrid
    }
    crate::func_boilerplate!();

    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        numhybrid_resolve_type(self, cx, me, args)?;
        me.unsigned_flag = cx.base(args[0]).unsigned_flag;
        Ok(())
    }
    fn resolve_type_inner(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        me.decimals = cx.base(args[0]).decimals;
        me.max_length = cx.base(args[0]).max_length;
        num1_numeric_type(cx, me, args);
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        match cx.val_int(args[0])? {
            Some(v) if me.unsigned_flag => Ok(Some(v)),
            Some(i64::MIN) => Err(raise_integer_overflow(self, cx, me, args)),
            v => Ok(v.map(i64::abs)),
        }
    }
    fn real_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        Ok(cx.val_real(args[0])?.map(f64::abs))
    }
    fn decimal_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
        Ok(cx.val_decimal(args[0])?.map(|mut v| {
            if v.sign {
                my_decimal_neg(&mut v);
            }
            v
        }))
    }
}

/// `signal_invalid_argument_for_log`
fn invalid_argument_for_log(cx: &mut EvalContext) -> Val<f64> {
    let warning = session::Severity::Warning;
    cx.thd
        .push_warning(warning, errors::ER_INVALID_ARGUMENT_FOR_LOGARITHM, &[]);
    Ok(None)
}

/// The logarithm of a number that has one.
fn log_of(cx: &mut EvalContext, args: &[ItemId], log: fn(f64) -> f64) -> Val<f64> {
    match cx.val_real(args[0])? {
        Some(v) if v <= 0.0 => invalid_argument_for_log(cx),
        v => Ok(v.map(log)),
    }
}

/// A function of a number that is NULL beyond -1 and 1.
fn of_sine(cx: &mut EvalContext, args: &[ItemId], f: fn(f64) -> f64) -> Val<f64> {
    let v = cx.val_real(args[0])?;
    Ok(v.filter(|v| !(*v < -1.0 || *v > 1.0)).map(f))
}

/// Functions that derive from `Item_dec_func`: name, kind and `val_real`.
macro_rules! dec_func {
    ($($(#[$doc:meta])* $type:ident $name:literal $functype:ident |$f:ident, $cx:ident, $me:ident, $args:ident| $value:expr;)*) => {$(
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
                Base::Real
            }
            $crate::func_boilerplate!();
            fn resolve_type(
                &mut self,
                cx: &mut ResolveContext,
                me: &mut ItemBase,
                args: &mut [ItemId],
            ) -> Result<(), Reported> {
                cx.param_type_is_default(args, FieldType::Double)?;
                me.nullable = true;
                cx.reject_geometry_vector($name, args)
            }
            fn real_op(&self, $cx: &mut EvalContext, $me: &ItemBase, $args: &[ItemId]) -> Val<f64> {
                let $f = self;
                $value
            }
        }
    )*};
}

/// The value with a check that it is a number.
fn finite(f: &impl FuncImpl, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], v: Option<f64>) -> Val<f64> {
    match v {
        Some(v) => check_float(f, cx, me, args, v),
        None => Ok(None),
    }
}

dec_func! {
    ItemFuncLn "ln" Ln |_f, cx, _me, args| log_of(cx, args, f64::ln);
    /// `LOG(a)`, and `LOG(base, a)`.
    ItemFuncLog "log" Log |_f, cx, _me, args| {
        let [first, second] = *args else {
            return log_of(cx, args, f64::ln);
        };
        let Some(base) = cx.val_real(first)? else {
            return Ok(None);
        };
        if base <= 0.0 {
            return invalid_argument_for_log(cx);
        }
        match cx.val_real(second)? {
            Some(v) if v <= 0.0 || base == 1.0 => invalid_argument_for_log(cx),
            v => Ok(v.map(|v| v.ln() / base.ln())),
        }
    };
    ItemFuncLog2 "log2" Unknown |_f, cx, _me, args| log_of(cx, args, f64::log2);
    ItemFuncLog10 "log10" Log10 |_f, cx, _me, args| log_of(cx, args, f64::log10);
    ItemFuncExp "exp" Exp |f, cx, me, args| {
        let v = cx.val_real(args[0])?.map(f64::exp);
        finite(f, cx, me, args, v)
    };
    ItemFuncSqrt "sqrt" Sqrt |_f, cx, _me, args| Ok(cx.val_real(args[0])?.filter(|v| *v >= 0.0).map(f64::sqrt));
    ItemFuncPow "pow" Pow |f, cx, me, args| {
        let Some(a) = cx.val_real(args[0])? else {
            return Ok(None);
        };
        let v = cx.val_real(args[1])?.map(|b| a.powf(b));
        finite(f, cx, me, args, v)
    };
    ItemFuncAcos "acos" Acos |_f, cx, _me, args| of_sine(cx, args, f64::acos);
    ItemFuncAsin "asin" Asin |_f, cx, _me, args| of_sine(cx, args, f64::asin);
    /// `ATAN(a)`, `ATAN(a, b)`, `ATAN2(a, b)`
    ItemFuncAtan "atan" Atan |f, cx, me, args| {
        let v = cx.val_real(args[0])?;
        let (Some(a), Some(&second)) = (v, args.get(1)) else {
            return Ok(v.map(f64::atan));
        };
        let v = cx.val_real(second)?.map(|b| a.atan2(b));
        finite(f, cx, me, args, v)
    };
    ItemFuncCos "cos" Cos |_f, cx, _me, args| Ok(cx.val_real(args[0])?.map(f64::cos));
    ItemFuncSin "sin" Sin |_f, cx, _me, args| Ok(cx.val_real(args[0])?.map(f64::sin));
    ItemFuncTan "tan" Tan |f, cx, me, args| {
        let v = cx.val_real(args[0])?.map(f64::tan);
        finite(f, cx, me, args, v)
    };
    ItemFuncCot "cot" Cot |f, cx, me, args| {
        let v = cx.val_real(args[0])?.map(|v| 1.0 / v.tan());
        finite(f, cx, me, args, v)
    };
}

/// `Item_func_bit`: operations on integers without a sign, or on binary strings byte by byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitOp {
    Or,
    And,
    Xor,
    ShiftLeft,
    ShiftRight,
    Neg,
}

/// `|`, `&`, `^`, `<<`, `>>`, `~`
#[derive(Clone)]
pub struct ItemFuncBit {
    op: BitOp,
    /// `hybrid_type`: it works on strings.
    is_string: bool,
}

impl Items {
    /// `Item::bit_func_returns_binary`: whether a bit operation on these works on their bytes.
    pub fn bit_func_returns_binary(&self, a: ItemId, b: Option<ItemId>) -> bool {
        let is_binary = |id: ItemId| {
            self[id].result_type() == ItemResult::String && self[id].base.collation.collation == strings::my_charset_bin
        };
        // X'..' and NULL alone do not decide: they are taken for numbers.
        let decides = |id: ItemId| !matches!(self[id].kind, ItemKind::HexBin(_) | ItemKind::Null);
        is_binary(a) && b.is_none_or(is_binary) && (decides(a) || b.is_some_and(decides))
    }
}

impl ItemFuncBit {
    pub fn new(op: BitOp) -> ItemFuncBit {
        ItemFuncBit { op, is_string: false }
    }

    fn shift(&self, bytes: &[u8], shift: u64, out: &mut Vec<u8>) {
        let len = bytes.len();
        let shift = shift.min(len as u64 * 8) as usize;
        let (whole, bits) = (shift / 8, shift % 8);
        let at = |i: Option<usize>| i.and_then(|i| bytes.get(i)).copied().unwrap_or(0) as u16;
        for i in 0..len {
            out.push(if self.op == BitOp::ShiftLeft {
                let pair = at(Some(i + whole)) << 8 | at(Some(i + whole + 1));
                (pair << bits >> 8) as u8
            } else {
                let i = i.checked_sub(whole);
                let pair = at(i.and_then(|i| i.checked_sub(1))) << 8 | at(i);
                (pair >> bits) as u8
            });
        }
    }
}

impl FuncImpl for ItemFuncBit {
    fn func_name(&self) -> &'static str {
        match self.op {
            BitOp::Or => "|",
            BitOp::And => "&",
            BitOp::Xor => "^",
            BitOp::ShiftLeft => "<<",
            BitOp::ShiftRight => ">>",
            BitOp::Neg => "~",
        }
    }
    fn base(&self) -> Base {
        if self.is_string { Base::Str } else { Base::Int }
    }
    fn notation(&self) -> Notation {
        match self.op {
            BitOp::Neg => Notation::Call,
            _ => Notation::Operator,
        }
    }
    fn nullable_in_strict_mode(&self) -> bool {
        false
    }
    crate::func_boilerplate!();
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        // Parameters are strings of bytes here.
        let binary = session::charset::BINARY;
        let connection = std::mem::replace(&mut cx.thd.variables.collation_connection, binary);
        let second = matches!(self.op, BitOp::Or | BitOp::And | BitOp::Xor).then(|| args[1]);
        let resolved = if second.is_some() {
            cx.param_type_uses_non_param(args, FieldType::Varchar)
        } else {
            cx.param_type_is_default(&args[..1], FieldType::Varchar)
                .and_then(|()| cx.param_type_is_default(&args[1..], FieldType::Longlong))
        };
        cx.thd.variables.collation_connection = connection;
        resolved?;
        self.is_string = cx.items.bit_func_returns_binary(args[0], second);
        if self.is_string {
            let length = second
                .map_or(0, |b| cx.base(b).max_length)
                .max(cx.base(args[0]).max_length);
            // `Item_func_bit` is no `Item_func_numhybrid`: its derivation is that of any item.
            me.collation = DTCollation::new(strings::my_charset_bin, Derivation::Coercible);
            me.set_data_type_string_32(length);
        } else {
            me.set_data_type_longlong();
            me.unsigned_flag = true;
        }
        cx.reject_args(self.func_name(), args, FieldType::Vector)?;
        cx.reject_args(self.func_name(), args, FieldType::Geometry)
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let a = cx.val_int(args[0]);
        let is_shift = matches!(self.op, BitOp::ShiftLeft | BitOp::ShiftRight);
        if self.op == BitOp::Neg {
            return Ok(a?.map(|a| !a));
        }
        if matches!(a, Ok(None)) || is_shift && a.is_err() {
            return a;
        }
        // An error in the first operand does not keep the second from adding its warnings.
        let b = cx.val_int(args[1])?;
        let a = a?.expect("NULL has left already");
        Ok(b.map(|b| match self.op {
            BitOp::Or => a | b,
            BitOp::And => a & b,
            BitOp::Xor => a ^ b,
            _ if b as u64 >= 64 => 0,
            BitOp::ShiftLeft => a << b,
            _ => (a as u64 >> b) as i64,
        }))
    }
    fn str_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let mut a = Buf::new();
        if cx.val_str(args[0], &mut a)?.is_none() {
            return Ok(None);
        }
        let result = out.clear();
        match self.op {
            BitOp::Neg => result.extend(a.as_bytes().iter().map(|b| !b)),
            BitOp::ShiftLeft | BitOp::ShiftRight => {
                let Some(shift) = cx.val_int(args[1])? else {
                    return Ok(None);
                };
                self.shift(a.as_bytes(), shift as u64, result);
            }
            _ => {
                let mut b = Buf::new();
                if cx.val_str(args[1], &mut b)?.is_none() {
                    return Ok(None);
                }
                if a.len() != b.len() {
                    let args = [self.func_name().into()];
                    return Err(cx.thd.my_error(errors::ER_INVALID_BITWISE_OPERANDS_SIZE, &args));
                }
                let pairs = a.as_bytes().iter().zip(b.as_bytes());
                result.extend(pairs.map(|(a, b)| match self.op {
                    BitOp::Or => a | b,
                    BitOp::And => a & b,
                    _ => a ^ b,
                }));
            }
        }
        out.set_charset(strings::my_charset_bin);
        Ok(Some(()))
    }
    // As numbers the bytes of a string are read without a warning, but for a decimal.
    fn val_int(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        if !self.is_string {
            return self.int_op(cx, me, args);
        }
        let mut buf = Buf::new();
        let some = self.str_op(cx, me, args, &mut buf)?;
        Ok(some.map(|()| cx.string_to_int(&buf, false, -1)))
    }
    fn val_real(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        if !self.is_string {
            return Ok(self.int_op(cx, me, args)?.map(|v| v as u64 as f64));
        }
        let mut buf = Buf::new();
        let some = self.str_op(cx, me, args, &mut buf)?;
        Ok(some.map(|()| cx.string_to_double(&buf, false)))
    }
    fn val_decimal(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
        if !self.is_string {
            return Ok(self.int_op(cx, me, args)?.map(|v| cx.int_to_decimal(v, true)));
        }
        let mut buf = Buf::new();
        let some = self.str_op(cx, me, args, &mut buf)?;
        Ok(some.map(|()| cx.string_to_decimal(&buf)))
    }
}

/// `BIT_COUNT()`
#[derive(Clone)]
pub struct ItemFuncBitCount;

impl FuncImpl for ItemFuncBitCount {
    fn func_name(&self) -> &'static str {
        "bit_count"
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
        let to = TypeProperties {
            data_type: FieldType::Varchar,
            unsigned_flag: false,
            collation: DTCollation::new(strings::my_charset_bin, Derivation::Coercible),
        };
        cx.propagate_type(args[0], to)?;
        me.max_length = 21;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        if cx.items.bit_func_returns_binary(args[0], None) {
            let mut buf = Buf::new();
            let some = cx.val_str(args[0], &mut buf)?;
            return Ok(some.map(|()| buf.as_bytes().iter().map(|b| b.count_ones() as i64).sum()));
        }
        Ok(cx.val_int(args[0])?.map(|v| v.count_ones() as i64))
    }
}

/// `CEILING()`, `FLOOR()`: `Item_func_int_val`
#[derive(Clone)]
pub struct ItemFuncIntVal {
    is_ceiling: bool,
}

impl ItemFuncIntVal {
    pub fn ceiling() -> ItemFuncIntVal {
        ItemFuncIntVal { is_ceiling: true }
    }
    pub fn floor() -> ItemFuncIntVal {
        ItemFuncIntVal { is_ceiling: false }
    }
}

impl FuncImpl for ItemFuncIntVal {
    fn func_name(&self) -> &'static str {
        if self.is_ceiling { "ceiling" } else { "floor" }
    }
    fn functype(&self) -> Functype {
        if self.is_ceiling {
            Functype::Ceiling
        } else {
            Functype::Floor
        }
    }
    fn base(&self) -> Base {
        Base::Numhybrid
    }
    crate::func_boilerplate!();
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        numhybrid_resolve_type(self, cx, me, args)
    }
    fn resolve_type_inner(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.reject_geometry_vector(self.func_name(), args)?;
        let arg = &cx.items[args[0]];
        match arg.result_type() {
            ItemResult::Int => {
                me.set_data_type_longlong();
                me.unsigned_flag = arg.base.unsigned_flag;
            }
            ItemResult::Decimal => {
                let precision = arg.decimal_precision() - arg.base.decimals as u32 + (arg.base.decimals != 0) as u32;
                me.set_data_type_decimal(precision.min(crate::DECIMAL_MAX_PRECISION), 0);
                if me.max_length < DECIMAL_LONGLONG_DIGITS as u32 - 2 {
                    me.set_data_type_longlong();
                }
            }
            _ => me.set_data_type_double(),
        }
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        match cx.items[args[0]].result_type() {
            ItemResult::Int => cx.val_int(args[0]),
            ItemResult::Decimal => Ok(self
                .decimal_op(cx, me, args)?
                .map(|v| cx.decimal_to_int(&v, me.unsigned_flag))),
            _ => Ok(self.real_op(cx, me, args)?.map(|v| v as i64)),
        }
    }
    fn real_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        let round = if self.is_ceiling { f64::ceil } else { f64::floor };
        Ok(cx.val_real(args[0])?.map(round))
    }
    fn decimal_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
        let Some(v) = cx.val_decimal(args[0])? else {
            return Ok(None);
        };
        let round = if self.is_ceiling {
            my_decimal_ceiling
        } else {
            my_decimal_floor
        };
        let mut rounded = MyDecimal::default();
        let err = round(cx.thd, E_DEC_FATAL_ERROR, &v, &mut rounded);
        Ok((err <= 1).then_some(rounded))
    }
}

/// `log_10`
static LOG_10: LazyLock<[f64; 309]> =
    LazyLock::new(|| std::array::from_fn(|n| format!("1e{n}").parse().expect("a number")));

/// `my_double_round`
pub fn my_double_round(value: f64, dec: i64, dec_unsigned: bool, truncate: bool) -> f64 {
    let negative = dec < 0 && !dec_unsigned;
    if negative && dec <= -(LOG_10.len() as i64) {
        return 0.0;
    }
    let abs_dec = if negative { dec.unsigned_abs() } else { dec as u64 };
    let tmp = LOG_10.get(abs_dec as usize).copied();
    let tmp = tmp.unwrap_or_else(|| 10f64.powf(abs_dec as f64));
    let multiplied = value * tmp;
    if !negative && !multiplied.is_finite() {
        return value;
    }
    let round = match (truncate, value >= 0.0) {
        (false, _) => f64::round_ties_even,
        (true, true) => f64::floor,
        (true, false) => f64::ceil,
    };
    // The sign of `dec` as it is, even if it has none: MySQL's own test.
    if dec < 0 {
        round(value / tmp) * tmp
    } else {
        round(multiplied) / tmp
    }
}

/// `ROUND()`, `TRUNCATE()`: two arguments always.
#[derive(Clone)]
pub struct ItemFuncRound {
    pub truncate: bool,
}

impl ItemFuncRound {
    /// The integer rounded to a multiple of `10^digits`.
    fn round_int(&self, value: i128, digits: u32) -> i128 {
        let to = 10i128.pow(digits);
        let cut = value / to * to;
        if self.truncate || (value - cut).abs() < to / 2 {
            cut
        } else {
            cut + to * value.signum()
        }
    }
}

impl FuncImpl for ItemFuncRound {
    fn func_name(&self) -> &'static str {
        if self.truncate { "truncate" } else { "round" }
    }
    fn functype(&self) -> Functype {
        if self.truncate {
            Functype::Truncate
        } else {
            Functype::Round
        }
    }
    fn base(&self) -> Base {
        Base::Numhybrid
    }
    crate::func_boilerplate!();
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(&args[..1], FieldType::Newdecimal)?;
        cx.param_type_is_default(&args[1..], FieldType::Longlong)?;
        cx.reject_geometry_vector(self.func_name(), args)?;
        match cx.result_type(args[0]) {
            ItemResult::Int => {
                me.set_data_type_longlong();
                me.unsigned_flag = cx.base(args[0]).unsigned_flag;
            }
            ItemResult::Decimal => {
                let mut scale = cx.base(args[0]).decimals;
                let digits = if cx.may_eval_const_item(args[1]) {
                    let digits = cx.eval_const(&[args[1]], |cx| cx.val_int(args[1]))?.unwrap_or(0);
                    let most = DECIMAL_MAX_SCALE as i64;
                    if cx.base(args[1]).unsigned_flag && digits < 0 {
                        most
                    } else {
                        digits.clamp(-most, most)
                    }
                } else {
                    scale as i64
                };
                let mut precision = cx.items[args[0]].decimal_precision() as u8;
                if digits < scale as i64 || digits <= 0 {
                    let new_scale = digits.max(0) as u8;
                    precision = precision
                        .wrapping_sub(scale - new_scale)
                        .wrapping_add(!self.truncate as u8);
                    scale = new_scale;
                }
                me.set_data_type_decimal((precision as u32).clamp(1, crate::DECIMAL_MAX_PRECISION), scale);
            }
            _ => me.set_data_type_double(),
        }
        Ok(())
    }
    fn resolve_type_inner(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        self.resolve_type(cx, me, args)
    }
    fn int_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let Some(value) = cx.val_int(args[0])? else {
            return Ok(None);
        };
        let Some(dec) = cx.val_int(args[1])? else {
            return Ok(None);
        };
        if dec >= 0 || cx.items[args[1]].base.unsigned_flag {
            return Ok(Some(value));
        }
        let digits = dec.unsigned_abs();
        if digits > 19 {
            return Ok(Some(0));
        }
        let exact = if me.unsigned_flag {
            value as u64 as i128
        } else {
            value as i128
        };
        let v = if digits == 19 && !me.unsigned_flag && self.truncate {
            // MySQL's 10^19 is a negative number of 64 bits then.
            (value / 10_000_000_000_000_000_000u64 as i64 * 10_000_000_000_000_000_000u64 as i64) as i128
        } else {
            self.round_int(exact, digits as u32)
        };
        let fits = if me.unsigned_flag {
            v <= u64::MAX as i128
        } else {
            (i64::MIN as i128..=i64::MAX as i128).contains(&v)
        };
        if fits {
            Ok(Some(v as i64))
        } else {
            Err(raise_integer_overflow(self, cx, me, args))
        }
    }
    fn real_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        let Some(value) = cx.val_real(args[0])? else {
            return Ok(None);
        };
        let unsigned = cx.items[args[1]].base.unsigned_flag;
        let digits = cx.val_int(args[1])?;
        Ok(digits.map(|dec| my_double_round(value, dec, unsigned, self.truncate)))
    }
    fn decimal_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
        let Some(value) = cx.val_decimal(args[0])? else {
            return Ok(None);
        };
        let Some(dec) = cx.val_int(args[1])? else {
            return Ok(None);
        };
        let dec = if dec >= 0 || cx.items[args[1]].base.unsigned_flag {
            (dec as u64).min(me.decimals as u64) as i32
        } else {
            dec.max(i32::MIN as i64) as i32
        };
        let mut rounded = MyDecimal::default();
        let err = my_decimal_round(cx.thd, E_DEC_FATAL_ERROR, &value, dec, self.truncate, &mut rounded);
        Ok((err <= 1).then_some(rounded))
    }
}

/// `rand_struct`: the generator of `RAND()`, whose sequences are known to who gave it a seed.
#[derive(Clone, Copy, Debug, Default)]
struct RandStruct {
    seed1: u64,
    seed2: u64,
}

impl RandStruct {
    const MAX_VALUE: u64 = 0x3FFF_FFFF;

    /// `randominit`
    fn new(seed1: u32, seed2: u32) -> RandStruct {
        RandStruct {
            seed1: seed1 as u64 % Self::MAX_VALUE,
            seed2: seed2 as u64 % Self::MAX_VALUE,
        }
    }

    /// `my_rnd`
    fn next(&mut self) -> f64 {
        self.seed1 = (self.seed1 * 3 + self.seed2) % Self::MAX_VALUE;
        self.seed2 = (self.seed1 + self.seed2 + 33) % Self::MAX_VALUE;
        self.seed1 as f64 / Self::MAX_VALUE as f64
    }
}

/// `RAND()`
#[derive(Clone, Default)]
pub struct ItemFuncRand {
    /// Of `RAND(seed)`; `None` before the first row.
    rand: Cell<Option<RandStruct>>,
}

/// `THD::rand`, which the server seeds when the session begins
fn session_rand(thd: &mut session::Thd) -> [u32; 2] {
    if thd.rand_seeds == [0; 2] {
        let random = RandomState::new().hash_one(thd.shared.thread_id);
        thd.rand_seeds = [random as u32, (random >> 32) as u32];
    }
    thd.rand_seeds
}

impl FuncImpl for ItemFuncRand {
    fn func_name(&self) -> &'static str {
        "rand"
    }
    fn base(&self) -> Base {
        Base::Real
    }
    crate::func_boilerplate!();

    fn initial_pseudo_tables(&self) -> TableMap {
        RAND_TABLE_BIT
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        _me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Double)?;
        if args.is_empty() {
            let seeds = session_rand(cx.thd);
            binlog::session_log::note_rand(cx.thd, seeds);
        }
        cx.reject_geometry_vector("rand", args)
    }
    fn real_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        let Some(&seed) = args.first() else {
            let [seed1, seed2] = session_rand(cx.thd).map(u64::from);
            let mut rand = RandStruct { seed1, seed2 };
            let value = rand.next();
            cx.thd.rand_seeds = [rand.seed1 as u32, rand.seed2 as u32];
            return Ok(Some(value));
        };
        let known = self.rand.get().filter(|_| cx.items[seed].base.const_for_execution());
        let mut rand = match known {
            Some(rand) => rand,
            None => {
                let seed = cx.val_int(seed)?.unwrap_or(0) as u32;
                RandStruct::new(
                    seed.wrapping_mul(0x10001).wrapping_add(55555555),
                    seed.wrapping_mul(0x10000001),
                )
            }
        };
        let value = rand.next();
        self.rand.set(Some(rand));
        Ok(Some(value))
    }
    fn cleanup(&self) {
        self.rand.set(None);
    }
}

/// `SIGN()`
#[derive(Clone)]
pub struct ItemFuncSign;

impl FuncImpl for ItemFuncSign {
    fn func_name(&self) -> &'static str {
        "sign"
    }
    fn functype(&self) -> Functype {
        Functype::Sign
    }
    fn base(&self) -> Base {
        Base::Int
    }
    crate::func_boilerplate!();

    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        _me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Double)?;
        cx.reject_geometry_vector("sign", args)
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        Ok(cx.val_real(args[0])?.map(|v| (v > 0.0) as i64 - (v < 0.0) as i64))
    }
}

/// `DEGREES()`, `RADIANS()`: `Item_func_units`
#[derive(Clone)]
pub struct ItemFuncUnits {
    name: &'static str,
    mul: f64,
}

impl ItemFuncUnits {
    pub fn degrees() -> ItemFuncUnits {
        ItemFuncUnits {
            name: "degrees",
            mul: 180.0 / PI,
        }
    }
    pub fn radians() -> ItemFuncUnits {
        ItemFuncUnits {
            name: "radians",
            mul: PI / 180.0,
        }
    }
}

impl FuncImpl for ItemFuncUnits {
    fn func_name(&self) -> &'static str {
        self.name
    }
    fn functype(&self) -> Functype {
        if self.name == "degrees" {
            Functype::Degrees
        } else {
            Functype::Radians
        }
    }
    fn base(&self) -> Base {
        Base::Real
    }
    crate::func_boilerplate!();
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        _me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Double)?;
        cx.reject_geometry_vector(self.name, args)
    }
    fn real_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        let v = cx.val_real(args[0])?.map(|v| v * self.mul);
        finite(self, cx, me, args, v)
    }
}

/// `LEAST()`, `GREATEST()`: `Item_func_min_max`
#[derive(Clone)]
pub struct ItemFuncMinMax {
    is_least: bool,
    /// `m_eval_type`: in what they are compared; DATE or DATETIME although the result is text, when one of them is that.
    eval_type: FieldType,
    /// The argument of the widest date or time type, when the result is text.
    temporal_item: Option<ItemId>,
    fsp_for_string: u8,
}

impl ItemFuncMinMax {
    pub fn least() -> ItemFuncMinMax {
        ItemFuncMinMax {
            is_least: true,
            eval_type: FieldType::Invalid,
            temporal_item: None,
            fsp_for_string: 0,
        }
    }
    pub fn greatest() -> ItemFuncMinMax {
        ItemFuncMinMax {
            is_least: false,
            ..ItemFuncMinMax::least()
        }
    }

    /// The least or greatest of the values, or NULL once one is NULL.
    fn extreme<T>(
        &self,
        cx: &mut EvalContext,
        args: &[ItemId],
        mut get: impl FnMut(&mut EvalContext, ItemId) -> Val<T>,
        is_less: impl Fn(&T, &T) -> bool,
    ) -> Val<T> {
        let mut result: Option<T> = None;
        for &arg in args {
            let Some(v) = get(cx, arg)? else {
                return Ok(None);
            };
            if result.as_ref().is_none_or(|r| is_less(&v, r) == self.is_least) {
                result = Some(v);
            }
        }
        Ok(result)
    }

    fn dates(&self, cx: &mut EvalContext, args: &[ItemId], flags: u32) -> Val<DateVal> {
        let get = |cx: &mut EvalContext, id| match cx.val_date(id, flags)? {
            // What is no date is later than any (`Date_val()` has all bits set).
            None if !cx.is_null(id)? => Ok(Some(DateVal::load_date(&[0xff; 3]))),
            v => Ok(v),
        };
        self.extreme(cx, args, get, |a, b| a.for_comparison() < b.for_comparison())
    }

    /// `cmp_datetimes`; the type of the argument that the others are compared with stands in warnings.
    fn datetimes(&self, cx: &mut EvalContext, args: &[ItemId]) -> Val<DatetimeVal> {
        let as_item = self.temporal_item.unwrap_or(args[0]);
        let v = self.extreme(cx, args, |cx, id| cx.get_datetime_value(id, as_item), |a, b| a < b)?;
        Ok(v.map(TIME_from_longlong_datetime_packed))
    }

    /// The date or time as which the text it gives is computed.
    fn temporal(&self, cx: &mut EvalContext, args: &[ItemId]) -> Option<Val<CachedValue>> {
        match self.eval_type {
            FieldType::Datetime => Some(self.datetimes(cx, args).map(|v| v.map(CachedValue::Datetime))),
            FieldType::Date => Some(self.dates(cx, args, 0).map(|v| v.map(CachedValue::Date))),
            _ => None,
        }
    }

    /// `has_temporal_arg() && data_type() == MYSQL_TYPE_VARCHAR`: numbers are taken from the arguments, not from the text.
    fn is_temporal_text(&self, me: &ItemBase) -> bool {
        self.temporal_item.is_some() && me.data_type == FieldType::Varchar
    }
}

/// `temporal_rank`
fn temporal_rank(data_type: FieldType) -> u8 {
    match data_type {
        FieldType::Datetime => 5,
        FieldType::Timestamp => 4,
        FieldType::Date => 3,
        FieldType::Time => 2,
        FieldType::Year => 1,
        _ => 0,
    }
}

impl FuncImpl for ItemFuncMinMax {
    fn func_name(&self) -> &'static str {
        if self.is_least { "least" } else { "greatest" }
    }
    fn functype(&self) -> Functype {
        if self.is_least {
            Functype::Least
        } else {
            Functype::Greatest
        }
    }
    fn base(&self) -> Base {
        Base::Numhybrid
    }
    fn default_data_type(&self) -> FieldType {
        FieldType::Varchar
    }
    crate::func_boilerplate!();
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        if args.iter().all(|&a| cx.base(a).data_type == FieldType::Invalid) {
            return Ok(());
        }
        self.resolve_type_inner(cx, me, args)?;
        cx.reject_geometry_vector(self.func_name(), args)
    }
    fn resolve_type_inner(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_uses_non_param(args, FieldType::Varchar)?;
        cx.aggregate_type(me, self.func_name(), args)?;
        self.eval_type = me.data_type;
        if self.eval_type.is_string() {
            self.fsp_for_string = 0;
            self.temporal_item = None;
            let mut widest = FieldType::Invalid;
            for &arg in &*args {
                let data_type = cx.base(arg).data_type;
                if data_type.is_temporal()
                    && (self.temporal_item.is_none() || temporal_rank(data_type) > temporal_rank(widest))
                {
                    self.temporal_item = Some(arg);
                    widest = data_type;
                }
            }
            if self.temporal_item.is_some() {
                let mut width = 0;
                for &arg in &*args {
                    let fsp = match widest {
                        FieldType::Time => cx.time_precision(arg)?,
                        FieldType::Datetime | FieldType::Timestamp => cx.datetime_precision(arg)?,
                        _ => 0,
                    };
                    self.fsp_for_string = self.fsp_for_string.max(fsp);
                }
                if self.fsp_for_string > 0 {
                    let base = match widest {
                        FieldType::Time => MAX_TIME_WIDTH,
                        _ => MAX_DATETIME_WIDTH,
                    };
                    width = base + 1 + self.fsp_for_string as u32;
                }
                if width > me.max_char_length() {
                    me.set_data_type_string_32(width);
                }
                self.eval_type = match widest {
                    FieldType::Timestamp => FieldType::Datetime,
                    other => other,
                };
            }
        }
        cx.unsupported_json_comparison(args, "comparison of JSON in the LEAST and GREATEST operators");
        if me.data_type == FieldType::Json {
            me.data_type = FieldType::Varchar;
        }
        for &arg in &*args {
            cx.items[arg].base.cmp_context = Some(me.result_type());
        }
        Ok(())
    }
    fn typelib_args<'a>(&self, args: &'a [ItemId]) -> &'a [ItemId] {
        args
    }
    fn cast_to_int_type(&self, me: &ItemBase) -> ItemResult {
        if matches!(self.eval_type, FieldType::Datetime | FieldType::Date) {
            ItemResult::Int
        } else {
            me.result_type()
        }
    }
    fn int_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let unsigned = me.unsigned_flag;
        let is_less = |a: &i64, b: &i64| if unsigned { (*a as u64) < *b as u64 } else { a < b };
        self.extreme(cx, args, |cx, a| cx.val_int(a), is_less)
    }
    fn real_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        self.extreme(cx, args, |cx, a| cx.val_real(a), |a, b| a < b)
    }
    fn decimal_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
        self.extreme(cx, args, |cx, a| cx.val_decimal(a), |a, b| my_decimal_cmp(a, b).is_lt())
    }
    fn date_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DateVal> {
        self.dates(cx, args, flags)
    }
    fn time_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<TimeVal> {
        let get = |cx: &mut EvalContext, id| {
            let v = cx.val_time(id)?;
            cx.zero_if_not_null(id, v)
        };
        self.extreme(cx, args, get, |a, b| a.for_comparison() < b.for_comparison())
    }
    fn datetime_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], flags: u32) -> Val<DatetimeVal> {
        let v = self.datetimes(cx, args)?;
        Ok(v.filter(|dt| !check_date(dt, non_zero_date(dt), flags, &mut 0)))
    }
    fn str_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let cs = me.collation.collation;
        if let Some(v) = self.temporal(cx, args) {
            let mut buf = Buf::new();
            match v? {
                Some(CachedValue::Datetime(dt)) => {
                    // Text that is no date counts as 0, for which there is no text.
                    if TIME_to_longlong_datetime_packed(&dt) > 0 {
                        cx.datetime_to_string(&dt, self.fsp_for_string, &mut buf);
                    }
                }
                Some(CachedValue::Date(date)) => cx.date_to_string(date, &mut buf),
                _ => return Ok(None),
            }
            if !buf.is_empty() {
                out.copy_converted(buf.as_bytes(), buf.charset(), cs);
                return Ok(Some(()));
            }
        }
        let mut best = Buf::new();
        for (i, &arg) in args.iter().enumerate() {
            let mut value = Buf::new();
            if cx.eval_string_arg(cs, arg, &mut value)?.is_none() {
                return Ok(None);
            }
            if i == 0 || (strings::sortcmp(&value, &best, cs) < 0) == self.is_least {
                best = value;
            }
        }
        out.copy_from(best.as_bytes(), cs);
        Ok(Some(()))
    }
    fn val_int(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        if !self.is_temporal_text(me) {
            return func_val_int(self, cx, me, args);
        }
        match self.temporal(cx, args) {
            Some(v) => Ok(v?.map(|v| match v {
                CachedValue::Date(d) => d.to_int() as i64,
                CachedValue::Datetime(dt) => TIME_to_ulonglong_datetime(&dt) as i64,
                _ => unreachable!("a date or a datetime"),
            })),
            None => self.int_op(cx, me, args),
        }
    }
    fn val_real(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        if !self.is_temporal_text(me) {
            return func_val_real(self, cx, me, args);
        }
        match self.temporal(cx, args) {
            Some(v) => Ok(v?.map(|v| match v {
                CachedValue::Date(d) => d.to_double(),
                CachedValue::Datetime(dt) => TIME_to_double_datetime(&dt),
                _ => unreachable!("a date or a datetime"),
            })),
            None => self.real_op(cx, me, args),
        }
    }
    fn val_decimal(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
        if !self.is_temporal_text(me) {
            return func_val_decimal(self, cx, me, args);
        }
        match self.temporal(cx, args) {
            Some(v) => Ok(v?.map(|v| match v {
                CachedValue::Date(d) => cx.date_to_decimal(d),
                CachedValue::Datetime(dt) => cx.datetime_to_decimal(&dt),
                _ => unreachable!("a date or a datetime"),
            })),
            None => self.decimal_op(cx, me, args),
        }
    }
}

/// `Item_typecast_signed`, `Item_typecast_unsigned`
#[derive(Clone)]
pub struct ItemTypecastInt {
    unsigned: bool,
}

impl ItemTypecastInt {
    pub fn signed() -> ItemTypecastInt {
        ItemTypecastInt { unsigned: false }
    }
    pub fn unsigned() -> ItemTypecastInt {
        ItemTypecastInt { unsigned: true }
    }
}

/// How a cast is printed.
fn print_cast(p: &mut Printer, arg: ItemId, to: &str) {
    p.text("cast(");
    p.item(arg);
    p.text(" as ");
    p.text(to);
    p.text(")");
}

impl FuncImpl for ItemTypecastInt {
    fn func_name(&self) -> &'static str {
        if self.unsigned {
            "cast_as_unsigned"
        } else {
            "cast_as_signed"
        }
    }
    fn functype(&self) -> Functype {
        Functype::Typecast
    }
    fn base(&self) -> Base {
        Base::Int
    }
    crate::func_boilerplate!();

    fn init(&mut self, me: &mut ItemBase) {
        me.unsigned_flag = self.unsigned;
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        _me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.reject_geometry_vector(self.func_name(), args)?;
        cx.propagate_inherited_type(args[0], cx.type_properties(FieldType::Longlong))
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let from = cx.items.cast_to_int_type(args[0]);
        if from == ItemResult::Decimal && self.unsigned {
            return Ok(cx.val_decimal(args[0])?.map(|v| cx.decimal_to_int(&v, !v.sign)));
        }
        if from != ItemResult::String || cx.items[args[0]].base.is_temporal() {
            return cx.val_int(args[0]);
        }
        let mut buf = Buf::new();
        let some = cx.val_str(args[0], &mut buf)?;
        Ok(some.map(|()| cx.string_to_int(&buf, true, self.unsigned as i32)))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        print_cast(p, args[0], if self.unsigned { "unsigned" } else { "signed" });
    }
}

/// `CAST(a AS DECIMAL(length, dec))`
#[derive(Clone)]
pub struct ItemTypecastDecimal {
    pub length: u32,
    pub dec: u8,
}

impl FuncImpl for ItemTypecastDecimal {
    fn func_name(&self) -> &'static str {
        "cast_as_decimal"
    }
    fn functype(&self) -> Functype {
        Functype::Typecast
    }
    fn base(&self) -> Base {
        Base::Decimal
    }
    crate::func_boilerplate!();

    fn init(&mut self, me: &mut ItemBase) {
        me.set_data_type_decimal(self.length, self.dec);
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        _me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.reject_args("cast_as_decimal", args, FieldType::Vector)?;
        cx.propagate_inherited_type(args[0], cx.type_properties(FieldType::Newdecimal))
    }
    fn decimal_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal> {
        let Some(v) = cx.val_decimal(args[0])? else {
            return Ok(None);
        };
        let mut rounded = MyDecimal::default();
        my_decimal_round(cx.thd, E_DEC_FATAL_ERROR, &v, me.decimals as i32, false, &mut rounded);
        if self.length as i32 - (self.dec as i32) < my_decimal_intg(&rounded) {
            let sign = rounded.sign;
            max_my_decimal(&mut rounded, self.length as i32, self.dec as i32);
            rounded.sign = sign;
            let name = me.item_name.name.as_deref().unwrap_or(b"(null)");
            cx.warn_checked(errors::ER_WARN_DATA_OUT_OF_RANGE, &[name.into(), 1.into()])?;
        }
        Ok(Some(rounded))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        print_cast(p, args[0], &format!("decimal({},{})", self.length, self.dec));
    }
}

/// `CAST(a AS FLOAT)`, `CAST(a AS DOUBLE)`
#[derive(Clone)]
pub struct ItemTypecastReal {
    pub as_double: bool,
}

impl FuncImpl for ItemTypecastReal {
    fn func_name(&self) -> &'static str {
        "cast_as_real"
    }
    fn functype(&self) -> Functype {
        Functype::Typecast
    }
    fn base(&self) -> Base {
        Base::Real
    }
    crate::func_boilerplate!();

    fn init(&mut self, me: &mut ItemBase) {
        if !self.as_double {
            me.set_data_type_float();
        }
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        _me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.reject_args("cast_as_real", args, FieldType::Vector)?;
        cx.propagate_inherited_type(args[0], cx.type_properties(FieldType::Double))
    }
    fn real_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<f64> {
        let v = cx.val_real(args[0])?.map(|v| {
            if self.as_double {
                v
            } else if v.abs() > f32::MAX as f64 {
                f64::INFINITY
            } else {
                v as f32 as f64
            }
        });
        finite(self, cx, me, args, v)
    }
    fn val_str(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()> {
        let Some(v) = self.real_op(cx, me, args)? else {
            return Ok(None);
        };
        real_to_string(v, me.data_type, out);
        Ok(Some(()))
    }
    fn val_int(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        match self.real_op(cx, me, args)? {
            Some(v) if v <= i64::MIN as f64 || v >= i64::MAX as f64 => Err(raise_integer_overflow(self, cx, me, args)),
            v => Ok(v.map(|v| v.round_ties_even() as i64)),
        }
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        print_cast(p, args[0], if self.as_double { "double" } else { "float" });
    }
}

/// `Item::val_string_from_real`: the shortest text that is the number.
pub fn real_to_string(v: f64, data_type: FieldType, out: &mut SqlString) {
    let (arg, width) = if data_type == FieldType::Float {
        (GcvtArg::Float, MAX_FLOAT_STR_LENGTH)
    } else {
        (GcvtArg::Double, MAX_DOUBLE_STR_LENGTH)
    };
    let mut buffer = [0; 64];
    let (length, _) = my_gcvt(v, arg, width, &mut buffer);
    out.copy_from(&buffer[..length], my_charset_numeric);
}

/// `MY_INT32_NUM_DECIMAL_DIGITS`
const INT32_DIGITS: u32 = 11;

/// Integer functions of one string: name, length of the result, and the value from its bytes and character set.
macro_rules! of_string {
    ($($(#[$doc:meta])* $type:ident $name:literal $length:expr, |$s:ident| $value:expr;)*) => {$(
        $(#[$doc])*
        #[derive(Clone)]
        pub struct $type;

        impl FuncImpl for $type {
            fn func_name(&self) -> &'static str {
                $name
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
                cx.param_type_is_default(args, FieldType::Varchar)?;
                me.max_length = $length;
                Ok(())
            }
            fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
                let mut buf = Buf::new();
                if cx.val_str(args[0], &mut buf)?.is_none() {
                    return Ok(None);
                }
                let $s = &*buf;
                Ok(Some($value))
            }
        }
    )*};
}

of_string! {
    ItemFuncLength "length" INT32_DIGITS, |s| s.len() as i64;
    ItemFuncBitLength "bit_length" INT32_DIGITS, |s| s.len() as i64 * 8;
    ItemFuncCharLength "char_length" INT32_DIGITS, |s| s.numchars() as i64;
    ItemFuncAscii "ascii" 4, |s| s.as_bytes().first().map_or(0, |&b| b as i64);
    /// The first character: the number that its bytes make.
    ItemFuncOrd "ord" 21, |s| {
        let bytes = s.as_bytes();
        let length = if s.charset().use_mb() { s.charset().ismbchar(bytes) } else { 0 };
        bytes[..length.max(1).min(bytes.len())].iter().fold(0, |v, &b| v << 8 | b as i64)
    };
}

/// `COERCIBILITY()`
#[derive(Clone)]
pub struct ItemFuncCoercibility;

impl FuncImpl for ItemFuncCoercibility {
    fn func_name(&self) -> &'static str {
        "coercibility"
    }
    fn base(&self) -> Base {
        Base::Int
    }
    crate::func_boilerplate!();

    fn null_on_null(&self) -> bool {
        false
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        cx.param_type_is_default(args, FieldType::Varchar)?;
        me.max_length = 10;
        me.nullable = false;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        Ok(Some(cx.items[args[0]].base.collation.derivation as i64))
    }
}

/// `LOCATE()`, `POSITION()`, `INSTR()`: the string, what is looked for, and from which character on.
#[derive(Clone)]
pub struct ItemFuncLocate {
    pub is_instr: bool,
}

impl FuncImpl for ItemFuncLocate {
    fn func_name(&self) -> &'static str {
        if self.is_instr { "instr" } else { "locate" }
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
        let strings = args.len().min(2);
        cx.param_type_is_default(&args[..strings], FieldType::Varchar)?;
        cx.param_type_is_default(&args[strings..], FieldType::Longlong)?;
        me.max_length = INT32_DIGITS;
        me.collation = cx.agg_for_string_result(self.func_name(), &mut args[..1])?;
        let collation = me.collation;
        cx.simplify_string_args(&collation, &mut args[1..2])
    }
    fn int_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let cs = me.collation.collation;
        let (mut haystack, mut needle) = (Buf::new(), Buf::new());
        if cx.eval_string_arg(cs, args[0], &mut haystack)?.is_none()
            || cx.eval_string_arg(cs, args[1], &mut needle)?.is_none()
        {
            return Ok(None);
        }
        let (mut start_byte, mut start_pos) = (0, 0);
        if let Some(&from) = args.get(2) {
            match cx.val_int(from)? {
                None => return Ok(None),
                Some(from) if from <= 0 => return Ok(Some(0)),
                Some(from) => start_pos = from - 1,
            }
            if start_pos > haystack.numchars() as i64 {
                return Ok(Some(0));
            }
            start_byte = haystack.charpos(start_pos as usize, 0);
        }
        if needle.is_empty() {
            return Ok(Some(start_pos + 1));
        }
        let rest = haystack.as_bytes().get(start_byte..).unwrap_or_default();
        let found = cs.strstr(rest, needle.as_bytes());
        Ok(Some(found.map_or(0, |found| found.mb_len as i64 + start_pos + 1)))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        // Both are written as LOCATE, which takes them the other way round.
        p.text("locate(");
        p.item(args[1]);
        p.text(",");
        p.item(args[0]);
        for &from in &args[2..] {
            p.text(",");
            p.item(from);
        }
        p.text(")");
    }
}

/// `FIELD()`
#[derive(Clone)]
pub struct ItemFuncField {
    cmp_type: ItemResult,
}

impl Default for ItemFuncField {
    fn default() -> ItemFuncField {
        ItemFuncField {
            cmp_type: ItemResult::String,
        }
    }
}

impl ItemFuncField {
    /// The place of the first of the others that equals the first.
    fn find<T>(
        cx: &mut EvalContext,
        args: &[ItemId],
        mut get: impl FnMut(&mut EvalContext, ItemId) -> Val<T>,
        is_equal: impl Fn(&T, &T) -> bool,
    ) -> Val<i64> {
        let Some(wanted) = get(cx, args[0])? else {
            return Ok(Some(0));
        };
        for (i, &arg) in args.iter().enumerate().skip(1) {
            if get(cx, arg)?.is_some_and(|v| is_equal(&v, &wanted)) {
                return Ok(Some(i as i64));
            }
        }
        Ok(Some(0))
    }
}

impl FuncImpl for ItemFuncField {
    fn func_name(&self) -> &'static str {
        "field"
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
        cx.param_type_uses_non_param(args, FieldType::Varchar)?;
        me.nullable = false;
        me.max_length = INT32_DIGITS;
        let types = args.iter().map(|&a| cx.result_type(a));
        self.cmp_type = types.reduce(item_cmp_type).expect("it has two arguments at least");
        if self.cmp_type == ItemResult::String {
            me.collation = cx.agg_for_string_result("field", &mut args[..1])?;
            let collation = me.collation;
            cx.simplify_string_args(&collation, &mut args[1..])?;
        }
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        match self.cmp_type {
            ItemResult::String => {
                let cs = me.collation.collation;
                let get = |cx: &mut EvalContext, id| {
                    let mut buf = Buf::new();
                    Ok(cx.eval_string_arg(cs, id, &mut buf)?.map(|()| buf))
                };
                ItemFuncField::find(cx, args, get, |a, b| strings::sortcmp(a, b, cs) == 0)
            }
            ItemResult::Int => ItemFuncField::find(cx, args, |cx, a| cx.val_int(a), |a, b| a == b),
            ItemResult::Decimal => {
                ItemFuncField::find(cx, args, |cx, a| cx.val_decimal(a), |a, b| my_decimal_cmp(a, b).is_eq())
            }
            _ => ItemFuncField::find(cx, args, |cx, a| cx.val_real(a), |a, b| a == b),
        }
    }
}

/// `FIND_IN_SET()`
#[derive(Clone, Default)]
pub struct ItemFuncFindInSet {
    cmp_collation: DTCollation,
}

impl FuncImpl for ItemFuncFindInSet {
    fn func_name(&self) -> &'static str {
        "find_in_set"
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
        cx.param_type_is_default(args, FieldType::Varchar)?;
        me.max_length = INT32_DIGITS;
        self.cmp_collation = cx.agg_for_comparison("find_in_set", args)?;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let mut wanted = Buf::new();
        if cx.val_str(args[0], &mut wanted)?.is_none() {
            return Ok(None);
        }
        let mut list = Buf::new();
        if let ItemKind::Field(_) = &cx.items[args[1]].kind
            && let Some(field) = cx.items.field_of(args[1])
            && let handler::FieldKind::Set { typelib, .. } = &field.kind
        {
            // In a SET the place in its definition counts.
            let typelib = typelib.clone();
            let Some(bits) = cx.val_int(args[1])? else {
                return Ok(None);
            };
            let mut names = typelib.names.iter();
            let place = names.position(|name| name.eq_ignore_ascii_case(wanted.as_bytes()));
            let place = place.map_or(0, |i| i + 1);
            return Ok(Some(if place != 0 && bits as u64 & 1 << (place - 1) != 0 {
                place as i64
            } else {
                0
            }));
        }
        if cx.val_str(args[1], &mut list)?.is_none() {
            return Ok(None);
        }
        let cs = self.cmp_collation.collation;
        let list = list.as_bytes();
        let (mut begin, mut end, mut position, mut last) = (0, 0, 0, 0);
        loop {
            let (length, wc) = cs.mb_wc(&list[end..]);
            if length <= 0 {
                let is_empty_at_end = end == begin && wanted.is_empty() && last == ',' as u32;
                return Ok(Some(if is_empty_at_end { position + 1 } else { 0 }));
            }
            last = wc;
            let next = end + length as usize;
            let is_separator = wc == ',' as u32;
            if is_separator || next == list.len() {
                position += 1;
                let item_end = if is_separator { end } else { next };
                if cs.strnncoll(&list[begin..item_end], wanted.as_bytes(), false) == 0 {
                    return Ok(Some(position));
                }
                begin = next;
            }
            end = next;
        }
    }
}
