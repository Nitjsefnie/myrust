// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/range_optimizer/range_optimizer.cc, sql/range_optimizer/index_range_scan_plan.cc, sql/handler.cc
// (multi_range_read_info_const), sql/sql_optimizer.cc (get_quick_record_count).

//! The range optimizer: which rows of a table its keys leave to be read, and what that costs.

mod context;
mod group_index_skip_scan_plan;
mod index_merge_plan;
mod index_skip_scan_plan;
mod range_analysis;
mod rowid_ordered_retrieval_plan;
mod tree;

pub(crate) use context::{RangeContext, RangeOptimizer};
pub use group_index_skip_scan_plan::GroupIndexSkipScan;
pub use index_merge_plan::IndexMerge;
pub use index_skip_scan_plan::IndexSkipScan;
pub use range_analysis::RangeOptParam;
pub use rowid_ordered_retrieval_plan::{RowIdIntersection, RowIdUnion};
pub use tree::*;

use crate::opt_costmodel::{TableCosts, choose_ds_mrr, row_evaluate_cost};
use crate::sql_optimizer::Optimizer;
use crate::{AccessPath, OrderDirection};
use handler::{
    HA_KEY_SCAN_NOT_ROR, HA_KEYREAD_ONLY, HA_NOSAME, HA_POS_ERROR, KeyAlgorithm, KeyPart, KeyPartMap, KeyRange,
    RkeyFunction, TableShare,
};
use item::{ItemId, TableId, TableMap};
use parser::OptHints;
use session::{Reported, Sqlcom};

/// `QUICK_RANGE`: one range of a key.
#[derive(Clone, Debug, PartialEq)]
pub struct QuickRange {
    pub min_key: Vec<u8>,
    pub max_key: Vec<u8>,
    pub min_keypart_map: KeyPartMap,
    pub max_keypart_map: KeyPartMap,
    /// `NO_MIN_RANGE`, `EQ_RANGE`, …
    pub flag: u32,
    /// With `GEOM_FLAG`: how a rectangle is looked for.
    pub rkey_func_flag: Option<RkeyFunction>,
}

impl QuickRange {
    /// `QUICK_RANGE::make_min_endpoint`: where reading begins.
    pub fn first_key(&self) -> Option<KeyRange<'_>> {
        let mut key = self.start_key()?;
        if self.flag & (NEAR_MIN | EQ_RANGE | GEOM_FLAG) == 0 {
            key.flag = RkeyFunction::ReadKeyOrNext;
        }
        Some(key)
    }
    /// For `records_in_range`.
    pub fn start_key(&self) -> Option<KeyRange<'_>> {
        (!self.min_key.is_empty()).then(|| KeyRange {
            key: &self.min_key,
            keypart_map: self.min_keypart_map,
            flag: match self.rkey_func_flag {
                Some(f) => f,
                None if self.flag & NEAR_MIN != 0 => RkeyFunction::ReadAfterKey,
                None => RkeyFunction::ReadKeyExact,
            },
        })
    }
    pub fn end_key(&self) -> Option<KeyRange<'_>> {
        (!self.max_key.is_empty()).then(|| KeyRange {
            key: &self.max_key,
            keypart_map: self.max_keypart_map,
            flag: match self.flag & NEAR_MAX != 0 {
                true => RkeyFunction::ReadBeforeKey,
                false => RkeyFunction::ReadAfterKey,
            },
        })
    }
}

/// `AccessPath::index_range_scan()`
#[derive(Clone, Debug)]
pub struct IndexRangeScan {
    pub table: TableId,
    pub index: u32,
    pub ranges: Vec<QuickRange>,
    pub num_used_key_parts: u32,
    pub reverse: bool,
    /// `m_using_extended_key_parts`: backwards, by the columns of the primary key behind those of the index as well.
    pub using_extended_key_parts: bool,
    /// The rows come in the order of the key.
    pub sorted: bool,
    /// `pushed_idx_cond`
    pub index_condition: Option<ItemId>,
    /// Not `HA_MRR_USE_DEFAULT_IMPL`: the rows are read by their positions, unless the order of the key is wanted after all.
    pub uses_mrr: bool,
    pub mrr_buffer_size: usize,
    /// The MRR switch or hint, which `dsmrr_init` asks again: a BKA hint alone changes the plan only.
    pub mrr_is_on: bool,
    /// The rows can come in the order of their positions; they can be told apart by them, in whatever order.
    pub can_be_used_for_ror: bool,
    pub can_be_used_for_imerge: bool,
    /// The scan is a part of a union or an intersection, and if it is the first of one, the table itself may read it.
    pub need_rows_in_rowid_order: bool,
    pub reuse_handler: bool,
}

impl IndexRangeScan {
    /// What EXPLAIN says: turning the range around leaves its flags.
    pub fn shows_mrr(&self) -> bool {
        self.uses_mrr && !self.sorted
    }
    /// What `multi_range_read_init` decides.
    pub fn reads_by_position(&self) -> bool {
        self.mrr_is_on && self.shows_mrr() && !self.reverse
    }
}

/// The two ends of an interval, as the key is ordered.
pub fn get_ends(arg: &SelArg, ascending: bool) -> (&[u8], u32, &[u8], u32) {
    if ascending {
        return (&arg.min_value, arg.min_flag, &arg.max_value, arg.max_flag);
    }
    // `invert_max_flag`, `invert_min_flag`
    let to_min = |f: u32| (u32::from(f & NO_MAX_RANGE != 0) * NO_MIN_RANGE) | (u32::from(f & NEAR_MAX != 0) * NEAR_MIN);
    let to_max = |f: u32| (u32::from(f & NO_MIN_RANGE != 0) * NO_MAX_RANGE) | (u32::from(f & NEAR_MIN != 0) * NEAR_MAX);
    (
        &arg.max_value,
        to_min(arg.max_flag),
        &arg.min_value,
        to_max(arg.min_flag),
    )
}

/// A range being put together (`RANGE_SEQ_ENTRY`).
#[derive(Clone, Default)]
struct Partial {
    min_key: Vec<u8>,
    max_key: Vec<u8>,
    min_flag: u32,
    max_flag: u32,
    min_parts: u32,
    max_parts: u32,
    is_null: bool,
}

impl Partial {
    /// `store_min_value`: nothing can stand behind an end that is open.
    fn push_min(&mut self, value: &[u8], flag: u32) {
        if flag & NO_MIN_RANGE == 0 && self.min_flag & (NO_MIN_RANGE | NEAR_MIN) == 0 {
            self.min_key.extend(value);
            self.min_parts += 1;
        }
        self.min_flag |= flag;
    }
    fn push_max(&mut self, value: &[u8], flag: u32) {
        if flag & NO_MAX_RANGE == 0 && self.max_flag & (NO_MAX_RANGE | NEAR_MAX) == 0 {
            self.max_key.extend(value);
            self.max_parts += 1;
        }
        self.max_flag |= flag;
    }
}

struct Sequence<'a> {
    share: &'a TableShare,
    /// The number of the key.
    keyno: u32,
    primary_key_is_clustered: bool,
    /// `is_ror_scan`: one range, whose rows are in the order of their positions.
    is_ror: bool,
    ranges: Vec<QuickRange>,
    max_part: u16,
    /// The ranges go no further than the part before this one.
    end_part: u16,
}

impl Sequence<'_> {
    fn key(&self) -> &handler::Key {
        &self.share.keys[self.keyno as usize]
    }

    /// `is_key_scan_ror`: whether rows with the same first `parts` of the key are in the order of their positions.
    fn is_key_scan_ror(&self, parts: u16) -> bool {
        let key = self.key();
        let (first, rest) = key.user_parts().split_at(parts.min(key.user_defined_key_parts).into());
        let is_whole = |p: &KeyPart| self.share.fields[p.field_index as usize].key_length() == p.length.into();
        if !first.iter().all(is_whole) {
            return false;
        }
        if rest.is_empty() {
            return true;
        }
        if !self.primary_key_is_clustered || !self.share.has_primary_key() {
            return false;
        }
        let of_primary = self.share.keys[self.share.primary_key as usize].user_parts();
        let is_same = |(a, b): (&KeyPart, &KeyPart)| a.field_index == b.field_index && a.length == b.length;
        rest.len() <= of_primary.len() && rest.iter().zip(of_primary).all(is_same)
    }

    /// What `check_quick_select` looks at once the ranges are there: whether they give the rows by their positions, and whether they can be merged.
    fn order_of_rows(&self, flags: u32) -> (bool, bool) {
        let key = self.key();
        let is_imerge = !key.user_parts().iter().any(KeyPart::is_reverse);
        let is_virtual = |p: &KeyPart| self.share.fields[p.field_index as usize].is_virtual_gcol();
        let is_ordered = matches!(key.algorithm, KeyAlgorithm::Btree | KeyAlgorithm::SeSpecific)
            && flags & HA_KEY_SCAN_NOT_ROR == 0
            && !key.user_parts().iter().any(is_virtual);
        let is_clustered = self.primary_key_is_clustered && self.keyno == self.share.primary_key;
        (is_ordered && (self.is_ror && is_imerge || is_clustered), is_imerge)
    }

    /// `sel_arg_range_seq_next`, for all intervals of a part.
    fn walk(&mut self, root: &SelRoot, before: &Partial) {
        self.is_ror &= root.args.len() == 1;
        for arg in root.in_key_order() {
            if let Some(rkey_func_flag) = arg.rkey_func_flag {
                self.is_ror = false;
                self.ranges.push(QuickRange {
                    min_key: arg.min_value.to_vec(),
                    max_key: Vec::new(),
                    min_keypart_map: 1,
                    max_keypart_map: 0,
                    flag: arg.min_flag,
                    rkey_func_flag: Some(rkey_func_flag),
                });
                continue;
            }
            let (min, min_flag, max, max_flag) = get_ends(arg, root.is_ascending);
            let mut range = before.clone();
            range.push_min(min, min_flag);
            range.push_max(max, max_flag);
            range.is_null |= arg.is_null_interval(&root.field);
            let mut part = root.part;
            let end_part = self.end_part;
            if let Some(next) = arg.following(root.part).filter(|n| n.part < end_part) {
                let is_equality = min_flag == 0
                    && max_flag == 0
                    && range.min_key.len() == range.max_key.len()
                    && range.min_key[before.min_key.len()..] == range.max_key[before.max_key.len()..];
                if is_equality {
                    self.walk(next, &range);
                    continue;
                }
                self.is_ror = false;
                // `store_next_min_max_keys`: what the later parts say about the two ends.
                let (mut root, mut at) = (next, part);
                while range.min_flag & (NO_MIN_RANGE | NEAR_MIN) == 0 {
                    let first = root.in_key_order().next().expect("there is an interval");
                    let (min, flag, ..) = get_ends(first, root.is_ascending);
                    range.push_min(min, flag);
                    at = root.part;
                    match first.following(root.part).filter(|n| n.part < end_part) {
                        Some(next) => root = next,
                        None => break,
                    }
                }
                let _ = at;
                root = next;
                while range.max_flag & (NO_MAX_RANGE | NEAR_MAX) == 0 {
                    let last = root.in_key_order().last().expect("there is an interval");
                    let (.., max, flag) = get_ends(last, root.is_ascending);
                    range.push_max(max, flag);
                    match last.following(root.part).filter(|n| n.part < end_part) {
                        Some(next) => root = next,
                        None => break,
                    }
                }
                part = root.part.min(part);
            }
            self.emit(range, part);
        }
    }

    fn emit(&mut self, range: Partial, part: u16) {
        let mut flag = range.min_flag | range.max_flag;
        let open = NO_MIN_RANGE | NO_MAX_RANGE | NEAR_MIN | NEAR_MAX;
        if flag & open == 0 && range.min_key == range.max_key {
            flag = EQ_RANGE;
            let key = self.key();
            if key.flags & HA_NOSAME != 0 && part + 1 == key.user_defined_key_parts {
                flag |= UNIQUE_RANGE;
                if range.is_null {
                    flag |= NULL_RANGE;
                }
            }
        }
        if self.is_ror {
            let is_equality = flag & EQ_RANGE != 0;
            self.is_ror = (is_equality || part >= self.key().user_defined_key_parts) && self.is_key_scan_ror(part + 1);
        }
        // An end that the first parts have is an end, however open the last part is.
        for (key, no_end) in [(&range.min_key, NO_MIN_RANGE), (&range.max_key, NO_MAX_RANGE)] {
            flag = if key.is_empty() { flag | no_end } else { flag & !no_end };
        }
        self.max_part = self.max_part.max(part);
        self.ranges.push(QuickRange {
            min_key: range.min_key,
            max_key: range.max_key,
            min_keypart_map: (1 << range.min_parts) - 1,
            max_keypart_map: (1 << range.max_parts) - 1,
            flag,
            rkey_func_flag: None,
        });
    }
}

/// `eq_ranges_exceeds_limit`: so many values that statistics are used instead of looking each up.
fn eq_ranges_exceeds_limit(root: &SelRoot, count: &mut u32, limit: u32, sql_mode: session::SqlMode) -> bool {
    if limit <= 1 {
        return limit == 1;
    }
    for arg in &root.args {
        if arg.is_single_value(&root.field, sql_mode) && !arg.is_null_interval(&root.field) {
            match arg.following(root.part) {
                Some(next) => {
                    eq_ranges_exceeds_limit(next, count, limit, sql_mode);
                }
                None => *count += 1,
            }
            if *count >= limit {
                return true;
            }
        }
    }
    false
}

/// What `check_quick_select` finds out about one key.
#[derive(Debug)]
struct KeyScan {
    rows: u64,
    cost: f64,
    ranges: Vec<QuickRange>,
    used_key_parts: u32,
    /// `None`: the default implementation of multi-range reads.
    mrr_buffer_size: Option<usize>,
    is_ror: bool,
    is_imerge: bool,
}

impl KeyScan {
    /// The ranges alone.
    fn of(sequence: Sequence) -> KeyScan {
        KeyScan {
            rows: 0,
            cost: 0.0,
            used_key_parts: u32::from(sequence.max_part) + 1,
            ranges: sequence.ranges,
            mrr_buffer_size: None,
            is_ror: true,
            is_imerge: false,
        }
    }

    fn into_index_range_scan(self, table: TableId, index: u32) -> IndexRangeScan {
        IndexRangeScan {
            table,
            index,
            ranges: self.ranges,
            num_used_key_parts: self.used_key_parts,
            reverse: false,
            using_extended_key_parts: false,
            sorted: false,
            index_condition: None,
            uses_mrr: self.mrr_buffer_size.is_some(),
            mrr_buffer_size: self.mrr_buffer_size.unwrap_or(0),
            mrr_is_on: false,
            can_be_used_for_ror: self.is_ror,
            can_be_used_for_imerge: self.is_imerge,
            need_rows_in_rowid_order: false,
            reuse_handler: false,
        }
    }
}

/// What `get_key_scans_params` looks for.
#[derive(Clone, Copy)]
struct KeyScanRequest {
    index_read_must_be_used: bool,
    update_stats: bool,
    direction: OrderDirection,
    cost_est: f64,
    /// Only what gives the rows in the order of their positions.
    ror_only: bool,
}

/// `test_quick_select`
pub enum RangeResult {
    /// No row fulfils the condition.
    Impossible,
    /// Nothing cheaper than reading the whole table or its best index.
    None,
    Path(Box<AccessPath>),
}

/// How `test_quick_select` is asked.
#[derive(Clone, Copy)]
pub struct RangeRequest {
    pub tab: usize,
    pub keys_to_use: u64,
    pub prev_tables: TableMap,
    pub read_tables: TableMap,
    pub limit: u64,
    pub force_quick_range: bool,
    pub direction: OrderDirection,
}

impl RangeOptimizer<'_, '_> {
    /// `get_ranges_from_tree`; the ranges go no further than the part before `end_part`.
    fn sequence<'a>(
        &self,
        table: TableId,
        share: &'a TableShare,
        keyno: u32,
        root: &SelRoot,
        end_part: u16,
    ) -> Sequence<'a> {
        let mut sequence = Sequence {
            share,
            keyno,
            primary_key_is_clustered: self.r.tables()[table].file.primary_key_is_clustered(),
            is_ror: true,
            ranges: Vec::new(),
            max_part: 0,
            end_part,
        };
        sequence.walk(root, &Partial::default());
        sequence
    }

    /// `check_quick_select`, `multi_range_read_info_const`: the ranges of a key, how many rows they have and what reading them costs.
    fn check_quick_select(
        &mut self,
        param: &RangeOptParam,
        idx: usize,
        root: &SelRoot,
        index_only: bool,
        update_stats: bool,
        direction: OrderDirection,
    ) -> Option<KeyScan> {
        if root.kind != RootType::KeyRange || root.part != 0 {
            return None;
        }
        let (table, keyno) = (param.table, param.keys[idx]);
        let share = self.r.tables()[table].share.clone();
        let sequence = self.sequence(table, &share, keyno, root, u16::MAX);
        let limit = self.r.thd().variables.eq_range_index_dive_limit;
        let sql_mode = self.r.thd().variables.sql_mode;
        let skip_records_in_range = self.j.tabs[param.tab].skip_records_in_range;
        let use_statistics = eq_ranges_exceeds_limit(root, &mut 0, limit, sql_mode);
        param.use_index_statistics.set(use_statistics);
        let hints = self.r.lex().mrr_hints(self.r.thd(), table, keyno);
        let is_select = self.r.lex().sql_command == Sqlcom::Select;
        let (thd, tables) = self.r.thd_and_tables();
        let open = &mut tables[table];
        let mut total = 0u64;
        for range in &sequence.ranges {
            let parts = range.min_keypart_map.count_ones() as usize;
            let rows = if range.flag & UNIQUE_RANGE != 0 && range.flag & NULL_RANGE == 0 {
                1
            } else if (use_statistics || skip_records_in_range)
                && range.flag & (EQ_RANGE | NULL_RANGE) == EQ_RANGE
                && open.has_records_per_key(keyno, parts - 1)
            {
                open.records_per_key(keyno, parts - 1) as u64
            } else if skip_records_in_range {
                1
            } else {
                open.records_in_range(thd, keyno, range.start_key(), range.end_key())
            };
            if rows == HA_POS_ERROR {
                return None;
            }
            total = total.saturating_add(rows);
        }
        let flags = open.file.index_flags(&share, keyno, sequence.max_part.into(), true);
        let clustered = open.file.primary_key_is_clustered() && keyno == share.primary_key;
        let (count, rows) = (sequence.ranges.len() as f64, total as f64);
        let index_only = index_only && flags & HA_KEYREAD_ONLY != 0 && !clustered;
        let read = match index_only {
            true => open.index_scan_cost(keyno, rows),
            false => open.read_cost(keyno, count, rows),
        };
        let mut cost = read + row_evaluate_cost(rows) + 0.01;
        let mut mrr_buffer_size = None;
        if !index_only && direction == OrderDirection::NotRelevant && is_select {
            let size = thd.variables.read_rnd_buffer_size as usize;
            if let Some((of_mrr, size)) = choose_ds_mrr(thd, hints, open, keyno, total, 0, cost, size) {
                (cost, mrr_buffer_size) = (of_mrr, Some(size));
            }
        }
        let used_key_parts = u32::from(sequence.max_part) + 1;
        let (is_ror, is_imerge) = sequence.order_of_rows(open.file.index_flags(&share, keyno, 0, true));
        let quick = &mut self.quick;
        quick.rows.resize(share.keys.len(), 0);
        quick.key_parts.resize(share.keys.len(), 0);
        quick.n_ranges.resize(share.keys.len(), 0);
        quick.rows[keyno as usize] = total;
        if update_stats {
            quick.keys |= 1 << keyno;
            quick.key_parts[keyno as usize] = used_key_parts;
            quick.n_ranges[keyno as usize] = sequence.ranges.len() as u32;
            quick.condition_rows = quick.condition_rows.min(total);
        }
        quick.possible_keys |= 1 << keyno;
        Some(KeyScan {
            rows: total,
            cost,
            mrr_buffer_size,
            ranges: sequence.ranges,
            used_key_parts,
            is_ror,
            is_imerge,
        })
    }

    /// `get_key_scans_params`: the cheapest key, if it is cheaper than `cost_est`.
    fn get_key_scans_params(
        &mut self,
        param: &RangeOptParam,
        tree: &mut SelTree,
        request: KeyScanRequest,
    ) -> Option<AccessPath> {
        let KeyScanRequest {
            update_stats,
            direction,
            cost_est,
            ..
        } = request;
        let covering = match request.index_read_must_be_used {
            true => u64::MAX,
            false => self.r.lex()[param.table].covering_keys,
        };
        let (is_forced, use_cheapest) = self.idx_merge_hint_state(param.table);
        tree.ror_scans = 0;
        let mut best: Option<(KeyScan, u32)> = None;
        for (idx, root) in tree.keys.iter().enumerate() {
            let Some(root) = root else {
                continue;
            };
            let keyno = param.keys[idx];
            if root.may_become_smaller() {
                self.needed_reg |= 1 << keyno;
            }
            let index_only = covering >> keyno & 1 != 0;
            let Some(scan) = self.check_quick_select(param, idx, root, index_only, update_stats, direction) else {
                continue;
            };
            if request.ror_only && !scan.is_ror
                || !self
                    .r
                    .lex()
                    .compound_hint_key_enabled(param.table, keyno, OptHints::IndexMerge)
            {
                continue;
            }
            tree.ror_scans |= u64::from(scan.is_ror) << idx;
            if best.as_ref().map_or(cost_est, |(b, _)| b.cost) > scan.cost
                || is_forced && (!use_cheapest || best.is_none())
            {
                best = Some((scan, keyno));
            }
        }
        let (scan, index) = best?;
        let (rows, cost) = (scan.rows as f64, scan.cost);
        let mut path = AccessPath::index_range_scan(IndexRangeScan {
            mrr_is_on: self.r.lex().mrr_hints(self.r.thd(), param.table, index).0,
            ..scan.into_index_range_scan(param.table, index)
        });
        (path.num_output_rows, path.cost) = (rows, cost);
        Some(path)
    }

    /// `test_quick_select`
    pub fn test_quick_select(&mut self, request: RangeRequest, cond: Option<ItemId>) -> Result<RangeResult, Reported> {
        let table = self.j.tabs[request.tab].table();
        self.needed_reg = 0;
        // A table that is not filled yet cannot tell how many rows a range has.
        if !self.r.tables()[table].created {
            return Ok(RangeResult::None);
        }
        let records = self.j.tabs[request.tab].stats_records.max(1);
        let open = &self.r.tables()[table];
        let mut scan_time = row_evaluate_cost(records as f64) + 1.0;
        let mut cost_est = open.table_scan_cost() + 1.1 + scan_time;
        if self.r.lex()[table].force_index {
            (scan_time, cost_est) = (f64::MAX, f64::MAX);
        }
        if request.limit < records {
            // The index is wanted for its order.
            cost_est = open.page_read_cost(records as f64) + 1.0 + scan_time;
        } else if cost_est <= 2.0 && !request.force_quick_range {
            return Ok(RangeResult::None);
        }
        let keys = request.keys_to_use & self.r.lex()[table].keys_in_use_for_query;
        let Some(mut param) = self.range_optimizer_param(table, request.tab, keys) else {
            return Ok(RangeResult::None);
        };
        param.prev_tables = request.prev_tables | item::INNER_TABLE_BIT;
        param.read_tables = request.read_tables | item::INNER_TABLE_BIT;
        let covering = self.r.lex()[table].covering_keys;
        if covering != 0 {
            let open = &self.r.tables()[table];
            let shortest = crate::sql_optimizer::find_shortest_key(open, covering);
            let of_index = open.index_scan_cost(shortest, records as f64) + row_evaluate_cost(records as f64);
            cost_est = cost_est.min(of_index);
        }
        let mut tree = match cond {
            Some(cond) => self.range_tree(&param, cond)?,
            None => None,
        };
        match tree.as_ref().map(|t| t.kind) {
            Some(TreeType::Impossible) => return Ok(RangeResult::Impossible),
            Some(TreeType::Always) => tree = None,
            _ => {}
        }
        // With or without ranges, a group may be one look into an index.
        let mut best = self.get_best_group_skip_scan(&param, tree.as_ref(), request.direction, cost_est);
        if let Some(path) = &best {
            self.quick.condition_rows = (path.num_output_rows as u64).min(records);
        }
        best = best.filter(|path| path.cost < cost_est);
        let mut cost_est = best.as_ref().map_or(cost_est, |path| path.cost);
        let mut is_forced = false;
        if let Some(path) = self.get_best_skip_scan(&param, tree.as_ref(), request.direction) {
            self.quick.condition_rows = (path.num_output_rows as u64).min(records);
            is_forced = path.is_forced_by_hint();
            if path.cost < cost_est || is_forced {
                cost_est = path.cost;
                best = Some(path);
            }
        }
        if let Some(mut tree) = tree.filter(|_| !is_forced) {
            let wanted = KeyScanRequest {
                index_read_must_be_used: false,
                update_stats: true,
                direction: request.direction,
                cost_est,
                ror_only: false,
            };
            best = self.get_key_scans_params(&param, &mut tree, wanted).or(best);
            if request.direction != OrderDirection::Desc {
                cost_est = best.as_ref().map_or(cost_est, |path| path.cost);
                best = self.get_best_index_merge(&param, &mut tree, cost_est).or(best);
            }
        }
        Ok(match best {
            Some(path) if (path.num_output_rows as u64) == 0 => RangeResult::Impossible,
            Some(mut path) => {
                self.set_scan_order(&mut path, request.direction);
                RangeResult::Path(Box::new(path))
            }
            None => RangeResult::None,
        })
    }

    fn set_scan_order(&self, path: &mut AccessPath, direction: OrderDirection) {
        if let crate::AccessPathKind::IndexRangeScan(scan) = &mut path.kind {
            let is_btree = self.r.tables()[scan.table].share.keys[scan.index as usize].algorithm != KeyAlgorithm::Hash;
            scan.sorted = is_btree && direction != OrderDirection::NotRelevant;
        }
    }
}

impl Optimizer<'_, '_> {
    /// `test_quick_select` for a table of the plan that is being made
    pub fn test_quick_select(&mut self, request: RangeRequest, cond: Option<ItemId>) -> Result<RangeResult, Reported> {
        self.with_ranges(Some(request.tab), |ranges| ranges.test_quick_select(request, cond))
    }

    /// `check_skip_records_in_range_qualification`: where one index is forced on the only table, nobody needs to know how many rows it gives.
    fn check_skip_records_in_range_qualification(&self, tab: usize) -> bool {
        let (table, block) = (self.j.tabs[tab].table(), &self.r.lex[self.block]);
        let t = &self.r.lex[table];
        let is_simple = self.r.lex.query_blocks.len() == 1 && self.r.lex.sroutines.is_empty();
        let has_one = t.force_index && t.keys_in_use_for_query.count_ones() == 1 && block.table_nest.len() == 1;
        if !is_simple || !has_one || !block.ftfunc_list.is_empty() || block.is_grouped() || block.is_distinct() {
            return false;
        }
        let key = t.keys_in_use_for_query.trailing_zeros();
        !block.is_ordered() || self.test_if_order_by_key(&block.order_list, tab, key).direction != 0
    }

    /// `get_quick_record_count`: how many rows the keys leave; `None`: they say nothing.
    pub(crate) fn get_quick_record_count(
        &mut self,
        tab: usize,
        limit: u64,
        cond: Option<ItemId>,
    ) -> Result<RangeResult, Reported> {
        self.j.tabs[tab].skip_records_in_range = self.check_skip_records_in_range_qualification(tab);
        let t = &self.j.tabs[tab];
        let request = RangeRequest {
            tab,
            keys_to_use: t.const_keys | t.skip_scan_keys,
            prev_tables: 0,
            // Values of a query further out are known when this one runs, but not yet.
            read_tables: 0,
            limit,
            force_quick_range: false,
            direction: OrderDirection::NotRelevant,
        };
        self.test_quick_select(request, cond)
    }
}
