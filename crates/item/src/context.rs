// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item.h, sql/table.h.

use crate::{ItemField, ItemId, ItemSubselect, Items, Printer, QueryBlockId, QueryExpressionId, TableId, TableMap};
use handler::{Record, Table};
use session::{Reported, SecurityContext, Thd};
use std::any::Any;
use std::sync::Arc;

/// The tables of a statement, by `TableId`.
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
    /// Runs a subquery and leaves the values in its `ItemSubselect`.
    /// `Ok(false)`: it had no row.
    fn exec_subquery(&self, cx: &mut EvalContext, query: QueryExpressionId, item: ItemId) -> Result<bool, Reported>;
    /// The row that `VALUES(col)` reads (`TABLE::insert_values`).
    fn insert_values<'a>(&'a self, tables: &'a OpenTables, table: TableId) -> &'a Record {
        let row = tables[table].insert_values.as_deref();
        row.expect("VALUES() is only read in ON DUPLICATE KEY UPDATE")
    }
    /// `test_quick_select` for the rows that the tables before now have: a `RangeOfRow` of the crate `query`
    fn range_of_row(&self, _: &mut EvalContext, _: QueryBlockId, _tab: usize) -> Result<Box<dyn Any>, Reported> {
        unreachable!("only a plan that runs looks for ranges")
    }
    /// Writes the value of a column of a constant table instead of its name.
    fn print_const_field(&self, _p: &mut Printer, _field: &ItemField) -> bool {
        false
    }
    /// The number in `performance_schema.threads` of a session.
    fn pfs_thread_id(&self, _processlist_id: i64) -> Option<i64> {
        None
    }
    /// Writes the text of a subquery, with its parentheses; of a window as it stands after `OVER`.
    fn print_subquery(&self, p: &mut Printer, _item: ItemId, _subselect: &ItemSubselect) {
        p.text("(subquery)");
    }
    fn print_window(&self, _p: &mut Printer, _window: u32) {}
}

/// Where no subquery can be: see [`ResolveContext::eval_const`].
pub struct NoServices;

impl ExprServices for NoServices {
    fn exec_subquery(&self, _: &mut EvalContext, _: QueryExpressionId, _: ItemId) -> Result<bool, Reported> {
        unreachable!("a subquery is not evaluated while resolving")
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
    /// `condition_context`: only ANDs stand above it.
    pub in_ands: bool,
}

impl ResolveContext<'_> {
    /// Evaluates what the constants `ids` are for. A subquery without tables is one, too, and is run.
    pub fn eval_const<T>(
        &mut self,
        ids: &[ItemId],
        f: impl FnOnce(&mut EvalContext) -> Result<T, Reported>,
    ) -> Result<T, Reported> {
        if !ids.iter().any(|&id| self.items[id].base.has(crate::PROP_SUBQUERY)) {
            return f(&mut self.eval());
        }
        let (mut f, mut result) = (Some(f), None);
        let run = &mut |cx: &mut EvalContext| result = f.take().map(|f| f(cx));
        self.names
            .eval_with_subqueries(self.thd, self.items, self.tables, ids, run)?;
        result.expect("it was called")
    }

    /// To evaluate a constant without subqueries.
    pub fn eval(&mut self) -> EvalContext<'_> {
        EvalContext {
            thd: self.thd,
            items: self.items,
            tables: self.tables,
            services: &NoServices,
        }
    }
}

/// `enum_mark_columns`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MarkColumns {
    #[default]
    None,
    Read,
    Write,
    Temp,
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
    fn resolve_subquery(
        &mut self,
        thd: &mut Thd,
        items: &mut Items,
        tables: &mut OpenTables,
        item: &mut ItemId,
    ) -> Result<(), Reported>;
    /// Optimizes the subqueries in `ids` and calls `f` with what can run them.
    fn eval_with_subqueries(
        &mut self,
        _thd: &mut Thd,
        _items: &mut Items,
        _tables: &mut OpenTables,
        _ids: &[ItemId],
        _f: &mut dyn FnMut(&mut EvalContext),
    ) -> Result<(), Reported> {
        unreachable!("there is no subquery")
    }
    /// `Name_resolution_context::security_ctx`
    fn security_ctx(&self, _context: u32) -> Option<Arc<SecurityContext>> {
        None
    }
    /// For GROUPING(): gives the tables of the query.
    fn check_grouping(&self, thd: &mut Thd, args: usize) -> Result<TableMap, Reported>;
    /// WHERE is being resolved (`RESOLVE_CONDITION`) for the first time (`first_execution`).
    fn in_condition(&self) -> bool {
        false
    }
    /// It is the whole of WHERE.
    fn is_where_cond(&self, _item: ItemId) -> bool {
        false
    }
    /// The column's table stands in an outer join.
    fn is_outer_field(&self, _items: &Items, _field: ItemId) -> bool {
        false
    }
    /// How many characters LIKE compares, and whether '%' follows.
    fn check_covering_prefix_keys(
        &mut self,
        _items: &Items,
        _tables: &OpenTables,
        _field: ItemId,
        _pattern: Option<(usize, bool)>,
    ) {
    }
    /// Sets `THD::mark_used_columns` and returns the old one.
    fn mark_used_columns(&mut self, _mark: MarkColumns) -> MarkColumns {
        MarkColumns::None
    }
    /// `set_fulltext_searched`: MATCH searches these columns.
    fn fulltext_searched(&mut self, _tables: &mut OpenTables, _table: TableId, _columns: &[u16]) {}
    /// `LEX::locate_var_assignment`: the statement has an `@name := x`, too.
    fn assigns_variable(&self, _name: &[u8]) -> bool {
        false
    }
    /// `Item_sum::init_sum_func_check`, before the arguments of an aggregate are resolved, and `check_sum_func` after it: they work on the
    /// nesting of the query blocks.
    fn init_sum_func_check(&mut self, thd: &mut Thd, items: &mut Items, item: ItemId) -> Result<(), Reported>;
    fn check_sum_func(&mut self, thd: &mut Thd, items: &mut Items, item: &mut ItemId) -> Result<(), Reported>;
}
