// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item.h, sql/table.h.

use crate::{ItemId, Items, QueryExpressionId, TableId, Val};
use handler::Table;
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
    /// Finds what the column reference `item` means and turns it into a resolved field or a reference (`ItemKind::Ref`).
    fn resolve_field(
        &mut self,
        thd: &mut Thd,
        items: &mut Items,
        tables: &OpenTables,
        item: ItemId,
    ) -> Result<(), Reported>;
    /// Resolves the query of a subquery item.
    fn resolve_subquery(
        &mut self,
        thd: &mut Thd,
        items: &mut Items,
        tables: &OpenTables,
        item: ItemId,
    ) -> Result<(), Reported>;
}
