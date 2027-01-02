// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_lex.h, sql/sql_resolver.cc.

//! From parse tree to rows: resolving, optimizing and executing queries.
//!
//! A statement has its items (`item::Items`), its tables (`item::OpenTables`) and a [`Lex`]: query blocks, query expressions and table references,
//! each named by its index. [`Resolver`] borrows them together with the session while names and types are settled.

mod access_path;
mod aggregate_check;
mod cost_model;
pub mod create_field;
mod estimate_row_accesses;
mod explain_access_path;
mod filtering_effect;
mod item_buff;
mod item_subselect;
pub mod iterators;
mod names;
mod opt_costmodel;
mod opt_explain;
mod opt_explain_format;
mod opt_explain_json;
mod opt_hints;
mod opt_sum;
mod opt_trace;
mod optimizer_switch;
mod pack_rows;
mod parse_sql;
mod parse_tree_items;
mod parse_tree_nodes;
mod partition_pruning;
mod print;
mod query_result;
mod query_term;
mod range_optimizer;
mod sql_base;
mod sql_derived;
mod sql_executor;
mod sql_lex;
mod sql_modify;
mod sql_opt_exec_shared;
mod sql_optimizer;
mod sql_planner;
mod sql_resolver;
mod sql_select;
mod sql_tmp_table;
mod sql_union;
mod status_variables;
mod table_function;
mod view;

pub use access_path::*;
pub use explain_access_path::{ExplainPaths, RowsChange, raw_bytes};
pub use item_subselect::SubqueryEngine;
pub use iterators::{Filesort, SortField};
pub use opt_explain::*;
pub use opt_explain_format::{ExplainWindow, ExtraTag, ModType, QepRow};
pub use parse_sql::*;
pub use parse_tree_nodes::*;
pub use query_result::*;
pub use query_term::send_row;
pub use sql_base::{ColumnPos, MarkColumns, field_for_view_update, is_infoschema_db, same_name, same_table_name};
pub use sql_lex::*;
pub use sql_modify::{ModificationPlan, is_key_used, may_meet_moved_rows, range_uses_columns};
pub use sql_opt_exec_shared::*;
pub use sql_optimizer::*;
pub use sql_select::{RefSlices, SortClause, SortProperty};
pub use sql_tmp_table::*;
pub use sql_union::Executor;
pub use view::{ViewRef, view_error_handler};

use item::{ItemId, ItemKind, Items, OpenTables, QueryBlockId, QueryExpressionId, ResolveContext, SlotId, Walk};
use session::{Reported, Thd};

/// A statement being resolved: MySQL's `thd`, `thd->lex` and the arena.
pub struct Resolver<'a> {
    pub thd: &'a mut Thd,
    pub items: &'a mut Items,
    pub tables: &'a mut OpenTables,
    pub lex: &'a mut Lex,
}

impl Resolver<'_> {
    /// The view of it that `item` works with.
    pub fn items_context(&mut self) -> ResolveContext<'_> {
        let view_context_analysis = self.lex.is_view_context_analysis();
        ResolveContext {
            thd: self.thd,
            items: self.items,
            tables: self.tables,
            names: self.lex,
            view_context_analysis,
            in_ands: true,
        }
    }

    /// `if (!item->fixed && item->fix_fields(thd, &item))`
    pub fn fix_fields(&mut self, item: &mut ItemId) -> Result<(), Reported> {
        self.items_context().fix_fields(item)
    }

    pub fn check_cols(&mut self, item: ItemId, cols: u32) -> Result<(), Reported> {
        self.items_context().check_cols(item, cols)
    }

    pub fn not_supported(&mut self, what: &str) -> Reported {
        self.thd.my_error(errors::ER_NOT_SUPPORTED_YET, &[what.into()])
    }

    /// `Item::walk` with `SUBQUERY_POSTFIX`.
    pub fn walk_all(&self, item: ItemId, f: &mut dyn FnMut(&Items, ItemId) -> bool) -> bool {
        self.lex.walk_all(self.items, item, f)
    }

    /// `Query_block::add_hidden_item`: puts an item before the select list, and gives its place in `base_ref_items`.
    pub fn add_hidden_item(&mut self, block: QueryBlockId, item: ItemId) -> SlotId {
        self.items[item].base.hidden = true;
        self.lex[block].fields.insert(0, item);
        let slot = self.lex[block].base_ref_items[self.lex[block].fields.len() - 1];
        self.items.set_slot(slot, item);
        slot
    }
}

impl Lex {
    /// `Item::walk` with `SUBQUERY_POSTFIX`: into subqueries, too. `f` ends the walk with `true`.
    pub fn walk_all(&self, items: &Items, item: ItemId, f: &mut dyn FnMut(&Items, ItemId) -> bool) -> bool {
        items.walk(item, Walk::Postfix, &mut |items, id| {
            if let ItemKind::Subselect(s) = &items[id].kind
                && self.walk_expression(items, s.query, f)
            {
                return true;
            }
            f(items, id)
        })
    }

    /// What an item stands on: its parts, and for a subquery all expressions of the query.
    pub(crate) fn parts(&self, items: &Items, item: ItemId) -> Vec<ItemId> {
        let mut parts = items.children(item).to_vec();
        if let ItemKind::Subselect(s) = &items[item].kind {
            self.expressions_of_query(items, s.query, &mut parts);
        }
        parts
    }

    fn expressions_of_query(&self, items: &Items, expression: QueryExpressionId, out: &mut Vec<ItemId>) {
        let global = self.global_parameters(expression);
        let blocks = &self[expression].query_blocks;
        for &block in blocks.iter().chain((!blocks.contains(&global)).then_some(&global)) {
            self.expressions_of_block(items, block, out);
            for &t in &self[block].leaf_tables {
                if self[t].uses_materialization()
                    && let Some(derived) = self[t].derived
                {
                    self.expressions_of_query(items, derived, out);
                }
            }
        }
    }

    pub(crate) fn expressions_of(&self, items: &Items, block: QueryBlockId) -> Vec<ItemId> {
        let mut all = self[block].fields.clone();
        self.expressions_of_block(items, block, &mut all);
        all
    }

    /// The expressions of its clauses, in the order in which MySQL goes through them.
    fn expressions_of_block(&self, items: &Items, block: QueryBlockId, out: &mut Vec<ItemId>) {
        let b = &self[block];
        out.extend(b.fields.iter().filter(|&&i| !items[i].base.hidden));
        out.extend(
            b.leaf_tables
                .iter()
                .filter_map(|&t| self[t].table_function.as_ref().map(|f| f.source)),
        );
        self.join_conditions(&b.table_nest, out);
        out.extend(b.where_cond);
        out.extend(b.group_list.iter().map(|o| items.slot(o.item)));
        out.extend(b.having_cond);
        out.extend(b.order_list.iter().map(|o| items.slot(o.item)));
    }

    /// `Query_expression::walk`
    pub fn walk_expression(
        &self,
        items: &Items,
        expression: QueryExpressionId,
        f: &mut dyn FnMut(&Items, ItemId) -> bool,
    ) -> bool {
        let global = self.global_parameters(expression);
        let blocks = &self[expression].query_blocks;
        blocks
            .iter()
            .chain((!blocks.contains(&global)).then_some(&global))
            .any(|&b| self.walk_block(items, b, f))
    }

    /// `Query_block::walk`
    pub fn walk_block(&self, items: &Items, block: QueryBlockId, f: &mut dyn FnMut(&Items, ItemId) -> bool) -> bool {
        let b = &self[block];
        let mut roots = Vec::new();
        self.expressions_of_block(items, block, &mut roots);
        if roots.into_iter().any(|root| self.walk_all(items, root, f)) {
            return true;
        }
        b.leaf_tables.iter().any(|&t| {
            let t = &self[t];
            t.uses_materialization() && t.derived.is_some_and(|d| self.walk_expression(items, d, f))
        })
    }

    /// The conditions of the joins in a nest.
    fn join_conditions(&self, nest: &[item::TableId], out: &mut Vec<ItemId>) {
        for &t in nest {
            out.extend(self[t].join_cond);
            if let Some(inner) = &self[t].nested_join {
                self.join_conditions(&inner.tables, out);
            }
        }
    }
}
