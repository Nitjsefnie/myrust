// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/range_optimizer/rowid_ordered_retrieval_plan.cc.

//! Scans of several indexes that each give their rows in the order of their positions: the rows that all of them have are found by going
//! through them side by side.

use super::{IndexRangeScan, KeyScan, RangeOptParam, RangeOptimizer, SelRoot, SelTree};
use crate::opt_costmodel::{KEY_COMPARE_COST, TableCosts, sweep_read_cost};
use crate::{AccessPath, AccessPathKind};
use handler::{Bitmap, KeyRange, RkeyFunction, make_prev_keypart_map};
use item::TableId;
use parser::OptHints;
use std::rc::Rc;

/// `AccessPath::rowid_intersection()`
#[derive(Clone, Debug)]
pub struct RowIdIntersection {
    pub table: TableId,
    pub children: Vec<AccessPath>,
    /// The ranges of the clustered primary key: not read, but what a row of the others has to be in.
    pub cpk_child: Option<AccessPath>,
    pub forced_by_hint: bool,
    /// The indexes do not have all columns, and nobody above fetches the rows.
    pub retrieve_full_rows: bool,
}

/// `AccessPath::rowid_union()`
#[derive(Clone, Debug)]
pub struct RowIdUnion {
    pub table: TableId,
    /// Each an `IndexRangeScan` or a `RowIdIntersection`.
    pub children: Vec<AccessPath>,
    pub forced_by_hint: bool,
}

/// `ROR_SCAN_INFO`
#[derive(Debug)]
struct RorScan {
    index: u32,
    records: u64,
    root: Rc<SelRoot>,
    scan: KeyScan,
    /// Of the columns that the query needs, those of the index.
    covered_fields: Bitmap,
    index_read_cost: f64,
}

/// `ROR_intersect_plan`
#[derive(Clone)]
struct RorIntersectPlan {
    /// Places in the list of scans.
    scans: Vec<usize>,
    is_covering: bool,
    covered_fields: Bitmap,
    out_rows: f64,
    total_cost: f64,
    index_records: u64,
    index_read_cost: f64,
}

/// How many of the needed columns a scan has.
fn count_of_both(a: &Bitmap, b: &Bitmap) -> usize {
    a.iter().filter(|&i| b.is_set(i)).count()
}

/// `find_intersect_order`: first the scan with the most of the columns that are still needed, and of these that with the fewest rows.
fn find_intersect_order(scans: &mut [RorScan], mut needed_fields: Bitmap) {
    for i in 0..scans.len() {
        scans[i..].sort_by(|a, b| {
            let count = |s: &RorScan| count_of_both(&s.covered_fields, &needed_fields);
            count(b).cmp(&count(a)).then(a.records.cmp(&b.records))
        });
        needed_fields.subtract(&scans[i].covered_fields);
        if needed_fields.is_empty() {
            break;
        }
    }
}

impl RangeOptimizer<'_, '_> {
    /// `get_needed_fields`: the clustered primary key is in every index.
    fn needed_fields(&self, table: TableId) -> Bitmap {
        let open = &self.r.tables()[table];
        let mut fields = open.read_set.clone();
        fields.union(&open.write_set);
        if open.share.has_primary_key() && open.file.primary_key_is_clustered() {
            let parts = open.share.keys[open.share.primary_key as usize].user_parts();
            parts.iter().for_each(|p| fields.clear(p.field_index.into()));
        }
        fields
    }

    /// `make_ror_scan`
    fn make_ror_scan(&self, param: &RangeOptParam, idx: usize, root: &Rc<SelRoot>, needed_fields: &Bitmap) -> RorScan {
        let (index, open) = (param.keys[idx], &self.r.tables()[param.table]);
        let mut covered_fields = Bitmap::new(needed_fields.len());
        for part in open.share.keys[index as usize].user_parts() {
            if needed_fields.is_set(part.field_index.into()) {
                covered_fields.set(part.field_index.into());
            }
        }
        let records = self.quick.rows[index as usize];
        let index_read_cost = open.index_scan_cost(index, records as f64);
        RorScan {
            index,
            records,
            root: root.clone(),
            scan: KeyScan {
                rows: records,
                cost: index_read_cost,
                ..KeyScan::of(self.sequence(param.table, &open.share, index, root, u16::MAX))
            },
            covered_fields,
            index_read_cost,
        }
    }

    /// `get_scan_selectivity`: the share of the rows so far that the scan leaves, as far as the columns of the others do not say it already.
    fn scan_selectivity(&mut self, param: &RangeOptParam, plan: &RorIntersectPlan, scan: &RorScan) -> f64 {
        let share = self.r.tables()[param.table].share.clone();
        let key = &share.keys[scan.index as usize];
        let is_covered = |part: u16| {
            let field = key.key_part[part as usize].field_index;
            plan.covered_fields.is_set(field.into())
        };
        let mut selectivity = 1.0;
        let mut prev_covered = is_covered(0);
        let mut prev_records = self.r.tables()[param.table].file.stats().records as f64;
        let (mut value, mut parts, mut is_null) = (Vec::new(), 0, false);
        let mut before = None;
        let mut next = Some(&scan.root);
        while let Some(root) = next {
            let arg = &root.args[0];
            let covered = is_covered(root.part);
            if covered != prev_covered {
                // The rows that have the values of the parts before this one.
                let (thd, tables) = self.r.thd_and_tables();
                let open = &mut tables[param.table];
                let last = before.unwrap_or(0);
                let records =
                    if param.use_index_statistics.get() && !is_null && open.has_records_per_key(scan.index, last) {
                        open.records_per_key(scan.index, last) as u64
                    } else {
                        let side = |flag| KeyRange {
                            key: &value,
                            keypart_map: make_prev_keypart_map(parts),
                            flag,
                        };
                        let (min, max) = (side(RkeyFunction::ReadKeyExact), side(RkeyFunction::ReadAfterKey));
                        open.records_in_range(thd, scan.index, Some(min), Some(max))
                    };
                if covered {
                    selectivity *= records as f64 / prev_records;
                    prev_records = handler::HA_POS_ERROR as f64;
                } else {
                    prev_records = records as f64;
                }
            }
            value.extend_from_slice(&arg.min_value);
            (parts, is_null) = (parts + 1, is_null | arg.is_null_interval(&root.field));
            (before, prev_covered) = (Some(root.part as usize), covered);
            next = arg.next_key_part.as_ref();
        }
        if !prev_covered {
            selectivity *= scan.records as f64 / prev_records;
        }
        selectivity
    }

    /// `ROR_intersect_plan::add`; `false`: the scan leaves as many rows as before.
    fn add_to_intersection(
        &mut self,
        param: &RangeOptParam,
        plan: &mut RorIntersectPlan,
        needed_fields: &Bitmap,
        (place, scan): (Option<usize>, &RorScan),
        ignore_cost: bool,
    ) -> bool {
        let selectivity = self.scan_selectivity(param, plan, scan);
        if selectivity == 1.0 && !ignore_cost {
            return false;
        }
        plan.out_rows *= selectivity;
        match place {
            // The clustered primary key: each position that the indexes give is compared with its ranges.
            None => plan.index_read_cost += plan.index_records as f64 * KEY_COMPARE_COST,
            Some(place) => {
                plan.index_records += scan.records;
                plan.index_read_cost += scan.index_read_cost;
                plan.covered_fields.union(&scan.covered_fields);
                plan.is_covering |= needed_fields.is_subset(&plan.covered_fields);
                plan.scans.push(place);
            }
        }
        plan.total_cost = plan.index_read_cost;
        if !plan.is_covering {
            plan.total_cost += sweep_read_cost(
                &self.r.tables()[param.table],
                plan.out_rows.trunc(),
                self.is_interrupted(),
            );
        }
        true
    }

    /// Other tables are read between the rows, so the head of the disk does not stay.
    pub(super) fn is_interrupted(&self) -> bool {
        self.j.tables > 1
    }

    fn rowid_ordered_scan(table: TableId, scan: RorScan, reuse_handler: bool) -> AccessPath {
        let mut path = AccessPath::index_range_scan(IndexRangeScan {
            sorted: true,
            can_be_used_for_ror: true,
            need_rows_in_rowid_order: true,
            reuse_handler,
            ..scan.scan.into_index_range_scan(table, scan.index)
        });
        (path.num_output_rows, path.cost, path.init_cost) = (scan.records as f64, scan.index_read_cost, 0.0);
        path
    }

    /// `get_best_ror_intersect`
    pub(super) fn get_best_ror_intersect(
        &mut self,
        param: &RangeOptParam,
        allowed: bool,
        tree: &SelTree,
        cost_est: f64,
        force_index_merge_result: bool,
        reuse_handler: bool,
    ) -> Option<AccessPath> {
        let table = param.table;
        let (forced, use_cheapest) = self.idx_merge_hint_state(table);
        let stats_records = self.r.tables()[table].file.stats().records;
        if tree.ror_scans.count_ones() < 2 || (stats_records == 0 || !allowed) && !forced {
            return None;
        }
        let share = self.r.tables()[table].share.clone();
        let cpk_no = (self.r.tables()[table].file.primary_key_is_clustered()).then_some(share.primary_key);
        let needed_fields = self.needed_fields(table);
        let (mut cpk_scan, mut scans) = (None, Vec::new());
        for (idx, root) in tree
            .keys
            .iter()
            .enumerate()
            .filter(|(idx, _)| tree.ror_scans >> idx & 1 != 0)
        {
            let scan = self.make_ror_scan(param, idx, root.as_ref()?, &needed_fields);
            match Some(scan.index) == cpk_no {
                true => cpk_scan = Some(scan),
                false => scans.push(scan),
            }
        }
        find_intersect_order(&mut scans, needed_fields.clone());
        let mut plan = RorIntersectPlan {
            scans: Vec::new(),
            is_covering: false,
            covered_fields: Bitmap::new(needed_fields.len()),
            out_rows: stats_records as f64,
            total_cost: 0.0,
            index_records: 0,
            index_read_cost: 0.0,
        };
        let (mut best_plan, mut min_cost) = (plan.clone(), f64::MAX);
        for (place, scan) in scans.iter().enumerate() {
            if plan.is_covering {
                break;
            }
            if !self
                .r
                .lex()
                .compound_hint_key_enabled(table, scan.index, OptHints::IndexMerge)
                || !self.add_to_intersection(
                    param,
                    &mut plan,
                    &needed_fields,
                    (Some(place), scan),
                    forced && !use_cheapest,
                )
            {
                continue;
            }
            let is_wanted =
                best_plan.scans.len() < 2 && force_index_merge_result && (cpk_scan.is_none() || plan.is_covering);
            if plan.total_cost < min_cost || forced && (is_wanted || !use_cheapest) {
                (best_plan, min_cost) = (plan.clone(), plan.total_cost);
            }
        }
        let num_scans = best_plan.scans.len();
        if num_scans == 0 {
            return None;
        }
        let mut cpk_scan_used = false;
        if let Some(cpk_scan) = &cpk_scan
            && !best_plan.is_covering
            && self
                .r
                .lex()
                .compound_hint_key_enabled(table, cpk_scan.index, OptHints::IndexMerge)
        {
            plan = best_plan.clone();
            self.add_to_intersection(param, &mut plan, &needed_fields, (None, cpk_scan), true);
            let is_wanted = forced && (!use_cheapest || num_scans == 1 && force_index_merge_result);
            if plan.total_cost < min_cost || is_wanted {
                (best_plan, cpk_scan_used) = (plan, true);
            }
        }
        if min_cost >= cost_est && !forced || !cpk_scan_used && num_scans < 2 {
            return None;
        }
        let mut scans: Vec<_> = scans.into_iter().map(Some).collect();
        let chosen = best_plan
            .scans
            .iter()
            .map(|&i| scans[i].take().expect("each is taken once"));
        let reuses = |i| reuse_handler && best_plan.is_covering && i == 0;
        let children = chosen.enumerate();
        let children = children.map(|(i, scan)| Self::rowid_ordered_scan(table, scan, reuses(i)));
        let children = children.collect();
        let cpk_child = cpk_scan.filter(|_| cpk_scan_used);
        let cpk_child = cpk_child.map(|scan| Self::rowid_ordered_scan(table, scan, false));
        let rows = best_plan.out_rows.max(1.0);
        let quick = &mut self.quick;
        quick.condition_rows = quick.condition_rows.min(rows as u64);
        let mut path = AccessPath::new(
            AccessPathKind::RowIdIntersection(Box::new(RowIdIntersection {
                table,
                children,
                cpk_child,
                forced_by_hint: forced,
                retrieve_full_rows: !best_plan.is_covering,
            })),
            rows,
        );
        path.cost = best_plan.total_cost;
        Some(path)
    }
}
