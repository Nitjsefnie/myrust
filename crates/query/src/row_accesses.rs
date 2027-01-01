// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_optimizer.cc (EstimateRowAccesses and what it calls).

//! How many rows a plan is going to read, for `max_join_size`.

use crate::access_path::{AccessPath, AccessPathKind as Kind};
use crate::{Lex, Resolver};
use item::{ItemId, ItemKind, Items, OpenTables, Walk};

pub(crate) struct RowAccesses<'a> {
    lex: &'a Lex,
    items: &'a Items,
    tables: &'a OpenTables,
}

/// How many rows of its input a path has to read for so many of its own.
fn needed(path: &AccessPath, input: &AccessPath, limit: f64) -> f64 {
    let (input, output) = (input.num_output_rows, path.num_output_rows);
    if input > 0.0 && output > 0.0 {
        limit / (output / input)
    } else {
        f64::INFINITY
    }
}

impl<'a> RowAccesses<'a> {
    pub fn new(r: &'a Resolver) -> Self {
        RowAccesses {
            lex: r.lex,
            items: r.items,
            tables: r.tables,
        }
    }

    /// `EstimateRowAccessesInItem`: of the subqueries in it
    fn of_item(&self, item: ItemId, times: f64) -> f64 {
        let mut rows = 0.0;
        self.items.walk(item, Walk::Prefix, &mut |items, id| {
            if let ItemKind::Subselect(s) = &items[id].kind {
                let query = &self.lex[s.query];
                let is_cacheable = self.lex[query.query_blocks[0]].uncacheable == 0;
                if let Some(path) = &query.root_access_path {
                    rows += self.estimate(path, if is_cacheable { 1.0 } else { times }, f64::INFINITY);
                }
            }
            false
        });
        rows
    }

    /// `EstimateRowAccesses`: `times` is how often the path is run, `limit` how many of its rows are asked for.
    pub fn estimate(&self, path: &AccessPath, times: f64, limit: f64) -> f64 {
        const ALL: f64 = f64::INFINITY;
        match &path.kind {
            Kind::TableScan { table }
            | Kind::IndexScan { table, .. }
            | Kind::IndexLookup { table, .. }
            | Kind::ConstTable { table }
            | Kind::UnqualifiedCount { table }
            | Kind::FollowTail { table, .. } => self.of_table(path, *table, times, limit),
            Kind::IndexRangeScan(scan) => self.of_table(path, scan.table, times, limit),
            Kind::LimitOffset { child, limit: own, .. } => self.estimate(child, times, limit.min(*own as f64)),
            Kind::Aggregate(a) => self.estimate(&a.child, times, ALL),
            Kind::TemptableAggregate(a) => self.estimate(&a.child, times, ALL),
            Kind::Materialize(m) => {
                let times = if m.rematerialize { times } else { 1.0 };
                m.operands.iter().map(|o| self.estimate(&o.path, times, ALL)).sum()
            }
            Kind::Append { children } => {
                let (mut rows, mut left) = (0.0, limit);
                for (child, _) in children {
                    if left <= 0.0 {
                        break;
                    }
                    rows += self.estimate(child, times, left);
                    left -= child.num_output_rows;
                }
                rows
            }
            Kind::NestedLoopJoin { outer, inner, .. } => {
                let of_outer = needed(path, outer, limit).ceil();
                let inner_times = times * of_outer.min(outer.num_output_rows);
                self.estimate(outer, times, of_outer) + self.estimate(inner, inner_times, ALL)
            }
            Kind::HashJoin { outer, inner, .. } => {
                let of_outer = needed(path, outer, limit).ceil();
                self.estimate(outer, times, of_outer) + self.estimate(inner, times, ALL)
            }
            Kind::Filter { child, condition } => {
                let of_child = needed(path, child, limit);
                self.of_item(*condition, times * child.num_output_rows.min(of_child))
                    + self.estimate(child, times, of_child)
            }
            Kind::Sort { child, .. } => self.estimate(child, times, ALL),
            Kind::Stream(s) => self.estimate(&s.child, times, limit),
            Kind::Window(w) => self.estimate(&w.child, times, limit),
            Kind::Alternative { child, .. } | Kind::CacheInvalidator { child, .. } | Kind::Weedout { child, .. } => {
                self.estimate(child, times, limit)
            }
            Kind::ZeroRows { .. }
            | Kind::ZeroRowsAggregated { .. }
            | Kind::TableValueConstructor { .. }
            | Kind::FakeSingleRow
            | Kind::MaterializedTableFunction(_) => 0.0,
        }
    }

    fn of_table(&self, path: &AccessPath, table: item::TableId, times: f64, limit: f64) -> f64 {
        let is_base = (table.0 as usize) < self.lex.table_refs.len() && self.lex[table].is_base_table();
        if !is_base {
            return 0.0;
        }
        let rows = match path.kind {
            Kind::IndexScan { .. } => self.tables[table].file.stats().records as f64,
            _ => path.num_output_rows,
        };
        times * limit.min(rows)
    }
}
