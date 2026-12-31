// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_func.h, sql/item_func.cc.

//! The arithmetic operators. The other functions of `item_func.cc` are not ported yet.

use crate::*;
use handler::{FieldType, ItemResult};
use mysys::decimal::{E_DEC_DIV_ZERO, E_DEC_FATAL_ERROR, E_DEC_OVERFLOW};
use mysys::my_decimal::*;
use session::Reported;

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
