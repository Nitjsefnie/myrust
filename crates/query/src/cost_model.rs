// Copyright (c) 2022, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/join_optimizer/cost_model.cc, sql/join_optimizer/cost_constants.h.

//! What the access paths above the tables cost, and how many rows they give: EXPLAIN shows it, and the choice between the strategies of a
//! subquery rests on it. Not here: what only the hypergraph optimizer asks for.

use crate::opt_costmodel::{TableCosts, temp_table_scan_cost};
use crate::sql_lex::Lex;
use crate::sql_optimizer::HA_POS_ERROR;
use crate::{AccessPath, AccessPathKind};
use item::{ItemId, ItemKind, Items, OpenTables, QueryBlockId, TableId};

/// `kUnitCostInMicroseconds`
const UNIT_COST: f64 = 0.434;
const APPLY_ONE_FILTER_COST: f64 = 0.025 / UNIT_COST;
const SORT_ONE_ROW_COST: f64 = 0.15 / UNIT_COST;
const SORT_COMPARISON_COST: f64 = 0.014 / UNIT_COST;
const AGGREGATE_ONE_ROW_COST: f64 = 0.1 / UNIT_COST;
pub(crate) const MATERIALIZE_ONE_ROW_COST: f64 = 0.1 / UNIT_COST;

/// What the estimates read.
#[derive(Clone, Copy)]
pub(crate) struct CostModel<'a> {
    pub lex: &'a Lex,
    pub items: &'a Items,
    pub tables: &'a OpenTables,
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    if t == 1.0 { b } else { a + t * (b - a) }
}

/// `SmoothTransition`
fn smooth(low: impl Fn(f64) -> f64, high: impl Fn(f64) -> f64, lower: f64, upper: f64, argument: f64) -> f64 {
    if argument <= lower {
        low(argument)
    } else if argument >= upper {
        high(argument)
    } else {
        lerp(low(argument), high(argument), (argument - lower) / (upper - lower))
    }
}

/// `EstimateRollupRowsPrimitively`
fn rollup_rows_primitively(aggregate_rows: f64, terms: usize) -> f64 {
    let n = terms as f64;
    let high = |rows: f64| (1.0 - rows) / (1.0 - rows.powf(1.0 / n));
    smooth(|rows| rows * n, high, 1.01, 1.02, aggregate_rows)
}

/// `AggregateRowEstimator::Prefix`: the first parts of a key that are all terms of the grouping.
struct Prefix {
    table: TableId,
    key: u32,
    length: usize,
}

impl CostModel<'_> {
    /// `EstimateSortCost`
    pub fn estimate_sort(&self, path: &mut AccessPath) {
        let AccessPathKind::Sort { child, filesort } = &path.kind else {
            unreachable!("the caller looked");
        };
        let limit = if filesort.limit == HA_POS_ERROR {
            f64::MAX
        } else {
            filesort.limit as f64
        };
        let input = child.num_output_rows;
        let result = if filesort.remove_duplicates {
            input
        } else {
            limit.min(input)
        };
        let cost = if input <= 1.0 {
            SORT_ONE_ROW_COST
        } else {
            SORT_ONE_ROW_COST * input + SORT_COMPARISON_COST * result * result.log2().max(1.0)
        };
        let rows = match filesort.remove_duplicates {
            true => {
                let terms: Vec<ItemId> = filesort.order.iter().map(|o| o.item).collect();
                self.estimate_distinct_rows(input, &terms).min(limit)
            }
            false => input.min(limit),
        };
        path.cost = child.cost + cost;
        path.init_cost = path.cost;
        path.num_output_rows = rows;
    }

    /// `EstimateFilterCost` of a condition that has subqueries: each is run for every row, unless it gives one row that is kept.
    pub fn filter_cost(&self, rows: f64, condition: ItemId) -> f64 {
        let mut cost = rows * APPLY_ONE_FILTER_COST;
        self.items.walk(condition, item::Walk::Postfix, &mut |items, id| {
            if let ItemKind::Subselect(s) = &items[id].kind
                && let Some(path) = &self.lex[s.query].root_access_path
            {
                let first = self.lex[s.query].query_blocks[0];
                let once = s.kind == item::SubselectKind::SingleRow && self.lex[first].uncacheable == 0;
                cost += if once { path.cost } else { rows * path.cost };
            }
            false
        });
        cost
    }

    /// `EstimateMaterializeCost`
    pub fn estimate_materialize(&self, path: &mut AccessPath) {
        let AccessPathKind::Materialize(m) = &mut path.kind else {
            unreachable!("the caller looked");
        };
        // `AccummulateOutputRowsAndSubqueryCosts`
        let set_op = self.tables[m.table].set_op;
        let (mut rows, mut subquery_cost) = (0.0, 0.0);
        for (i, operand) in m.operands.iter().enumerate() {
            if operand.path.num_output_rows < 0.0 {
                continue;
            }
            match set_op {
                Some(op) if i > 0 && op.is_except => {}
                Some(_) if i > 0 => rows = f64::min(rows, operand.path.num_output_rows),
                _ => rows += operand.path.num_output_rows,
            }
            subquery_cost += operand.path.cost.max(0.0);
        }
        let init_cost = MATERIALIZE_ONE_ROW_COST * rows;
        (m.subquery_rows, m.subquery_cost) = (rows, subquery_cost);
        path.num_output_rows = rows;
        path.init_cost = subquery_cost + init_cost;
        let scan_cost;
        let t = &mut m.table_path;
        if matches!(t.kind, AccessPathKind::TableScan { .. }) {
            scan_cost = temp_table_scan_cost(rows);
            (t.num_output_rows, t.init_cost) = (rows, subquery_cost);
            t.cost = t.init_cost + scan_cost;
        } else {
            scan_cost = t.cost.max(0.0);
            path.init_cost += t.init_cost.max(0.0);
        }
        path.cost = path.init_cost + scan_cost;
    }

    /// `EstimateAggregateCost`
    pub fn estimate_aggregate(&self, path: &mut AccessPath, group: &[ItemId], implicit: bool, rollup: bool) {
        let AccessPathKind::Aggregate(a) = &path.kind else {
            unreachable!("the caller looked");
        };
        let (rows, cost, init_cost) = (a.child.num_output_rows, a.child.cost, a.child.init_cost);
        path.num_output_rows = self.estimate_aggregate_rows(rows, group, implicit, rollup);
        path.init_cost = init_cost;
        path.cost = cost.max(0.0) + AGGREGATE_ONE_ROW_COST * rows.max(0.0);
    }

    /// `EstimateAggregateRows`
    fn estimate_aggregate_rows(&self, rows: f64, group: &[ItemId], implicit: bool, rollup: bool) -> f64 {
        if implicit {
            return 1.0;
        }
        if rows < 0.0 {
            return rows;
        }
        if rows <= 1.0 {
            return if rollup { 1.0 + rows * group.len() as f64 } else { rows };
        }
        // `GetAggregationTerms`
        let terms: Vec<ItemId> = group.iter().rev().map(|&g| self.items.unwrap_rollup_group(g)).collect();
        let groups = self.estimate_distinct_rows(rows, &terms);
        if !rollup {
            return groups;
        }
        let advanced = |rows: f64| {
            (1..terms.len())
                .map(|n| self.distinct_rows_from_statistics(&terms[..n], rows))
                .sum::<f64>()
                + 1.0
        };
        const LIMIT: f64 = 50.0;
        let primitively = |rows| rollup_rows_primitively(rows, terms.len());
        groups + smooth(primitively, advanced, LIMIT, LIMIT * 1.1, groups)
    }

    /// `EstimateDistinctRows`
    pub fn estimate_distinct_rows(&self, rows: f64, terms: &[ItemId]) -> f64 {
        if terms.is_empty() {
            return rows.min(1.0);
        }
        if rows < 1.0 {
            return rows;
        }
        const LIMIT: f64 = 10.0;
        let of_statistics = |rows| self.distinct_rows_from_statistics(terms, rows);
        smooth(f64::sqrt, of_statistics, LIMIT, LIMIT * 1.1, rows)
    }

    /// `EstimateDistinctRowsFromStatistics`
    fn distinct_rows_from_statistics(&self, terms: &[ItemId], child_rows: f64) -> f64 {
        let field = |item: ItemId| match &self.items[item].kind {
            ItemKind::Field(f) => Some((f.table.expect("it is resolved"), f.field_index)),
            _ => None,
        };
        let place = |table, column| terms.iter().position(|&t| field(t) == Some((table, column)));
        let mut consumed = vec![false; terms.len()];
        let (mut rows, mut top, mut estimates) = (1.0, 1.0_f64, 0);
        let mut take = |distinct: f64| {
            top = top.max(distinct);
            rows *= distinct;
            estimates += 1;
        };
        let mut prefixes = Vec::new();
        for &term in terms {
            let Some((table, column)) = field(self.items.real_item(term)) else {
                continue;
            };
            let open = &self.tables[table];
            let starts = open.share.fields[column as usize].key_start;
            for key in (0..open.share.keys.len() as u32).filter(|k| starts >> k & 1 != 0) {
                if !open.has_records_per_key(key, 0) {
                    continue;
                }
                let parts = &open.share.keys[key as usize].key_part;
                let more = (1..parts.len())
                    .take_while(|&p| open.has_records_per_key(key, p) && place(table, parts[p].field_index).is_some());
                let length = 1 + more.count();
                prefixes.push(Prefix { table, key, length });
            }
        }
        // `MakeNextEstimate`
        while consumed.contains(&false) && !prefixes.is_empty() {
            let longest = prefixes.iter().map(|p| p.length).max().expect("there is one");
            if longest == 0 {
                break;
            }
            let at = prefixes.iter().position(|p| p.length == longest).expect("just found");
            let p = &mut prefixes[at];
            let parts = &self.tables[p.table].share.keys[p.key as usize].key_part[..p.length];
            let places: Vec<_> = parts.iter().map(|k| place(p.table, k.field_index)).collect();
            if let Some(known) = places.iter().position(|i| i.is_some_and(|i| consumed[i])) {
                p.length = known;
                continue;
            }
            places.into_iter().flatten().for_each(|i| consumed[i] = true);
            let open = &self.tables[p.table];
            take((open.file.stats().records as f32 / open.records_per_key(p.key, p.length - 1) as f32).into());
            prefixes.remove(at);
        }
        let mut remaining = consumed.iter().filter(|c| !**c).count();
        for (i, &term) in terms.iter().enumerate() {
            if let Some((table, _)) = field(term).filter(|_| !consumed[i]) {
                take((self.tables[table].file.stats().records as f64).sqrt());
                remaining -= 1;
            }
        }
        let rows = top * f64::powf(rows / top, 0.67);
        let others = child_rows.powf(remaining as f64 / (remaining as f64 + 1.0));
        let rows = rows * others;
        if estimates > 1 || estimates == 1 && remaining > 0 {
            rows.min(child_rows.powf(0.9))
        } else {
            rows.min(child_rows)
        }
    }

    /// `RecalculateTablePathCost`, from the bottom up to where the table is filled.
    pub fn recalculate(&self, path: &mut AccessPath) {
        if matches!(path.kind, AccessPathKind::Materialize(_)) {
            return;
        }
        if let Some(child) = path.child_mut() {
            self.recalculate(child);
        }
        match &mut path.kind {
            AccessPathKind::Filter { child, condition } => {
                path.num_output_rows = child.num_output_rows;
                path.init_cost = child.init_cost;
                path.cost = child.cost + self.filter_cost(child.num_output_rows, *condition);
            }
            AccessPathKind::Sort { .. } => self.estimate_sort(path),
            AccessPathKind::LimitOffset { .. } => path.estimate_limit_offset(),
            _ => {}
        }
    }
}

/// A block that is run once: `is_cacheable`.
pub(crate) fn is_cacheable(lex: &Lex, block: QueryBlockId) -> bool {
    lex[block].uncacheable == 0
}
