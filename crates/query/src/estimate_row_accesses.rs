// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_optimizer.cc (EstimateRowAccesses).

//! How many rows a plan reads, for `max_join_size`.

use crate::access_path::{AccessPath, AccessPathKind};
use crate::cost_model::is_cacheable;
use crate::{Lex, Resolver};
use handler::TmpTableType;
use item::{ItemId, ItemKind, TableId, Walk};

const NO_LIMIT: f64 = f64::INFINITY;

/// `GetRowsNeededFromOuterTable`
fn rows_needed_from_outer(join: &AccessPath, outer: &AccessPath, limit: f64) -> f64 {
    let (input, output) = (outer.num_output_rows, join.num_output_rows);
    if input > 0.0 && output > 0.0 {
        return (limit / (output / input)).ceil();
    }
    NO_LIMIT
}

impl Resolver<'_> {
    /// The rows that the plan of the statement reads from tables that are stored.
    pub(crate) fn estimate_row_accesses(&self, path: &AccessPath, num_evaluations: f64, limit: f64) -> f64 {
        use AccessPathKind as K;
        let all = |path: &AccessPath| self.estimate_row_accesses(path, num_evaluations, NO_LIMIT);
        let on = |path: &AccessPath, limit| self.estimate_row_accesses(path, num_evaluations, limit);
        match &path.kind {
            K::TableScan { table }
            | K::IndexLookup { table, .. }
            | K::FullTextSearch { table, .. }
            | K::Mrr { table, .. }
            | K::DynamicIndexRangeScan { table, .. }
            | K::ConstTable { table, .. } => self.rows_of_table(*table, path.num_output_rows, num_evaluations, limit),
            K::IndexRangeScan(scan) => self.rows_of_table(scan.table, path.num_output_rows, num_evaluations, limit),
            K::IndexSkipScan(scan) => self.rows_of_table(scan.table, path.num_output_rows, num_evaluations, limit),
            K::GroupIndexSkipScan(scan) => self.rows_of_table(scan.table, path.num_output_rows, num_evaluations, limit),
            K::IndexMerge(merge) => self.rows_of_table(merge.table, path.num_output_rows, num_evaluations, limit),
            K::RowIdIntersection(merge) => {
                self.rows_of_table(merge.table, path.num_output_rows, num_evaluations, limit)
            }
            K::RowIdUnion(merge) => self.rows_of_table(merge.table, path.num_output_rows, num_evaluations, limit),
            // `test_if_skip_sort_order` has given it the limit of the query for its number of rows.
            K::IndexScan { table, .. } => {
                let rows = self.tables[*table].file.stats().records as f64;
                self.rows_of_table(*table, rows, num_evaluations, limit)
            }
            K::LimitOffset { child, limit: own, .. } => on(child, limit.min(*own as f64)),
            K::Aggregate(aggregate) => all(&aggregate.child),
            K::TemptableAggregate(aggregate) => all(&aggregate.child),
            K::Sort { child, .. } => all(child),
            K::Materialize(materialize) => {
                let times = if materialize.rematerialize {
                    num_evaluations
                } else {
                    1.0
                };
                let operands = materialize.operands.iter();
                operands
                    .map(|operand| self.estimate_row_accesses(&operand.path, times, NO_LIMIT))
                    .sum()
            }
            K::Append { children } => {
                let (mut rows, mut left) = (0.0, limit);
                for (child, _) in children {
                    if left <= 0.0 {
                        break;
                    }
                    rows += on(child, left);
                    left -= child.num_output_rows;
                }
                rows
            }
            K::NestedLoopJoin { outer, inner, .. } => {
                let limit = rows_needed_from_outer(path, outer, limit);
                let times = num_evaluations * limit.min(outer.num_output_rows);
                on(outer, limit) + self.estimate_row_accesses(inner, times, NO_LIMIT)
            }
            K::RemoveDuplicatesOnIndex { child, inner: None, .. } => on(child, limit),
            K::RemoveDuplicatesOnIndex {
                child,
                inner: Some(inner),
                ..
            } => {
                let limit = rows_needed_from_outer(path, child, limit);
                let times = num_evaluations * limit.min(child.num_output_rows);
                on(child, limit) + self.estimate_row_accesses(inner, times, NO_LIMIT)
            }
            K::BkaJoin(b) => all(&b.outer) + all(&b.inner),
            K::HashJoin {
                outer,
                inner,
                extra_conditions,
                ..
            } => {
                let times = num_evaluations * path.num_output_rows;
                let in_items = extra_conditions.iter().map(|&item| self.rows_of_item(item, times));
                on(outer, rows_needed_from_outer(path, outer, limit)) + all(inner) + in_items.sum::<f64>()
            }
            K::Filter { child, condition } => {
                let (input, output) = (child.num_output_rows, path.num_output_rows);
                let needed = match input > 0.0 && output > 0.0 {
                    true => limit / (output / input),
                    false => NO_LIMIT,
                };
                self.rows_of_item(*condition, num_evaluations * input.min(needed)) + on(child, needed)
            }
            K::Stream(stream) => on(&stream.child, limit),
            K::Window(window) => on(&window.child, limit),
            K::CacheInvalidator { child, .. } | K::Weedout { child, .. } | K::Alternative { child, .. } => {
                on(child, limit)
            }
            K::MaterializedTableFunction(function) => on(&function.table_path, limit),
            K::ZeroRows { .. }
            | K::ZeroRowsAggregated { .. }
            | K::TableValueConstructor { .. }
            | K::FakeSingleRow
            | K::FollowTail { .. }
            | K::UnqualifiedCount { .. } => 0.0,
        }
    }

    fn rows_of_table(&self, table: TableId, rows: f64, num_evaluations: f64, limit: f64) -> f64 {
        let is_stored = self.tables[table].share.tmp_table != TmpTableType::Internal;
        let lex: &Lex = self.lex;
        match is_stored && lex.table_refs.get(table.0 as usize).is_some_and(|t| t.is_base_table()) {
            true => num_evaluations * limit.min(rows),
            false => 0.0,
        }
    }

    /// `EstimateRowAccessesInItem`: as if each subquery were run each time.
    fn rows_of_item(&self, item: ItemId, num_evaluations: f64) -> f64 {
        let mut rows = 0.0;
        self.items.walk(item, Walk::Prefix, &mut |items, id| {
            let ItemKind::Subselect(s) = &items[id].kind else {
                return false;
            };
            let query = &self.lex[s.query];
            if let Some(path) = query.materialized_path.as_deref().or(query.root_access_path.as_ref()) {
                let once = is_cacheable(self.lex, query.query_blocks[0]);
                rows += self.estimate_row_accesses(path, if once { 1.0 } else { num_evaluations }, NO_LIMIT);
            }
            false
        });
        rows
    }
}
