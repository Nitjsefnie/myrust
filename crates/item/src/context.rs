// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item.h, sql/table.h.

use crate::{CachedValue, ItemField, ItemId, ItemSubselect, Items, Printer, QueryExpressionId, TableId, Val};
use handler::{Record, Table};
use session::{Reported, Thd};

/// The tables of a statement, by `TableId`: opened ones and the temporary ones of its execution.
#[derive(Default)]
pub struct OpenTables {
    pub tables: Vec<Option<Box<Table>>>,
}

impl std::ops::Index<TableId> for OpenTables {
    type Output = Table;
    #[inline]
    fn index(&self, id: TableId) -> &Table {
        self.tables[id.0 as usize].as_deref().expect("the table is open")
    }
}

impl std::ops::IndexMut<TableId> for OpenTables {
    #[inline]
    fn index_mut(&mut self, id: TableId) -> &mut Table {
        self.tables[id.0 as usize].as_deref_mut().expect("the table is open")
    }
}

/// What evaluating needs beside the item: passed down through every `val_…`.
pub struct EvalContext<'a> {
    pub thd: &'a mut Thd,
    pub items: &'a Items,
    pub tables: &'a mut OpenTables,
    pub services: &'a dyn ExprServices,
}

impl<'a> EvalContext<'a> {
    pub fn is_error(&mut self) -> bool {
        self.thd.da().is_error()
    }
}

/// What an expression asks of the crates above this one.
pub trait ExprServices {
    /// Runs a subquery until its first row (or all of it, when it is materialized) and leaves the values in its `ItemSubselect`.
    /// `Ok(false)`: it had no row.
    fn exec_subquery(&self, cx: &mut EvalContext, query: QueryExpressionId, item: ItemId) -> Result<bool, Reported>;
    /// Calls a stored function with its arguments; the value lands in the item's result field.
    fn call_function(&self, cx: &mut EvalContext, item: ItemId) -> Val<()>;
    /// The value of a variable of the stored program that runs (`Item_splocal::this_item`).
    fn sp_local(&self, _cx: &mut EvalContext, _offset: u32) -> Result<CachedValue, Reported> {
        unreachable!("a variable of a stored program is only read in one")
    }
    /// The row that `VALUES(col)` reads (`TABLE::insert_values`).
    fn insert_values<'a>(&'a self, tables: &'a OpenTables, table: TableId) -> &'a Record {
        let row = tables[table].insert_values.as_deref();
        row.expect("VALUES() is only read in ON DUPLICATE KEY UPDATE")
    }
    /// The table a trigger belongs to, and its row after the change (`NEW`) or before it (`OLD`).
    fn trigger_row<'a>(&'a self, _tables: &'a OpenTables, _new_row: bool) -> (&'a Table, &'a Record) {
        unreachable!("NEW and OLD are only read in a trigger")
    }
    /// Writes the value of a column of a table that was found to be constant, in quotes, instead of its name.
    fn print_const_field(&self, _p: &mut Printer, _field: &ItemField) -> bool {
        false
    }
    /// Writes the text of a subquery, with its parentheses; of a window as it stands after `OVER`.
    fn print_subquery(&self, p: &mut Printer, _item: ItemId, _subselect: &ItemSubselect) {
        p.text("(subquery)");
    }
    fn print_window(&self, _p: &mut Printer, _window: u32) {}
}

/// For constants that are evaluated while resolving: a subquery or a stored function is no constant then.
pub struct NoServices;

impl ExprServices for NoServices {
    fn exec_subquery(&self, _: &mut EvalContext, _: QueryExpressionId, _: ItemId) -> Result<bool, Reported> {
        unreachable!("a subquery is not evaluated while resolving")
    }
    fn call_function(&self, _: &mut EvalContext, _: ItemId) -> Val<()> {
        unreachable!("a stored function is not evaluated while resolving")
    }
}

/// What `fix_fields` needs: names are looked up by the crate above, which owns the query blocks.
pub struct ResolveContext<'a> {
    pub thd: &'a mut Thd,
    pub items: &'a mut Items,
    pub tables: &'a mut OpenTables,
    pub names: &'a mut dyn NameResolver,
    /// `LEX::is_view_context_analysis`: a view is being made; constants are not evaluated.
    pub view_context_analysis: bool,
}

impl ResolveContext<'_> {
    /// To evaluate a constant (`may_evaluate_const`).
    pub fn eval(&mut self) -> EvalContext<'_> {
        EvalContext {
            thd: self.thd,
            items: self.items,
            tables: self.tables,
            services: &NoServices,
        }
    }
}

/// `Name_resolution_context` and `Item_field::fix_fields`' search.
pub trait NameResolver {
    /// Finds what the column reference `item` means and resolves it (`Items::set_field`), or puts another item in its place, such as a
    /// reference (`ItemKind::Ref`). The columns read are marked in the `read_set` of the table.
    fn resolve_field(
        &mut self,
        thd: &mut Thd,
        items: &mut Items,
        tables: &mut OpenTables,
        item: &mut ItemId,
    ) -> Result<(), Reported>;
    /// Finds what an `ItemKind::Ref` without a target means, or puts another item in its place. A reference it leaves is finished by
    /// `fix_fields`: its properties, and that it has one column.
    fn resolve_ref(
        &mut self,
        thd: &mut Thd,
        items: &mut Items,
        tables: &mut OpenTables,
        item: &mut ItemId,
    ) -> Result<(), Reported>;
    /// Resolves the query of a subquery item.
    fn resolve_subquery(
        &mut self,
        thd: &mut Thd,
        items: &mut Items,
        tables: &mut OpenTables,
        item: &mut ItemId,
    ) -> Result<(), Reported>;
    /// Whether an item is resolved as part of a condition whose operands all have to hold, for the first time (`resolve_place`,
    /// `condition_context`, `first_execution`).
    fn in_and_condition(&self) -> bool {
        false
    }
    /// It is the whole of WHERE (`where_cond() == this`).
    fn is_where_cond(&self, _item: ItemId) -> bool {
        false
    }
    /// `is_outer_field`: the column's table stands in an outer join.
    fn is_outer_field(&self, _items: &Items, _field: ItemId) -> bool {
        false
    }
    /// `LEX::locate_var_assignment`: the statement has an `@name := x`, too.
    fn assigns_variable(&self, _items: &Items, _name: &[u8]) -> bool {
        false
    }
    /// `Item_sum::init_sum_func_check`, before the arguments of an aggregate are resolved, and `check_sum_func` after it: they work on the
    /// nesting of the query blocks.
    fn init_sum_func_check(&mut self, thd: &mut Thd, items: &mut Items, item: ItemId) -> Result<(), Reported>;
    fn check_sum_func(&mut self, thd: &mut Thd, items: &mut Items, item: &mut ItemId) -> Result<(), Reported>;
}
