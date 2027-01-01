// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_func.cc, sql/item_func.h (Item_rollup_group_item), sql/item_sum.cc (Item_func_grouping,
// Item_rollup_sum_switcher), sql/sql_executor.cc (has_rollup_result).

//! What GROUP BY ... WITH ROLLUP puts around expressions of the group and around aggregates.
//! A level is how many of the expressions of GROUP BY have a value in the row; the others are NULL.

use crate::*;
use handler::FieldType;
use json::JsonWrapper;
use mysys::my_decimal::MyDecimal;
use session::Reported;
use std::cell::Cell;

/// `INT_MAX`: no row of a rollup.
pub const NO_ROLLUP_LEVEL: usize = usize::MAX;

/// `Item_rollup_group_item`: the expression, or NULL in the rows that leave it out.
#[derive(Clone)]
pub struct ItemRollupGroupItem {
    pub min_level: usize,
    pub level: Cell<usize>,
}

impl ItemRollupGroupItem {
    pub fn new(min_level: usize) -> ItemRollupGroupItem {
        ItemRollupGroupItem {
            min_level,
            level: NO_ROLLUP_LEVEL.into(),
        }
    }

    fn is_null(&self) -> bool {
        self.level.get() <= self.min_level
    }
}

/// The values of each type: NULL, or those of the argument.
macro_rules! pass {
    ($($name:ident($($arg:ident: $type:ty),*) -> $result:ty = $value:ident;)*) => {$(
        fn $name(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId], $($arg: $type),*) -> Val<$result> {
            if self.is_null() { Ok(None) } else { cx.$value(args[0], $($arg),*) }
        }
    )*};
}

impl FuncImpl for ItemRollupGroupItem {
    fn func_name(&self) -> &'static str {
        "rollup_group_item"
    }
    fn functype(&self) -> Functype {
        Functype::RollupGroupItem
    }
    fn base(&self) -> Base {
        Base::Numhybrid
    }
    fn null_on_null(&self) -> bool {
        false
    }
    fn used_tables(&self, items: &Items, _: &ItemBase, args: &[ItemId], gathered: TableMap) -> TableMap {
        match items[args[0]].base.const_for_execution() {
            true => gathered | RAND_TABLE_BIT,
            false => gathered,
        }
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        let (name, hidden) = (me.item_name.clone(), me.hidden);
        me.set_data_type_from_item(cx.base(args[0]));
        (me.item_name, me.hidden, me.nullable) = (name, hidden, true);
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
    pass! {
        int_op() -> i64 = val_int;
        real_op() -> f64 = val_real;
        decimal_op() -> MyDecimal = val_decimal;
        date_op(flags: u32) -> DateVal = val_date;
        time_op() -> TimeVal = val_time;
        datetime_op(flags: u32) -> DatetimeVal = val_datetime;
        str_op(out: &mut SqlString) -> () = val_str;
    }
    fn val_json<'b>(
        &self,
        cx: &mut EvalContext,
        _: &ItemBase,
        args: &[ItemId],
        buf: &'b mut SqlString,
    ) -> Val<JsonWrapper<'b>> {
        if self.is_null() {
            Ok(None)
        } else {
            cx.val_json(args[0], buf)
        }
    }
    fn print(&self, p: &mut Printer, _: &ItemBase, args: &[ItemId]) {
        if p.has(QT_HIDE_ROLLUP_FUNCTIONS) {
            return p.item(args[0]);
        }
        p.text("rollup_group_item(");
        p.item(args[0]);
        p.text(&format!(",{})", self.min_level));
    }
    fn eq_specific(&self, other: &dyn FuncImpl) -> bool {
        let other = other.as_any().downcast_ref::<ItemRollupGroupItem>();
        other.is_some_and(|o| o.min_level == self.min_level)
    }
    func_boilerplate!();
}

/// `Item_func_grouping`: which of the expressions are left out of the row, as bits.
#[derive(Clone, Default)]
pub struct ItemFuncGrouping {
    all_tables_map: TableMap,
}

impl FuncImpl for ItemFuncGrouping {
    fn func_name(&self) -> &'static str {
        "grouping"
    }
    fn functype(&self) -> Functype {
        Functype::Grouping
    }
    fn base(&self) -> Base {
        Base::Int
    }
    fn null_on_null(&self) -> bool {
        false
    }
    fn used_tables(&self, _: &Items, _: &ItemBase, _: &[ItemId], gathered: TableMap) -> TableMap {
        gathered | self.all_tables_map
    }
    fn resolve_type(
        &mut self,
        cx: &mut ResolveContext,
        me: &mut ItemBase,
        args: &mut [ItemId],
    ) -> Result<(), Reported> {
        me.data_type = FieldType::Longlong;
        me.nullable = false;
        self.all_tables_map = cx.names.check_grouping(cx.thd, args.len())?;
        Ok(())
    }
    fn int_op(&self, cx: &mut EvalContext, _: &ItemBase, args: &[ItemId]) -> Val<i64> {
        let bits = args.iter().fold(0u64, |bits, &arg| {
            let arg = cx.items.real_item(arg);
            bits << 1 | u64::from(cx.items.has_rollup_result(arg))
        });
        Ok(Some(bits as i64))
    }
    func_boilerplate!();
}

/// `Item_rollup_sum_switcher`: the aggregate of each level. `levels[n]` is that of the rows that are alike in the first `n` expressions;
/// that of the whole group is the aggregate itself.
pub struct RollupLevels {
    pub levels: Vec<Box<dyn SumImpl>>,
    pub level: Cell<usize>,
}

impl ItemSum {
    /// `create_rollup_switcher`
    pub fn add_rollup_levels(&mut self, levels: Vec<Box<dyn SumImpl>>) {
        let level = NO_ROLLUP_LEVEL.into();
        self.rollup = Some(Box::new(RollupLevels { levels, level }));
    }

    /// `current_arg`
    pub fn current(&self) -> &dyn SumImpl {
        let of_level = self.rollup.as_ref().and_then(|r| r.levels.get(r.level.get()));
        of_level.map_or(&*self.imp, |imp| &**imp)
    }

    pub fn clear(&self) {
        self.imp.clear();
        for imp in self.rollup.iter().flat_map(|r| &r.levels) {
            imp.clear();
        }
    }
}

impl EvalContext<'_> {
    /// `reset_and_add_for_rollup`, `aggregator_add_all`: a row, before which the levels from `reset` on begin a new group.
    pub fn add_row_to_levels(&mut self, id: ItemId, reset: usize) -> Result<(), Reported> {
        let Item { base, kind } = &self.items[id];
        let ItemKind::Sum(sum) = kind else {
            unreachable!("only aggregates take rows");
        };
        let levels = sum.rollup.iter().flat_map(|r| &r.levels);
        for (level, imp) in levels.chain([&sum.imp]).enumerate() {
            if level >= reset {
                imp.clear();
            }
            imp.add(self, base, sum)?;
        }
        Ok(())
    }
}

impl Items {
    /// `has_rollup_result`: whether the item is NULL since the row leaves out an expression.
    pub fn has_rollup_result(&self, id: ItemId) -> bool {
        match &self[id].kind {
            ItemKind::Func(f) => {
                let group = f.imp.as_any().downcast_ref::<ItemRollupGroupItem>();
                group.is_some_and(ItemRollupGroupItem::is_null) || f.args.iter().any(|&a| self.has_rollup_result(a))
            }
            ItemKind::Cache(c) => self.has_rollup_result(c.example),
            ItemKind::Cond(c) => c.list.iter().any(|&a| self.has_rollup_result(a)),
            _ => false,
        }
    }

    /// `SetRollupLevel` for one item.
    pub fn set_rollup_level(&self, id: ItemId, level: usize) {
        match &self[id].kind {
            ItemKind::Sum(s) => {
                if let Some(rollup) = &s.rollup {
                    rollup.level.set(level);
                }
            }
            ItemKind::Func(f) => {
                if let Some(group) = f.imp.as_any().downcast_ref::<ItemRollupGroupItem>() {
                    group.level.set(level);
                }
            }
            _ => {}
        }
    }
}
