// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/range_optimizer/range_optimizer.cc (get_best_disjunct_quick, get_ror_union_path, test_quick_select).

//! Index merge: the sides of a disjunction are each read by a key of their own, and a row that several give is taken once.

use super::{KeyScanRequest, RangeOptParam, RangeOptimizer, RowIdUnion, SelTree};
use crate::opt_costmodel::{DISK_SEEK_BASE_COST, IO_BLOCK_READ_COST, KEY_COMPARE_COST};
use crate::opt_costmodel::{TableCosts, row_evaluate_cost, sweep_read_cost};
use crate::optimizer_switch::*;
use crate::{AccessPath, AccessPathKind, OrderDirection};
use filesort::UniqueCosts;
use item::TableId;
use parser::OptHints;
use session::Sqlcom;

/// `AccessPath::index_merge()`
#[derive(Clone, Debug)]
pub struct IndexMerge {
    pub table: TableId,
    /// Each an `IndexRangeScan`; that of the clustered primary key is read last, without positions.
    pub children: Vec<AccessPath>,
    pub forced_by_hint: bool,
}

/// What the switches allow.
#[derive(Clone, Copy)]
struct Allowed {
    union: bool,
    sort_union: bool,
    intersection: bool,
}

impl RangeOptimizer<'_, '_> {
    /// `idx_merge_hint_state`: whether a hint asks for a merge, and whether it leaves it to the costs which.
    pub(super) fn idx_merge_hint_state(&self, table: TableId) -> (bool, bool) {
        let forced = self
            .r
            .lex()
            .hint_table_state(self.r.thd(), table, OptHints::IndexMerge, 0);
        (
            forced,
            forced && self.r.lex().has_hint_for_all_keys(table, OptHints::IndexMerge),
        )
    }

    /// The part of `test_quick_select` behind the ranges of single keys: a merge of several that is better than `best_cost`.
    pub(super) fn get_best_index_merge(
        &mut self,
        param: &RangeOptParam,
        tree: &mut SelTree,
        mut best_cost: f64,
    ) -> Option<AccessPath> {
        let table = param.table;
        let is_on = self.r.thd().optimizer_switch(OPTIMIZER_SWITCH_INDEX_MERGE);
        if !is_on && !self.idx_merge_hint_state(table).0 {
            return None;
        }
        let switch = |s| is_on && self.r.thd().optimizer_switch(s);
        let allowed = Allowed {
            union: switch(OPTIMIZER_SWITCH_INDEX_MERGE_UNION),
            sort_union: switch(OPTIMIZER_SWITCH_INDEX_MERGE_SORT_UNION),
            intersection: switch(OPTIMIZER_SWITCH_INDEX_MERGE_INTERSECT),
        };
        let mut best = None;
        if self.r.lex().sql_command != Sqlcom::Delete {
            best = self.get_best_ror_intersect(param, allowed.intersection, tree, best_cost, true, true);
            best_cost = best.as_ref().map_or(best_cost, |path| path.cost);
        }
        if self.r.tables()[table].file.stats().records == 0 {
            return best;
        }
        let mut best_merge: Option<AccessPath> = None;
        for merge in &mut tree.merges {
            let Some(new) = self.get_best_disjunct_quick(param, allowed, merge, best_cost) else {
                continue;
            };
            let quick = &mut self.quick;
            quick.condition_rows = quick.condition_rows.min(new.num_output_rows as u64);
            if best_merge.as_ref().is_none_or(|b| new.cost < b.cost) {
                best_merge = Some(new);
            }
        }
        best_merge.or(best)
    }

    /// `get_best_disjunct_quick`
    fn get_best_disjunct_quick(
        &mut self,
        param: &RangeOptParam,
        allowed: Allowed,
        merge: &mut [SelTree],
        mut read_cost: f64,
    ) -> Option<AccessPath> {
        let table = param.table;
        let is_forced = self.idx_merge_hint_state(table).0;
        let mut request = KeyScanRequest {
            index_read_must_be_used: true,
            update_stats: false,
            direction: OrderDirection::NotRelevant,
            cost_est: read_cost,
            ror_only: false,
        };
        let open = &self.r.tables()[table];
        let (clustered, primary_key) = (open.file.primary_key_is_clustered(), open.share.primary_key);
        let (mut cost, mut rows_of_primary, mut other_rows) = (0.0, 0, 0);
        let (mut all_ror, mut all_may_be_ror, mut is_usable) = (true, true, true);
        let mut children = Vec::with_capacity(merge.len());
        for side in merge.iter_mut() {
            // The others are looked at all the same: how many rows they have is asked for later.
            let Some(child) = self.get_key_scans_params(param, side, request) else {
                is_usable = false;
                continue;
            };
            let scan = child.range();
            if !is_usable || !scan.can_be_used_for_imerge {
                is_usable = false;
                continue;
            }
            cost += child.cost;
            all_may_be_ror &= side.ror_scans != 0;
            all_ror &= scan.can_be_used_for_ror;
            match clustered && scan.index == primary_key {
                true => rows_of_primary = child.num_output_rows as u64,
                false => other_rows += child.num_output_rows as u64,
            }
            children.push(child);
        }
        let stats_records = self.r.tables()[table].file.stats().records;
        let has_all_rows = other_rows + rows_of_primary >= stats_records && read_cost != f64::MAX;
        if !is_usable || (cost > read_cost || has_all_rows) && !is_forced {
            return None;
        }
        if all_ror && (allowed.union || is_forced) {
            return self.get_ror_union_path(param, allowed, merge, read_cost, children);
        }
        if children.iter().any(|c| clustered && c.range().index == primary_key) {
            cost += other_rows as f64 * KEY_COMPARE_COST;
        }
        let open = &self.r.tables()[table];
        cost += sweep_read_cost(open, other_rows as f64, self.is_interrupted());
        let mut path = None;
        if cost <= read_cost && allowed.sort_union || is_forced {
            let costs = UniqueCosts {
                key_compare_cost: KEY_COMPARE_COST,
                io_block_read_cost: IO_BLOCK_READ_COST,
                disk_seek_base_cost: DISK_SEEK_BASE_COST * IO_BLOCK_READ_COST,
            };
            let memory = self.r.thd().variables.sort_buffer_size;
            cost += costs.get_use_cost(other_rows as u32, open.file.ref_length(), memory);
            if cost < read_cost || is_forced {
                let merged = IndexMerge {
                    table,
                    children,
                    forced_by_hint: is_forced,
                };
                let rows = (other_rows + rows_of_primary).min(stats_records) as f64;
                let found = path.insert(AccessPath::new(AccessPathKind::IndexMerge(Box::new(merged)), rows));
                (found.cost, read_cost) = (cost, cost);
            }
        }
        if !all_may_be_ror || self.r.lex().sql_command == Sqlcom::Delete || !allowed.union && !is_forced {
            return path;
        }
        (request.cost_est, request.ror_only) = (read_cost, true);
        let mut ordered = Vec::with_capacity(merge.len());
        for side in merge.iter_mut() {
            let Some(child) = self.get_key_scans_params(param, side, request) else {
                return path;
            };
            ordered.push(child);
        }
        let union = self.get_ror_union_path(param, allowed, merge, read_cost, ordered);
        match (path, union) {
            (Some(path), Some(union)) if path.cost >= union.cost => Some(union),
            (path, union) => path.or(union),
        }
    }

    /// `get_ror_union_path`: `children` are in the order of their positions; an intersection may take the place of one.
    fn get_ror_union_path(
        &mut self,
        param: &RangeOptParam,
        allowed: Allowed,
        merge: &[SelTree],
        read_cost: f64,
        mut children: Vec<AccessPath>,
    ) -> Option<AccessPath> {
        let table = param.table;
        let (is_forced, _) = self.idx_merge_hint_state(table);
        let stats_records = self.r.tables()[table].file.stats().records as f64;
        let (mut index_cost, mut total_records, mut intersect_part) = (0.0, 0u64, 1.0);
        for (child, side) in children.iter_mut().zip(merge) {
            let (scan, rows) = (child.range(), child.num_output_rows);
            let is_ror = scan.can_be_used_for_ror;
            let scan_cost = match is_ror {
                true => self.r.tables()[table].read_cost(scan.index, 1.0, rows) + row_evaluate_cost(rows),
                false => read_cost,
            };
            match self.get_best_ror_intersect(param, allowed.intersection, side, scan_cost, false, false) {
                Some(intersection) => *child = intersection,
                None if is_ror => {}
                None => return None,
            }
            index_cost += child.cost;
            total_records = (total_records as f64 + child.num_output_rows) as u64;
            intersect_part *= child.num_output_rows / stats_records;
        }
        total_records = total_records.wrapping_sub((intersect_part * stats_records) as u64);
        let rows = total_records as f64;
        let mut cost = sweep_read_cost(&self.r.tables()[table], rows, self.is_interrupted()) + index_cost;
        cost += rows * (children.len() as f64).log2() * KEY_COMPARE_COST;
        if cost >= read_cost && !is_forced {
            return None;
        }
        for child in &mut children {
            match &mut child.kind {
                AccessPathKind::IndexRangeScan(scan) => (scan.sorted, scan.need_rows_in_rowid_order) = (true, true),
                AccessPathKind::RowIdIntersection(scan) => scan.retrieve_full_rows = false,
                _ => {}
            }
        }
        let union = RowIdUnion {
            table,
            children,
            forced_by_hint: is_forced,
        };
        let mut path = AccessPath::new(AccessPathKind::RowIdUnion(Box::new(union)), rows);
        path.cost = cost;
        Some(path)
    }
}
