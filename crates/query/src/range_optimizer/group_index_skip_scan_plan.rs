// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/range_optimizer/group_index_skip_scan_plan.h, sql/range_optimizer/group_index_skip_scan_plan.cc,
// sql/sql_optimizer.cc (is_indexed_agg_distinct).

//! Whether GROUP BY, DISTINCT or an aggregate of DISTINCT values can be had by one look into an index for each group, and what that costs.
//! Which queries these are is told at length above `get_best_group_skip_scan` in MySQL; the names of the conditions are from there.

use super::{
    EQ_RANGE, NEAR_MAX, NEAR_MIN, NO_MAX_RANGE, NO_MIN_RANGE, NULL_RANGE, Partial, QuickRange, RangeOptParam, RootType,
    SelArg, SelRoot, SelTree, Sequence, get_sel_root_for_keypart,
};
use crate::opt_costmodel::{KEY_COMPARE_COST, TableCosts, row_evaluate_cost};
use crate::optimizer_switch::{OPTIMIZER_SWITCH_USE_INDEX_EXTENSIONS, OptimizerSwitch};
use crate::sql_optimizer::Optimizer;
use crate::{AccessPath, AccessPathKind, OlapType, OrderDirection};
use handler::{HA_NO_INDEX_ACCESS, HA_NOSAME, HA_PRIMARY_KEY_IN_READ_INDEX, ItemResult, Key, MAX_KEY};
use handler::{make_keypart_map, make_prev_keypart_map};
use item::{Functype, ItemId, ItemKind, Sumfunctype, TableId, Walk};
use std::collections::BTreeSet;

/// `AccessPath::group_index_skip_scan()` with its `GroupIndexSkipScanParameters`
#[derive(Clone, Debug)]
pub struct GroupIndexSkipScan {
    pub table: TableId,
    pub index: u32,
    pub num_used_key_parts: u32,
    pub min_functions: Vec<ItemId>,
    pub max_functions: Vec<ItemId>,
    pub have_agg_distinct: bool,
    /// The part that is the argument of MIN and MAX.
    pub min_max_arg_part: Option<usize>,
    pub group_prefix_len: u32,
    pub group_key_parts: u32,
    /// Of the parts between those of the group and that of MIN and MAX, each of which has to have a given value.
    pub key_infix_len: u32,
    /// The parts of the group and of the infix.
    pub real_key_parts: u32,
    pub max_used_key_length: u32,
    /// The next group is looked for entry by entry.
    pub is_index_scan: bool,
    pub prefix_ranges: Vec<QuickRange>,
    pub min_max_ranges: Vec<QuickRange>,
    pub key_infix_ranges: Vec<Vec<QuickRange>>,
}

/// `GroupIndexSkipScanInfo`
struct Candidate {
    scan: GroupIndexSkipScan,
    /// Its place among the keys that are looked at.
    idx: usize,
    /// How many rows the ranges of the group have; `None` is not known.
    quick_prefix_records: Option<u64>,
    cost: f64,
    records: u64,
}

/// What the aggregates of the query are, as far as a scan of this kind can have them.
struct Wanted {
    min_functions: Vec<ItemId>,
    max_functions: Vec<ItemId>,
    min_max_arg: Option<ItemId>,
    /// The arguments of COUNT, SUM and AVG of DISTINCT values.
    agg_distinct: Option<Vec<ItemId>>,
}

/// The interval is one value, or NULL.
pub(super) fn is_one_value(arg: &SelArg, root: &SelRoot) -> bool {
    let open = NO_MIN_RANGE | NO_MAX_RANGE | NEAR_MIN | NEAR_MAX;
    let is_null = |value: &[u8]| root.field.is_nullable() && value[0] != 0;
    (arg.min_flag | arg.max_flag) & open == 0
        && (is_null(&arg.min_value) && is_null(&arg.max_value) || arg.min_value == arg.max_value)
}

/// `add_range`
fn add_range(arg: &SelArg, root: &SelRoot, ranges: &mut Vec<QuickRange>) {
    let mut flag = arg.min_flag | arg.max_flag;
    if flag & NO_MIN_RANGE != 0 && flag & NO_MAX_RANGE != 0 {
        return;
    }
    if flag & (NO_MIN_RANGE | NO_MAX_RANGE) == 0 {
        let is_null = |value: &[u8]| root.field.is_nullable() && value[0] != 0;
        match (is_null(&arg.min_value), is_null(&arg.max_value)) {
            (true, true) => flag |= NULL_RANGE,
            (false, false) if arg.min_value == arg.max_value => flag |= EQ_RANGE,
            _ => {}
        }
    }
    let map = make_keypart_map(root.part.into());
    ranges.push(QuickRange {
        min_key: arg.min_value.to_vec(),
        max_key: arg.max_value.to_vec(),
        min_keypart_map: map,
        max_keypart_map: map,
        flag,
        rkey_func_flag: None,
    });
}

/// The intervals of a part, which are the same behind all those of the parts before it.
fn root_of_part(mut root: &SelRoot, part: usize) -> Option<&SelRoot> {
    while usize::from(root.part) != part {
        root = root.args[0].next_key_part.as_deref()?;
    }
    Some(root)
}

/// What the parts between the group and the argument of MIN and MAX add (`check_key_infix`).
struct Infix {
    length: u32,
    /// The first part behind it.
    end: usize,
    factor: u32,
}

/// `check_key_infix`: each part from `first` up to `min_max_part`, or as far as there are conditions, has to have given values.
fn check_key_infix(
    tree: Option<&SelRoot>,
    key: &Key,
    (first, last): (usize, usize),
    min_max_part: Option<usize>,
    param: &RangeOptParam,
) -> Option<Infix> {
    let mut infix = Infix {
        length: 0,
        end: min_max_part.unwrap_or(last),
        factor: 1,
    };
    for part in first..infix.end {
        let found = get_sel_root_for_keypart(part, tree, param.memory.sql_mode)?;
        let Some(root) = found.filter(|r| r.kind == RootType::KeyRange) else {
            infix.end = part;
            return min_max_part.is_none().then_some(infix);
        };
        if !root.args.iter().all(|arg| is_one_value(arg, root)) {
            return None;
        }
        infix.length += u32::from(key.key_part[part].store_length);
        infix.factor = infix.factor.wrapping_mul(root.args.len() as u32);
    }
    Some(infix)
}

impl Optimizer<'_, '_> {
    /// `is_indexed_agg_distinct`: the columns of COUNT, SUM and AVG of DISTINCT values, if all have the same and there is nothing else but MIN
    /// and MAX.
    pub(crate) fn is_indexed_agg_distinct(&self) -> Option<Vec<ItemId>> {
        let b = &self.r.lex[self.block];
        if b.original_tables_map > 1 || self.j.select_distinct || b.olap != OlapType::Unspecified {
            return None;
        }
        let (mut all, mut first) = (Vec::new(), BTreeSet::new());
        for sum in self.own_sums(&self.j.fields) {
            let ItemKind::Sum(s) = self.kind(sum) else {
                continue;
            };
            match s.functype {
                Sumfunctype::Min | Sumfunctype::Max => continue,
                Sumfunctype::CountDistinct => {}
                Sumfunctype::AvgDistinct | Sumfunctype::SumDistinct if s.args.len() == 1 => {}
                _ => return None,
            }
            let fields: Vec<_> = s.args.iter().map(|&a| self.r.items.real_item(a)).collect();
            if !fields.iter().all(|&f| matches!(self.kind(f), ItemKind::Field(_))) {
                return None;
            }
            let columns: BTreeSet<_> = fields.iter().map(|&f| self.field_pos(f).1).collect();
            if first.is_empty() {
                first = columns;
            } else if first != columns {
                return None;
            }
            all.extend(fields);
        }
        (!all.is_empty()).then_some(all)
    }

    /// The first part of `collect_group_skip_scans`: what does not depend on the index.
    fn wanted_of_groups(&self, param: &RangeOptParam, tree: Option<&SelTree>) -> Option<Wanted> {
        let b = &self.r.lex[self.block];
        let is_field = |id: ItemId| matches!(self.kind(self.r.items.real_item(id)), ItemKind::Field(_));
        // B0, B3
        if self.r.tables[param.table].state.cached_table_flags & HA_NO_INDEX_ACCESS != 0
            || b.original_tables_map != 1
            || self.r.lex[param.table].map != 1
            || b.olap == OlapType::Rollup
        {
            return None;
        }
        let agg_distinct = self.is_indexed_agg_distinct();
        if self.j.group_list.is_empty() && !self.j.select_distinct && agg_distinct.is_none() {
            return None;
        }
        let sums = self.own_sums(&self.j.fields);
        if !sums.is_empty() && b.leaf_tables.len() != 1 {
            return None;
        }
        let mut wanted = Wanted {
            min_functions: Vec::new(),
            max_functions: Vec::new(),
            min_max_arg: None,
            agg_distinct,
        };
        // SA1, SA4
        for sum in sums {
            let ItemKind::Sum(s) = self.kind(sum) else {
                continue;
            };
            match s.functype {
                Sumfunctype::Min => wanted.min_functions.push(sum),
                Sumfunctype::Max => wanted.max_functions.push(sum),
                Sumfunctype::CountDistinct | Sumfunctype::SumDistinct | Sumfunctype::AvgDistinct
                    if wanted.agg_distinct.is_some() =>
                {
                    continue;
                }
                _ => return None,
            }
            let arg = self.r.items.real_item(s.args[0]);
            if !is_field(arg) {
                return None;
            }
            let first = *wanted.min_max_arg.get_or_insert(arg);
            if self.field_pos(first) != self.field_pos(arg) {
                return None;
            }
        }
        // WA2
        match (tree, self.j.where_cond, wanted.min_max_arg) {
            (Some(tree), ..) if !tree.merges.is_empty() => return None,
            (None, Some(cond), Some(arg)) => {
                let (mut has_arg, mut has_others) = (false, false);
                self.min_max_inspect_cond_for_fields(cond, arg, &mut has_arg, &mut has_others);
                if has_arg && has_others {
                    return None;
                }
            }
            _ => {}
        }
        // SA7
        if wanted.agg_distinct.is_some() && wanted.min_max_arg.is_some() {
            return None;
        }
        // SA5, GA4
        let visible = self.r.lex.visible_fields(self.r.items, self.block);
        if self.j.select_distinct && !visible.into_iter().all(is_field) {
            return None;
        }
        if !self.j.group_list.iter().all(|g| is_field(self.order_item(g))) {
            return None;
        }
        Some(wanted)
    }

    /// `min_max_inspect_cond_for_fields`
    fn min_max_inspect_cond_for_fields(&self, cond: ItemId, arg: ItemId, has_arg: &mut bool, has_others: &mut bool) {
        let cond = self.r.items.real_item(cond);
        match self.kind(cond) {
            ItemKind::Cond(_) | ItemKind::Func(_) => {
                for child in self.args(cond) {
                    self.min_max_inspect_cond_for_fields(child, arg, has_arg, has_others);
                }
            }
            ItemKind::Field(_) if self.field_pos(cond) == self.field_pos(arg) => *has_arg = true,
            ItemKind::Field(_) => *has_others = true,
            _ => {}
        }
    }

    /// `check_group_min_max_predicates` (SA3): the argument of MIN and MAX is only compared with constants.
    fn check_group_min_max_predicates(&self, cond: ItemId, arg: ItemId) -> bool {
        let cond = self.r.items.real_item(cond);
        match self.kind(cond) {
            ItemKind::Cond(c) => return c.list.iter().all(|&i| self.check_group_min_max_predicates(i, arg)),
            ItemKind::Field(_) => return true,
            ItemKind::Func(_) => {}
            _ => return false,
        }
        let functype = self.functype(cond);
        if functype == Some(Functype::MultiEq) {
            return true;
        }
        self.args(cond).into_iter().all(|child| {
            let child = self.r.items.real_item(child);
            match self.kind(child) {
                ItemKind::Field(_) if self.field_pos(child) == self.field_pos(arg) => {
                    use Functype::*;
                    let is_range = matches!(
                        functype,
                        Some(Equal | Lt | Le | Gt | Ge | Between | Isnull | Isnotnull | Eq | Ne)
                    );
                    is_range && self.compares_as_index(cond, arg)
                }
                ItemKind::Field(_) => true,
                ItemKind::Func(_) => self.check_group_min_max_predicates(child, arg),
                _ => self.r.items[child].base.const_item(),
            }
        })
    }

    /// A comparison of the column with constants, by the order that the index has.
    fn compares_as_index(&self, cond: ItemId, arg: ItemId) -> bool {
        let Some((_, values, _)) = self.is_simple_predicate(cond) else {
            return false;
        };
        let field = self.r.items.field_of(arg).expect("it is a column");
        let &[value] = &values[..] else {
            return true;
        };
        if self.r.items[arg].result_type() != ItemResult::String {
            return true;
        }
        match self.r.items[value].result_type() {
            ItemResult::String => {
                let collation = self.compare_collation(cond);
                collation.is_some_and(|c| std::ptr::eq(c, field.charset))
            }
            other => field.cmp_type() == other,
        }
    }

    /// `actual_key_parts`
    pub(super) fn actual_key_parts(&self, key: &Key) -> usize {
        match self.r.thd.optimizer_switch(OPTIMIZER_SWITCH_USE_INDEX_EXTENSIONS) {
            true => key.actual_key_parts(),
            false => key.user_defined_key_parts.into(),
        }
    }

    /// B1: the index has every column that is read, and has it itself: no lookup can be made by the parts of two indexes.
    fn is_covered_by(&self, table: TableId, index: u32) -> bool {
        if self.r.lex[table].covering_keys >> index & 1 == 0 {
            return false;
        }
        let open = &self.r.tables[table];
        let share = &open.share;
        let primary = share.primary_key;
        if primary == MAX_KEY || index == primary || open.state.cached_table_flags & HA_PRIMARY_KEY_IN_READ_INDEX == 0 {
            return true;
        }
        let extended = self.r.thd.optimizer_switch(OPTIMIZER_SWITCH_USE_INDEX_EXTENSIONS)
            && share.keys[index as usize].flags & HA_NOSAME == 0;
        open.read_set.iter().all(|i| {
            let field = &share.fields[i as usize];
            let keys = match extended {
                true => field.part_of_key,
                false => field.part_of_key_not_extended,
            };
            keys >> index & 1 != 0
        })
    }

    /// The rest of `collect_group_skip_scans`, for one index. `None`: it does not do.
    fn group_skip_scan_of(
        &mut self,
        param: &RangeOptParam,
        idx: usize,
        tree: Option<&SelTree>,
        wanted: &Wanted,
    ) -> Option<Candidate> {
        let (table, index) = (param.table, param.keys[idx]);
        if !self.is_covered_by(table, index) {
            return None;
        }
        let share = self.r.tables[table].share.clone();
        let key = &share.keys[index as usize];
        let parts = self.actual_key_parts(key);
        let of_index = tree.and_then(|t| t.keys[idx].clone());
        let of_index = of_index.as_deref();
        let place = |o: &Self, id: ItemId| {
            let (of, field) = o.field_pos(o.r.items.real_item(id));
            (of == table)
                .then(|| key.key_part[..parts].iter().position(|p| p.field_index == field))
                .flatten()
        };
        let (mut group_parts, mut prefix_len) = (0, 0);
        // All columns of the group have one value: there is one group.
        let mut is_single_group = false;
        if !self.j.group_list.is_empty() {
            let mut of_part = of_index;
            // GA1
            for (part, group) in self.j.group_list.iter().enumerate().take(parts) {
                if place(self, self.order_item(group)) != Some(part) {
                    return None;
                }
                prefix_len += u32::from(key.key_part[part].store_length);
                group_parts += 1;
                let one = of_part.filter(|r| usize::from(r.part) == part && r.args.len() == 1);
                is_single_group = one.is_some_and(|r| !r.args[0].is_everything() && is_one_value(&r.args[0], r));
                of_part = one
                    .filter(|_| is_single_group)
                    .and_then(|r| r.args[0].next_key_part.as_deref());
            }
        }
        if self.j.group_list.is_empty() && self.j.select_distinct || wanted.agg_distinct.is_some() {
            // GA2: the columns are the first parts, in whatever order.
            let visible = self.r.lex.visible_fields(self.r.items, self.block);
            let count = visible.len();
            let mut used: BTreeSet<usize> = (0..group_parts).collect();
            for &item in wanted.agg_distinct.as_ref().unwrap_or(&visible) {
                let part = place(self, item)?;
                if wanted.agg_distinct.is_none() && part >= count {
                    return None;
                }
                if used.insert(part) {
                    prefix_len += u32::from(key.key_part[part].store_length);
                    group_parts += 1;
                }
            }
            if used.last().is_none_or(|&last| last + 1 != used.len()) {
                return None;
            }
        }
        // SA2
        let min_max_part = match wanted.min_max_arg {
            Some(arg) => Some(place(self, arg).filter(|&part| part >= group_parts)?),
            None => None,
        };
        // SA6
        let clustered = index == share.primary_key && self.r.tables[table].file.primary_key_is_clustered();
        if wanted.agg_distinct.is_some() && clustered {
            return None;
        }
        // NGA1, NGA2
        let mut first_non_infix = min_max_part;
        let mut infix = (0, 1);
        let has_gap = group_parts < parts && min_max_part.is_none_or(|p| p > group_parts);
        if has_gap && tree.is_some() {
            let found = check_key_infix(of_index, key, (group_parts, parts), min_max_part, param)?;
            first_non_infix = Some(found.end);
            infix = (found.length, found.factor);
        } else if has_gap && min_max_part.is_some() {
            return None;
        } else if let Some(cond) = self.j.where_cond.filter(|_| has_gap) {
            let behind = &key.key_part[group_parts..parts];
            let is_behind = self
                .r
                .items
                .walk(cond, Walk::Postfix, &mut |items, id| match &items[id].kind {
                    ItemKind::Field(f) => {
                        f.table == Some(table) && behind.iter().any(|p| p.field_index == f.field_index)
                    }
                    _ => false,
                });
            if is_behind {
                return None;
            }
        }
        // WA1
        if let Some(first) = first_non_infix {
            let read = &self.r.tables[table].read_set;
            let behind = first + usize::from(min_max_part.is_some());
            if (key.key_part[..parts].iter().skip(behind)).any(|p| read.is_set(p.field_index.into())) {
                return None;
            }
        }
        // WA2
        if let (Some(_), Some(part)) = (tree, min_max_part) {
            let root = get_sel_root_for_keypart(part, of_index, param.memory.sql_mode)?;
            if root.is_some_and(|r| r.kind != RootType::KeyRange) {
                return None;
            }
        }
        let infix_parts = match infix.0 {
            0 => 0,
            _ => first_non_infix.map_or(0, |end| end - group_parts),
        };
        let used_parts = group_parts + infix_parts;
        let rows =
            of_index.and_then(|root| self.check_quick_select(param, idx, root, false, true, OrderDirection::Asc));
        let quick_prefix_records = rows.map(|scan| scan.rows);
        let scan = GroupIndexSkipScan {
            table,
            index,
            num_used_key_parts: used_parts as u32,
            min_functions: wanted.min_functions.clone(),
            max_functions: wanted.max_functions.clone(),
            have_agg_distinct: wanted.agg_distinct.is_some(),
            min_max_arg_part: min_max_part,
            group_prefix_len: prefix_len,
            group_key_parts: group_parts as u32,
            key_infix_len: infix.0,
            real_key_parts: used_parts as u32,
            max_used_key_length: prefix_len + infix.0,
            is_index_scan: false,
            prefix_ranges: Vec::new(),
            min_max_ranges: Vec::new(),
            key_infix_ranges: Vec::new(),
        };
        let prefix_records = quick_prefix_records.filter(|_| tree.is_some());
        let (cost, records) = self.cost_group_skip_scan(&scan, prefix_records, infix.1, is_single_group);
        Some(Candidate {
            scan,
            idx,
            quick_prefix_records,
            cost,
            records,
        })
    }

    /// `cost_group_skip_scan`, in the types that MySQL counts in
    fn cost_group_skip_scan(
        &self,
        scan: &GroupIndexSkipScan,
        prefix_records: Option<u64>,
        infix_factor: u32,
        is_single_group: bool,
    ) -> (f64, u64) {
        let open = &self.r.tables[scan.table];
        let key = &open.share.keys[scan.index as usize];
        let stats = open.file.stats();
        let records = stats.records;
        let keys_per_block = stats.block_size / 2 / (key.key_length + open.file.ref_length()) + 1;
        let blocks = (records / u64::from(keys_per_block)) as u32 + 1;
        let per_key = |parts: u32| open.records_per_key(scan.index, parts as usize - 1) as f32;
        let keys_per_group = per_key(scan.group_key_parts);
        let mut groups = 1;
        if !is_single_group {
            groups = (records as f32 / keys_per_group) as u32 + 1;
            if let Some(rows) = prefix_records {
                let selectivity = rows as f64 / records as f64;
                groups = ((f64::from(groups) * selectivity).round_ties_even() as u32).max(1);
            }
        }
        let io_blocks = if scan.real_key_parts > scan.group_key_parts {
            let mut in_subgroup = per_key(scan.real_key_parts);
            if !open.has_records_per_key(scan.index, scan.real_key_parts as usize - 1) {
                in_subgroup = in_subgroup.min(keys_per_group);
            }
            in_subgroup *= infix_factor as f32;
            let overlap = if in_subgroup >= keys_per_block as f32 {
                1.0
            } else {
                let blocks_per_group = f64::from(blocks) / f64::from(groups);
                (blocks_per_group * f64::from(in_subgroup - 1.0) / f64::from(keys_per_group)).min(1.0)
            };
            (f64::from(groups) * (1.0 + overlap)).min(blocks.into())
        } else if keys_per_group > keys_per_block as f32 {
            let both = !scan.min_functions.is_empty() && !scan.max_functions.is_empty();
            f64::from(groups) + if both { 1.0 } else { 0.0 }
        } else {
            blocks.into()
        };
        let io = open.page_read_cost_index(scan.index, io_blocks);
        let groups = groups.wrapping_mul(infix_factor);
        if keys_per_block <= 1 {
            return (f64::MAX, groups.into());
        }
        let height = match records {
            0 => 1.0,
            _ => ((records as f64).ln() / f64::from(keys_per_block).ln()).ceil(),
        };
        let cpu = f64::from(groups) * (height * KEY_COMPARE_COST + row_evaluate_cost(1.0));
        (io + cpu, groups.into())
    }

    /// `get_best_group_skip_scan`
    pub(super) fn get_best_group_skip_scan(
        &mut self,
        param: &RangeOptParam,
        tree: Option<&SelTree>,
        direction: OrderDirection,
        cost_est: f64,
    ) -> Option<AccessPath> {
        if direction == OrderDirection::Desc {
            return None;
        }
        let wanted = self.wanted_of_groups(param, tree)?;
        let mut best: Option<Candidate> = None;
        for idx in 0..param.keys.len() {
            let Some(new) = self.group_skip_scan_of(param, idx, tree, &wanted) else {
                continue;
            };
            // `select_best_group_skip_scan`
            if best
                .as_ref()
                .is_none_or(|b| new.cost < b.cost - new.cost * f64::EPSILON)
            {
                best = Some(new);
            }
        }
        self.make_group_skip_scan_path(param, tree, best?, &wanted, cost_est)
    }

    /// `make_group_skip_scan_path`
    fn make_group_skip_scan_path(
        &self,
        param: &RangeOptParam,
        tree: Option<&SelTree>,
        candidate: Candidate,
        wanted: &Wanted,
        cost_est: f64,
    ) -> Option<AccessPath> {
        if tree.is_some() && candidate.quick_prefix_records == Some(0) {
            return None;
        }
        if let (Some(cond), Some(arg)) = (self.j.where_cond, wanted.min_max_arg)
            && !self.check_group_min_max_predicates(cond, arg)
        {
            return None;
        }
        let mut scan = candidate.scan;
        let share = &self.r.tables[param.table].share;
        let key = &share.keys[scan.index as usize];
        let root = tree.and_then(|t| t.keys[candidate.idx].as_deref());
        for part in scan.group_key_parts..scan.real_key_parts {
            let mut ranges = Vec::new();
            if let Some(root) = root.and_then(|r| root_of_part(r, part as usize)) {
                root.in_key_order().for_each(|arg| add_range(arg, root, &mut ranges));
            }
            scan.key_infix_ranges.push(ranges);
        }
        if let Some(part) = scan.min_max_arg_part {
            if let Some(root) = root.and_then(|r| root_of_part(r, part)) {
                root.args
                    .iter()
                    .for_each(|arg| add_range(arg, root, &mut scan.min_max_ranges));
            }
            let (has_min, has_max) = (!scan.min_functions.is_empty(), !scan.max_functions.is_empty());
            let info = &key.key_part[part];
            let uses_part = match (scan.min_max_ranges.first(), scan.min_max_ranges.last()) {
                (Some(first), Some(last)) => {
                    has_min && last.flag & NO_MIN_RANGE == 0 || has_max && first.flag & NO_MAX_RANGE == 0
                }
                // The first entry that is not NULL is looked up.
                _ => has_min && share.fields[info.field_index as usize].is_nullable(),
            };
            if uses_part {
                scan.max_used_key_length += u32::from(info.store_length);
                scan.num_used_key_parts += 1;
            }
        }
        if let Some(root) = root.filter(|_| candidate.quick_prefix_records.is_some()) {
            let mut sequence = Sequence {
                key,
                ranges: Vec::new(),
                max_part: 0,
                end_part: scan.group_key_parts as u16,
            };
            sequence.walk(root, &Partial::default());
            scan.prefix_ranges = sequence.ranges;
            let longest = scan
                .prefix_ranges
                .iter()
                .map(|r| r.min_key.len().max(r.max_key.len()))
                .max();
            // Of a longer key `x < 'ab'` becomes `x[0] <= 'a'`.
            if longest.is_some_and(|longest| scan.group_prefix_len < longest as u32) {
                scan.prefix_ranges
                    .iter_mut()
                    .for_each(|r| r.flag &= !(NEAR_MIN | NEAR_MAX));
            }
        }
        debug_assert!(make_prev_keypart_map(scan.real_key_parts) != 0);
        scan.is_index_scan = cost_est < candidate.cost && scan.have_agg_distinct;
        let cost = if scan.is_index_scan { 0.0 } else { candidate.cost };
        let mut path = AccessPath::new(AccessPathKind::GroupIndexSkipScan(Box::new(scan)), -1.0);
        (path.num_output_rows, path.cost, path.init_cost) = (candidate.records as f64, cost, 0.0);
        Some(path)
    }
}
