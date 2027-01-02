// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/range_optimizer/index_skip_scan_plan.h, sql/range_optimizer/index_skip_scan_plan.cc.

//! A range of a part of an index whose parts before it have no condition: it is looked up behind each value that those have.
//! Which queries this is for is told above `get_best_skip_scan` in MySQL.

use super::group_index_skip_scan_plan::is_one_value;
use super::{
    EQ_RANGE, NO_MAX_RANGE, NO_MIN_RANGE, NULL_RANGE, QuickRange, RangeOptParam, RangeOptimizer, RootType, SelRoot,
    SelTree, get_ends, get_sel_root_for_keypart,
};
use crate::filtering_effect::Filtering;
use crate::opt_costmodel::{KEY_COMPARE_COST, TableCosts, row_evaluate_cost};
use crate::optimizer_switch::{OPTIMIZER_SKIP_SCAN, OptimizerSwitch};
use crate::sql_optimizer::Conditions;
use crate::{AccessPath, AccessPathKind, OrderDirection};
use item::{ItemKind, Sumfunctype, TableId};
use parser::OptHints;

/// `AccessPath::index_skip_scan()` with its `IndexSkipScanParameters`
#[derive(Clone, Debug)]
pub struct IndexSkipScan {
    pub table: TableId,
    pub index: u32,
    /// All parts up to that of the range.
    pub num_used_key_parts: u32,
    /// `eq_prefixes`: of each of the first parts the values that it may have, as the key is ordered.
    pub eq_prefixes: Vec<Vec<Vec<u8>>>,
    /// The values of the last part used.
    pub range: QuickRange,
    pub has_aggregate_function: bool,
    pub forced_by_hint: bool,
    pub max_used_key_length: u32,
}

/// `setup_range_for_skip_scan`
fn range_of(root: &SelRoot) -> QuickRange {
    let arg = &root.args[0];
    let (min, min_flag, max, max_flag) = get_ends(arg, root.is_ascending);
    let mut flag = min_flag | max_flag;
    if flag & (NO_MIN_RANGE | NO_MAX_RANGE) == 0 {
        if root.field.is_nullable() && min[0] != 0 && max[0] != 0 {
            flag |= NULL_RANGE;
        } else if min == max {
            flag |= EQ_RANGE;
        }
    }
    let end = |value: &[u8], is_open: bool| if is_open { Vec::new() } else { value.to_vec() };
    QuickRange {
        min_key: end(min, flag & NO_MIN_RANGE != 0),
        max_key: end(max, flag & NO_MAX_RANGE != 0),
        min_keypart_map: 1,
        max_keypart_map: 1,
        flag,
        rkey_func_flag: None,
    }
}

/// What the conditions say about the parts of an index: the values of the first ones, and the range behind those that are skipped.
fn prefixes_and_range(
    tree: &SelRoot,
    parts: usize,
    sql_mode: session::SqlMode,
) -> Option<(Vec<&SelRoot>, usize, &SelRoot)> {
    let (mut prefixes, mut range, mut has_gap) = (Vec::new(), None, false);
    for part in 0..parts {
        let Some(root) = get_sel_root_for_keypart(part, Some(tree), sql_mode)? else {
            has_gap = true;
            continue;
        };
        if root.kind != RootType::KeyRange {
            return None;
        }
        if !has_gap {
            if !root.args.iter().all(|arg| is_one_value(arg, root)) {
                return None;
            }
            prefixes.push(root);
        } else if range.is_none() {
            if root.args.len() > 1 {
                return None;
            }
            range = Some((part, root));
        }
    }
    range.map(|(part, root)| (prefixes, part, root))
}

impl RangeOptimizer<'_, '_> {
    /// `get_best_skip_scan`, `find_skip_scans`
    pub(super) fn get_best_skip_scan(
        &mut self,
        param: &RangeOptParam,
        tree: Option<&SelTree>,
        direction: OrderDirection,
    ) -> Option<AccessPath> {
        let forced_by_hint = self
            .r
            .lex()
            .hint_table_state(self.r.thd(), param.table, OptHints::SkipScan, 0);
        if !forced_by_hint && !self.r.thd().optimizer_switch(OPTIMIZER_SKIP_SCAN) {
            return None;
        }
        let tree = tree?;
        if self.r.lex()[self.block].leaf_tables.len() != 1
            || direction == OrderDirection::Desc
            || !self.j.group_list.is_empty()
            || self.j.select_distinct
        {
            return None;
        }
        let sums = self.own_sums(&self.j.fields);
        let is_distinct = |&sum| match self.kind(sum) {
            ItemKind::Sum(s) => matches!(
                s.functype,
                Sumfunctype::CountDistinct | Sumfunctype::SumDistinct | Sumfunctype::AvgDistinct
            ),
            _ => false,
        };
        if sums.iter().any(is_distinct) {
            return None;
        }
        let mut best: Option<AccessPath> = None;
        for (idx, &index) in param.keys.iter().enumerate() {
            if !self
                .r
                .lex()
                .compound_hint_key_enabled(param.table, index, OptHints::SkipScan)
                || self.r.lex()[param.table].covering_keys >> index & 1 == 0
            {
                continue;
            }
            let share = self.r.tables()[param.table].share.clone();
            let key = &share.keys[index as usize];
            let Some(root) = tree.keys[idx].as_deref() else {
                continue;
            };
            let parts = self.actual_key_parts(key);
            let Some((prefixes, part, range)) = prefixes_and_range(root, parts, param.memory.sql_mode) else {
                continue;
            };
            let quick = &mut self.quick;
            quick.possible_keys |= 1 << index;
            let prefix_records = self
                .check_quick_select(param, idx, root, true, false, OrderDirection::Asc)
                .map(|scan| scan.rows);
            let (cost, records) = self.cost_skip_scan(param.table, index, part, prefix_records);
            if best.as_ref().is_some_and(|b| cost >= b.cost - cost * f64::EPSILON) {
                continue;
            }
            let values = |root: &&SelRoot| root.in_key_order().map(|arg| arg.min_value.to_vec()).collect();
            let used = &key.key_part[..=part];
            let scan = IndexSkipScan {
                table: param.table,
                index,
                num_used_key_parts: part as u32 + 1,
                eq_prefixes: prefixes.iter().map(values).collect(),
                range: range_of(range),
                has_aggregate_function: !sums.is_empty(),
                forced_by_hint,
                max_used_key_length: used.iter().map(|p| u32::from(p.store_length)).sum(),
            };
            let mut path = AccessPath::new(AccessPathKind::IndexSkipScan(Box::new(scan)), -1.0);
            (path.num_output_rows, path.cost, path.init_cost) = (records as f64, cost, 0.0);
            best = Some(path);
        }
        best
    }

    /// `IndexSkipScanCost`
    fn cost_skip_scan(&self, table: TableId, index: u32, distinct_parts: usize, prefix: Option<u64>) -> (f64, u64) {
        let open = &self.r.tables()[table];
        let share = &open.share;
        let table_records = open.file.stats().records;
        let read = prefix.unwrap_or(table_records);
        let keys_per_group = open.records_per_key(index, distinct_parts - 1) as f32;
        let groups = ((read as f32 / keys_per_group) as u32).saturating_add(1);
        let mut ignored = handler::Bitmap::full(share.fields.len() as u32);
        ignored.clear(share.keys[index as usize].key_part[distinct_parts].field_index.into());
        let keys_per_range = open.records_per_key(index, distinct_parts) as u32;
        let filtering = Filtering {
            items: self.r.items(),
            tables: self.r.tables(),
            filter_for_table: self.r.lex()[table].map,
            read_tables: 0,
            fields_to_ignore: &ignored,
            rows_in_table: f64::from(keys_per_group as u32 / keys_per_range.max(1)).max(1.0),
        };
        let effect = self.j.where_cond.map_or(1.0, |cond| filtering.of(cond));
        let records = ((read as f32 * effect) as u64).max(1);
        let height = match table_records {
            0 => 1.0,
            _ => (table_records as f64).log2().ceil(),
        };
        let cpu = height * KEY_COMPARE_COST * f64::from(groups) * 2.0
            + row_evaluate_cost(records as f64)
            + records as f64 * KEY_COMPARE_COST;
        (open.index_scan_cost(index, records as f64) + cpu, records)
    }
}
