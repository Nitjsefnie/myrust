// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_func.h, sql/item_func.cc.

use crate::{EvalContext, Functype, ItemBase, ItemId, Items, MyDecimal, MysqlTime, ResolveContext, SqlString, Val};
use handler::ItemResult;
use session::Reported;
use smallvec::SmallVec;

/// `Item_func`: what every function has. `imp` is what differs.
pub struct ItemFunc {
    pub args: SmallVec<[ItemId; 3]>,
    pub imp: Box<dyn FuncImpl>,
}

/// A function: MySQL's `Item_func_…` without what `Item_func` does for all of them.
///
/// `me` is the function's own base, `args` its arguments. A value function is only called on a resolved item. A type of function that
/// computes in one type (`Item_int_func`, `Item_str_func`, …) implements that `val_…` and lets `convert` derive the others: see
/// `val_from`.
pub trait FuncImpl: Send {
    /// As it is printed: `length`, `+`, …
    fn func_name(&self) -> &'static str;
    fn functype(&self) -> Functype {
        Functype::Unknown
    }
    /// `resolve_type`: type, length, decimals, collation and nullability from those of the arguments.
    fn resolve_type(&mut self, cx: &mut ResolveContext, me: &mut ItemBase, args: &mut [ItemId])
    -> Result<(), Reported>;
    /// `val_int` and the others: `None` is SQL NULL.
    fn val_int(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64>;
    fn val_real(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<f64>;
    fn val_decimal(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<MyDecimal>;
    /// Writes into `out`; what was there is gone.
    fn val_str(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], out: &mut SqlString) -> Val<()>;
    fn get_date(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId], flags: u32) -> Val<MysqlTime>;
    fn get_time(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<MysqlTime>;
    /// `print`: `name(arg,arg)` unless the function is written otherwise.
    fn print(&self, items: &Items, args: &[ItemId], out: &mut Vec<u8>, query_type: u32) {
        out.extend_from_slice(self.func_name().as_bytes());
        out.push(b'(');
        for (i, &arg) in args.iter().enumerate() {
            if i > 0 {
                out.push(b',');
            }
            items.print(arg, out, query_type);
        }
        out.push(b')');
    }
    fn numeric_result_type(&self, me: &ItemBase) -> ItemResult {
        me.result_type()
    }
    /// `eq`'s part beyond name and arguments.
    fn eq_specific(&self, _other: &dyn FuncImpl) -> bool {
        true
    }
    /// `get_initial_pseudo_tables`: `RAND_TABLE_BIT` for what differs from row to row.
    fn initial_pseudo_tables(&self) -> u64 {
        0
    }
    fn as_any(&self) -> &dyn std::any::Any;
    fn boxed_clone(&self) -> Box<dyn FuncImpl>;
}
