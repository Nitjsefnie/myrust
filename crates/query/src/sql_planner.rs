// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_planner.cc.

//! The order in which the tables of a join are read, and by which key each of them: the cheapest that a search with pruning finds.

mod semijoin;

pub(crate) use semijoin::tmptable_costs;

use crate::AccessPathKind;
use crate::filtering_effect::{COND_FILTER_ALLPASS, Filtering};
use crate::opt_costmodel::{TableCosts, row_evaluate_cost};
use crate::opt_explain::get_fields_used;
use crate::optimizer_switch::*;
use crate::sql_opt_exec_shared::*;
use crate::sql_optimizer::Optimizer;
use handler::*;
use item::{ItemKind, TableId, TableMap, Walk};
use parser::OptHints;
use session::Reported;
use session::query_options::*;

/// `MATCHING_ROWS_IN_OTHER_TABLE`
const MATCHING_ROWS_IN_OTHER_TABLE: u64 = 10;

/// `Optimize_table_order`
pub(crate) struct TableOrder<'o, 'r, 'a> {
    o: &'o mut Optimizer<'r, 'a>,
    search_depth: u32,
    prune_level: u64,
    cur_embedding_map: u64,
    excluded_tables: TableMap,
    found_plan: bool,
    /// `emb_sjm_nest`: only the tables of this semijoin are ordered, to be put into a table.
    sjm_nest: Option<TableId>,
    has_sj: bool,
    /// `test_all_ref_keys`: what each key costs is noted, also of those that cannot be the best.
    test_all_ref_keys: bool,
}

#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum IdxType {
    ClusteredPk,
    Unique,
    NotUnique,
    Fulltext,
}

fn almost_equal(left: f64, right: f64) -> bool {
    const BOUNDARY: f64 = 0.1;
    left >= right * (1.0 - BOUNDARY) && left <= right * (1.0 + BOUNDARY)
}

impl<'o, 'r, 'a> TableOrder<'o, 'r, 'a> {
    pub(crate) fn new(o: &'o mut Optimizer<'r, 'a>, sjm_nest: Option<TableId>) -> Self {
        let tables = (o.j.tables - o.j.const_tables) as u32;
        let v = &o.r.thd.variables;
        // `determine_search_depth`
        let search_depth = match v.optimizer_search_depth as u32 {
            0 if tables <= 7 => tables + 1,
            0 => 7,
            depth => depth,
        };
        TableOrder {
            search_depth,
            prune_level: v.optimizer_prune_level,
            cur_embedding_map: 0,
            excluded_tables: sjm_nest.map_or(0, |n| o.j.all_table_map & !o.r.lex[n].sj_inner_tables)
                | if o.j.allow_outer_refs {
                    0
                } else {
                    item::OUTER_REF_TABLE_BIT
                },
            found_plan: false,
            has_sj: sjm_nest.is_none() && !o.r.lex[o.block].sj_nests.is_empty(),
            sjm_nest,
            test_all_ref_keys: false,
            o,
        }
    }

    /// `choose_table_order`
    pub(crate) fn choose_table_order(&mut self) -> Result<(), Reported> {
        let first = self.o.j.const_tables;
        for p in &mut self.o.j.positions[..first] {
            (p.prefix_cost, p.prefix_rowcount) = (0.0, 1.0);
        }
        if first == self.o.j.tables {
            self.o.j.best_positions = self.o.j.positions.clone();
            (self.o.j.best_read, self.o.j.best_rowcount) = (1.0, 1);
            return Ok(());
        }
        self.o.reset_nj_counters();
        let straight = self.o.r.lex[self.o.block].active_options & SELECT_STRAIGHT_JOIN != 0;
        self.sort_tables(straight);
        if self.o.r.thd.optimizer_switch(OPTIMIZER_SWITCH_COND_FANOUT_FILTER) {
            self.o.fill_cond_sets();
        }
        if let Some(nest) = self.sjm_nest {
            return self.greedy_search(self.o.r.lex[nest].sj_inner_tables);
        }
        let tables = self.o.j.all_table_map & !self.o.j.const_table_map;
        if straight {
            self.optimize_straight_join(tables);
            return Ok(());
        }
        self.greedy_search(tables)?;
        self.fix_semijoin_strategies();
        Ok(())
    }

    /// `merge_sort` with `Join_tab_compare_default` or `Join_tab_compare_straight`: no table before one it depends on, the small ones first.
    fn sort_tables(&mut self, straight: bool) {
        let in_nest = |t: usize| self.sjm_nest.is_some() && self.o.j.tabs[t].emb_sj_nest == self.sjm_nest;
        let before = |a: usize, b: usize| {
            // `Join_tab_compare_embedded_first`
            if in_nest(a) != in_nest(b) {
                return in_nest(a);
            }
            let (x, y) = (&self.o.j.tabs[a], &self.o.j.tabs[b]);
            let (map_x, map_y) = (self.o.map_of(a), self.o.map_of(b));
            if x.dependent & map_y != 0 || y.dependent & map_x != 0 {
                return x.dependent & map_y == 0;
            }
            if !straight {
                let (by_y, by_x) = (x.key_dependent & map_y != 0, y.key_dependent & map_x != 0);
                if by_y != by_x {
                    return by_x;
                }
                if x.found_records != y.found_records {
                    return x.found_records < y.found_records;
                }
            }
            a < b
        };
        // The order is no total one, so the way of sorting matters: `insert_into_sorted`, `merge_sort` of sql/merge_sort.h.
        fn merge_sort(list: &mut [usize], before: &dyn Fn(usize, usize) -> bool) {
            if list.len() <= 5 {
                for i in 1..list.len() {
                    let mut k = i;
                    while k > 0 && before(list[k], list[k - 1]) {
                        list.swap(k, k - 1);
                        k -= 1;
                    }
                }
                return;
            }
            let half = list.len() / 2;
            let (left, right) = list.split_at_mut(half);
            merge_sort(left, before);
            merge_sort(right, before);
            let (left, right) = (left.to_vec(), right.to_vec());
            let (mut l, mut r) = (left.iter().peekable(), right.iter().peekable());
            for place in list {
                let take_right = match (l.peek(), r.peek()) {
                    (Some(&&a), Some(&&b)) => before(b, a),
                    (a, _) => a.is_none(),
                };
                *place = *if take_right { r.next() } else { l.next() }.unwrap();
            }
        }
        let first = self.o.j.const_tables;
        let mut order = self.o.j.best_ref[first..].to_vec();
        merge_sort(&mut order, &before);
        self.o.j.best_ref.truncate(first);
        self.o.j.best_ref.extend(order);
    }

    fn set_prefix_join_cost(&mut self, idx: usize) {
        let before = idx.checked_sub(1).map(|i| &self.o.j.positions[i]);
        let (rows, cost) = before.map_or((1.0, 0.0), |p| (p.prefix_rowcount, p.prefix_cost));
        let p = &mut self.o.j.positions[idx];
        p.prefix_rowcount = rows * p.rows_fetched;
        p.prefix_cost = cost + p.read_cost + row_evaluate_cost(p.prefix_rowcount);
        p.prefix_rowcount *= f64::from(p.filter_effect);
    }

    fn sort_adds(&self, idx: usize) -> f64 {
        let first = self.o.j.positions[self.o.j.const_tables].tab;
        match self.o.j.sort_by_table {
            Some(table) if table != self.o.j.tabs[first].table() => self.o.j.positions[idx].prefix_rowcount,
            _ => 0.0,
        }
    }

    fn optimize_straight_join(&mut self, mut tables: TableMap) {
        let mut rowcount = 1.0;
        for idx in self.o.j.const_tables..self.o.j.tables {
            let tab = self.o.j.best_ref[idx];
            self.best_access_path(tab, tables, idx, rowcount);
            self.set_prefix_join_cost(idx);
            rowcount = self.o.j.positions[idx].prefix_rowcount;
            tables &= !self.o.map_of(tab);
        }
        let last = self.o.j.tables - 1;
        let cost = self.o.j.positions[last].prefix_cost + self.sort_adds(last);
        self.o.j.best_positions = self.o.j.positions.clone();
        (self.o.j.best_read, self.o.j.best_rowcount) = (cost - 0.001, rowcount as u64);
    }

    /// `greedy_search`: the best plan of `search_depth` tables decides on the next table, until so few are left that all are looked at.
    fn greedy_search(&mut self, mut remaining: TableMap) -> Result<(), Reported> {
        let mut idx = self.o.j.const_tables;
        let mut size_remain = remaining.count_ones();
        loop {
            (self.o.j.best_read, self.o.j.best_rowcount) = (f64::MAX, HA_POS_ERROR);
            self.found_plan = false;
            self.best_extension_by_limited_search(remaining, idx, self.search_depth)?;
            if self.o.j.best_read >= f64::MAX {
                let what = "Optimizer failed to find a plan to execute the query.";
                return Err(self.o.r.thd.my_error(errors::ER_INTERNAL_ERROR, &[what.into()]));
            }
            if size_remain <= self.search_depth {
                return Ok(());
            }
            let best = self.o.j.best_positions[idx].clone();
            let tab = best.tab;
            self.o.j.positions[idx] = best;
            self.check_interleaving_with_nj(tab);
            let at = self.o.j.best_ref.iter().position(|&t| t == tab).unwrap();
            self.o.j.best_ref[idx..=at].rotate_right(1);
            remaining &= !self.o.map_of(tab);
            size_remain -= 1;
            idx += 1;
        }
    }

    /// `consider_plan`: takes the plan if it is the cheapest so far.
    fn consider_plan(&mut self, idx: usize) {
        let sort_cost = self.sort_adds(idx);
        let cost = self.o.j.positions[idx].prefix_cost + sort_cost;
        let cheaper = cost < self.o.j.best_read;
        let allowed = !self.has_sj || self.uses_allowed_strategies(idx);
        if if self.found_plan {
            allowed && cheaper
        } else {
            allowed || cheaper
        } {
            let n = idx + 1;
            self.o.j.best_positions[..n].clone_from_slice(&self.o.j.positions[..n]);
            // `Window::compute_cost`
            let windows = &self.o.r.lex[self.o.block].windows;
            let sorts = |w: &&u32| !self.o.r.lex.windows[**w as usize].sorting_order.is_empty();
            let windowing_cost = windows.iter().filter(sorts).count() as f64 * self.o.j.positions[idx].prefix_rowcount;
            self.o.j.best_read = cost + windowing_cost - 0.001;
            self.o.j.best_rowcount = self.o.j.positions[idx].prefix_rowcount as u64;
            self.o.j.windowing_cost = windowing_cost;
            self.o.j.sort_cost = sort_cost;
            self.found_plan = allowed;
        }
    }

    /// `best_extension_by_limited_search`
    fn best_extension_by_limited_search(
        &mut self,
        remaining: TableMap,
        idx: usize,
        depth: u32,
    ) -> Result<(), Reported> {
        self.o.r.thd.check_killed()?;
        let (mut best_rowcount, mut best_cost) = (f64::MAX, f64::MAX);
        let mut eq_ref_extended = 0;
        let saved = self.o.j.best_ref[idx..].to_vec();
        for at in idx..self.o.j.tables {
            let tab = self.o.j.best_ref[at];
            let bit = self.o.map_of(tab);
            self.o.j.best_ref.swap(idx, at);
            if remaining & bit == 0
                || eq_ref_extended & bit != 0
                || remaining & self.o.j.tabs[tab].dependent != 0
                || idx > 0 && self.check_interleaving_with_nj(tab)
            {
                continue;
            }
            let prefix = if idx > 0 {
                self.o.j.positions[idx - 1].prefix_rowcount
            } else {
                1.0
            };
            self.best_access_path(tab, remaining, idx, prefix);
            self.set_prefix_join_cost(idx);
            if self.has_sj {
                self.advance_sj_state(remaining, tab, idx);
            }
            let p = &self.o.j.positions[idx];
            let (cost, rowcount, fetched, by_key) = (p.prefix_cost, p.prefix_rowcount, p.rows_fetched, p.key.is_some());
            if cost >= self.o.j.best_read && self.found_plan {
                self.backout_nj_state(tab);
                continue;
            }
            if self.prune_level == 1 {
                let sorted = idx == self.o.j.const_tables && Some(self.o.j.tabs[tab].table()) == self.o.j.sort_by_table;
                if best_rowcount > rowcount || best_cost > cost || sorted {
                    let waits = self.o.j.tabs[tab].key_dependent & remaining != 0;
                    if best_rowcount >= rowcount && best_cost >= cost && (!waits || fetched < 2.0) {
                        (best_rowcount, best_cost) = (rowcount, cost);
                    }
                } else if self.found_plan {
                    self.backout_nj_state(tab);
                    continue;
                }
            }
            let after = remaining & !bit;
            if depth > 1 && after != 0 {
                if self.prune_level == 1 && by_key && fetched <= 1.0 {
                    // Tables joined by a unique key: their order among each other makes no difference.
                    if eq_ref_extended == 0 {
                        eq_ref_extended = bit | self.eq_ref_extension_by_limited_search(after, idx + 1, depth - 1)?;
                        self.backout_nj_state(tab);
                        if eq_ref_extended == remaining {
                            break;
                        }
                    } else {
                        self.backout_nj_state(tab);
                    }
                    continue;
                }
                self.best_extension_by_limited_search(after, idx + 1, depth - 1)?;
            } else {
                self.consider_plan(idx);
            }
            self.backout_nj_state(tab);
        }
        self.o.j.best_ref[idx..].copy_from_slice(&saved);
        Ok(())
    }

    /// `eq_ref_extension_by_limited_search`
    fn eq_ref_extension_by_limited_search(
        &mut self,
        remaining: TableMap,
        idx: usize,
        depth: u32,
    ) -> Result<TableMap, Reported> {
        if remaining == 0 {
            return Ok(0);
        }
        let saved = self.o.j.best_ref[idx..].to_vec();
        for at in idx..self.o.j.tables {
            let tab = self.o.j.best_ref[at];
            let bit = self.o.map_of(tab);
            self.o.j.best_ref.swap(idx, at);
            let t = &self.o.j.tabs[tab];
            if t.keyuse.is_none()
                || remaining & bit == 0
                || remaining & t.dependent != 0
                || !remaining & t.key_dependent == 0
                || idx > 0 && self.check_interleaving_with_nj(tab)
            {
                continue;
            }
            self.best_access_path(tab, remaining, idx, self.o.j.positions[idx - 1].prefix_rowcount);
            let (before, p) = (&self.o.j.positions[idx - 1], &self.o.j.positions[idx]);
            if p.key.is_some()
                && almost_equal(p.read_cost, before.read_cost)
                && almost_equal(p.rows_fetched, before.rows_fetched)
            {
                self.set_prefix_join_cost(idx);
                if self.has_sj {
                    self.advance_sj_state(remaining, tab, idx);
                }
                if self.o.j.positions[idx].prefix_cost >= self.o.j.best_read {
                    self.backout_nj_state(tab);
                    continue;
                }
                let mut extension = bit;
                let after = remaining & !bit;
                if depth > 1 && after != 0 {
                    extension |= self.eq_ref_extension_by_limited_search(after, idx + 1, depth - 1)?;
                } else {
                    self.consider_plan(idx);
                }
                self.backout_nj_state(tab);
                self.o.j.best_ref[idx..].copy_from_slice(&saved);
                return Ok(extension);
            }
            self.backout_nj_state(tab);
        }
        self.o.j.best_ref[idx..].copy_from_slice(&saved);
        self.best_extension_by_limited_search(remaining, idx, depth)?;
        Ok(0)
    }

    /// `check_interleaving_with_nj`: `true` if another nest of an outer join has to be complete first; otherwise the table is counted in its own.
    fn check_interleaving_with_nj(&mut self, tab: usize) -> bool {
        if self.cur_embedding_map & !self.o.j.tabs[tab].embedding_map != 0 {
            return true;
        }
        for nest in self.nests_around(tab) {
            if self.o.r.lex[nest].join_cond.is_none() {
                continue;
            }
            let n = self.o.r.lex[nest].nested_join.as_mut().unwrap();
            n.nj_counter = n.nj_counter.wrapping_add(1);
            self.cur_embedding_map |= n.nj_map;
            if n.nj_total != n.nj_counter {
                break;
            }
            self.cur_embedding_map &= !n.nj_map;
        }
        false
    }

    /// The nests that are being ordered around a table, from the inside out.
    fn nests_around(&self, tab: usize) -> Vec<TableId> {
        let all = self.o.embeddings(self.o.j.tabs[tab].table()).into_iter();
        all.take_while(|&n| Some(n) != self.sjm_nest).collect()
    }

    fn backout_nj_state(&mut self, tab: usize) {
        for nest in self.nests_around(tab) {
            if self.o.r.lex[nest].join_cond.is_none() {
                continue;
            }
            let n = self.o.r.lex[nest].nested_join.as_mut().unwrap();
            self.cur_embedding_map |= n.nj_map;
            let was_complete = n.nj_counter == n.nj_total;
            // The first table of a plan was not counted.
            n.nj_counter = n.nj_counter.wrapping_sub(1);
            if n.nj_counter == 0 {
                self.cur_embedding_map &= !n.nj_map;
            }
            if !was_complete {
                break;
            }
        }
    }

    /// `prev_record_reads`: how many different values the tables before give the key.
    fn prev_record_reads(&self, idx: usize, mut found_ref: TableMap) -> f64 {
        let mut found = 1.0;
        for p in self.o.j.positions[..idx].iter().rev() {
            let fanout = p.rows_fetched * f64::from(p.filter_effect);
            if self.o.map_of(p.tab) & found_ref != 0 {
                found_ref |= p.ref_depend_map;
                if p.rows_fetched > f64::EPSILON {
                    found *= fanout;
                }
            } else if fanout < 1.0 {
                found *= fanout;
            }
        }
        found
    }

    /// `find_cost_for_ref`
    fn find_cost_for_ref(&self, table: TableId, key: u32, rows: f64, worst_seeks: f64) -> f64 {
        let rows = rows.min(self.o.r.thd.variables.max_seeks_for_key as f64);
        let open = &self.o.r.tables[table];
        if self.o.r.lex[table].covering_keys >> key & 1 != 0 {
            return open.index_scan_cost(key, rows);
        }
        if key == open.share.primary_key && open.file.primary_key_is_clustered() {
            return open.read_cost(key, 1.0, rows);
        }
        open.page_read_cost(rows).min(worst_seeks)
    }

    /// `find_best_ref`: the cheapest key that the tables read before give values for. Gives its first use and the tables it depends on.
    fn find_best_ref(
        &mut self,
        tab: usize,
        remaining: TableMap,
        idx: usize,
        prefix_rowcount: f64,
        found_condition: &mut bool,
    ) -> Option<(usize, TableMap)> {
        let first = self.o.j.tabs[tab].keyuse?;
        let table = self.o.j.tabs[tab].table();
        let records = self.o.j.tabs[tab].records;
        let worst_seeks = self.o.j.tabs[tab].worst_seeks;
        let share = self.o.r.tables[table].share.clone();
        let mut best: Option<(usize, TableMap)> = None;
        let (mut best_cost, mut best_type) = (f64::MAX, IdxType::NotUnique);
        let mut distinct_keys_est = records / MATCHING_ROWS_IN_OTHER_TABLE;
        let uses: Vec<usize> = self.o.uses_of(first).collect();
        let by_key = uses.chunk_by(|&a, &b| self.o.j.keyuses[a].key == self.o.j.keyuses[b].key);
        for uses in by_key.map(<[_]>::to_vec).collect::<Vec<_>>() {
            let start = uses[0];
            let key = self.o.j.keyuses[start].key;
            self.o.j.keyuses[start].bound_keyparts = 0;
            let info = &share.keys[key as usize];
            let open = &self.o.r.tables[table];
            let (mut found_part, mut null_rejecting_part, mut ref_or_null_part): (KeyPartMap, KeyPartMap, KeyPartMap) =
                (0, 0, 0);
            let mut const_part: KeyPartMap = 0;
            let mut table_deps = 0;
            for part in uses.chunk_by(|&a, &b| self.o.j.keyuses[a].keypart == self.o.j.keyuses[b].keypart) {
                let mut part_deps = 0;
                let mut best_prefix = f64::MAX;
                for &i in part {
                    let u = &self.o.j.keyuses[i];
                    let or_null = u.optimize & KEY_OPTIMIZE_REF_OR_NULL != 0;
                    if (self.excluded_tables | remaining) & u.used_tables != 0 || ref_or_null_part != 0 && or_null {
                        continue;
                    }
                    let bit = u.keypart_map();
                    let item = &self.o.r.items[u.val];
                    if u.used_tables & !self.o.j.const_table_map == 0
                        && !u.null_rejecting
                        && matches!(item.kind, ItemKind::Null)
                        && open.file.index_flags(&share, key, 0, false) & HA_TABLE_SCAN_ON_NULL != 0
                    {
                        continue;
                    }
                    if u.used_tables & !self.o.j.const_table_map == 0 {
                        const_part |= bit;
                    }
                    found_part |= bit;
                    if let Some(part) = info.key_part.get(u.keypart as usize) {
                        let column = &share.fields[part.field_index as usize];
                        if u.null_rejecting || !item.base.nullable || !(column.is_nullable() || open.nullable) {
                            null_rejecting_part |= bit;
                        }
                    }
                    let distinct = self.prev_record_reads(idx, table_deps | u.used_tables);
                    if distinct < best_prefix {
                        part_deps = u.used_tables & !self.o.j.const_table_map;
                        best_prefix = distinct;
                    }
                    distinct_keys_est = distinct_keys_est.min(u.ref_table_rows);
                    if or_null {
                        ref_or_null_part |= bit;
                    }
                }
                table_deps |= part_deps;
            }
            if distinct_keys_est < MATCHING_ROWS_IN_OTHER_TABLE {
                distinct_keys_est = MATCHING_ROWS_IN_OTHER_TABLE;
                if records > 0 {
                    distinct_keys_est = distinct_keys_est.min(records);
                }
            }
            *found_condition |= found_part != 0;
            let all_parts = make_prev_keypart_map(info.key_part.len() as u32);
            let all_covered = found_part == all_parts;
            let all_not_null = ref_or_null_part == 0 && null_rejecting_part == all_parts;
            let unique = info.flags & HA_NOSAME != 0;
            let never_null = info.flags & HA_NULL_PART_KEY == 0 || all_not_null;
            let is_fulltext = self.o.j.keyuses[start].keypart == FT_KEYPART;
            let mut idx_type = if is_fulltext {
                IdxType::Fulltext
            } else {
                IdxType::NotUnique
            };
            if all_covered && unique {
                if key == share.primary_key && open.file.primary_key_is_clustered() {
                    idx_type = IdxType::ClusteredPk;
                } else if never_null {
                    idx_type = IdxType::Unique;
                }
            }
            let is_worse = match is_fulltext {
                true => best_type < IdxType::NotUnique,
                false => idx_type > best_type && !self.test_all_ref_keys,
            };
            if is_worse {
                continue;
            }
            let (fanout, cost): (f64, f64);
            if is_fulltext {
                cost = self.prev_record_reads(idx, table_deps) * open.page_read_cost(1.0);
                fanout = 1.0;
            } else if all_covered && ref_or_null_part == 0 {
                if unique && never_null {
                    cost = self.prev_record_reads(idx, table_deps) * open.page_read_cost(1.0);
                    fanout = 1.0;
                } else {
                    let quick = &self.o.j.tabs[tab].quick;
                    fanout = if table_deps == 0 && quick.has(key) {
                        quick.rows[key as usize] as f64
                    } else if table_deps == 0 {
                        records as f64 / distinct_keys_est as f64
                    } else if open.has_records_per_key(key, info.key_part.len() - 1) {
                        open.records_per_key(key, info.key_part.len() - 1)
                    } else {
                        let longest = f64::from(share.max_key_length);
                        let guess = records as f64 / distinct_keys_est as f64
                            * (1.0 + (longest - f64::from(info.key_length)) / longest);
                        guess.max(2.0)
                    };
                    let mut fanout = fanout;
                    if table_deps != 0 && quick.has(key) {
                        let parts = make_prev_keypart_map(quick.key_parts[key as usize]);
                        let rows = quick.rows[key as usize] as f64;
                        if const_part & parts == parts && quick.n_ranges[key as usize] == 1 {
                            fanout = fanout.min(rows);
                        }
                    }
                    cost = prefix_rowcount * self.find_cost_for_ref(table, key, fanout, worst_seeks);
                }
            } else if found_part & 1 != 0
                && (open.file.index_flags(&share, key, 0, false) & HA_ONLY_WHOLE_INDEX == 0 || all_covered)
            {
                let used_parts = found_part.trailing_ones() as usize;
                let user_parts = usize::from(info.user_defined_key_parts);
                let quick = &self.o.j.tabs[tab].quick;
                let of_quick = quick.has(key).then(|| {
                    let k = key as usize;
                    (quick.rows[k] as f64, quick.key_parts[k] as usize, quick.n_ranges[k])
                });
                let or_null = u32::from(ref_or_null_part != 0);
                let same_range = of_quick.filter(|q| table_deps == 0 && q.1 == used_parts && q.2 == 1 + or_null);
                let mut rows = if let Some((rows, ..)) = same_range {
                    rows
                } else if open.has_records_per_key(key, used_parts - 1) {
                    if table_deps == 0 && of_quick.is_some_and(|q| q.1 > used_parts) {
                        // The range uses more parts of the key.
                        continue;
                    }
                    open.records_per_key(key, used_parts - 1)
                } else {
                    let rec_per_key = if open.has_records_per_key(key, user_parts - 1) {
                        open.records_per_key(key, user_parts - 1) as f32
                    } else {
                        records as f32 / distinct_keys_est as f32 + 1.0
                    };
                    let rec_per_key = f64::from(rec_per_key);
                    let n = records as f64;
                    let guess = if records == 0 {
                        0.0
                    } else if rec_per_key / n >= 0.01 {
                        rec_per_key
                    } else {
                        let a = n * 0.01;
                        let guess = if user_parts > 1 {
                            (used_parts as f64 * (rec_per_key - a) + a * user_parts as f64 - rec_per_key)
                                / (user_parts - 1) as f64
                        } else {
                            a
                        };
                        guess.max(1.0)
                    };
                    guess.trunc()
                };
                if ref_or_null_part != 0 && same_range.is_none() {
                    rows *= 2.0;
                }
                if let Some((of_range, parts, n_ranges)) = of_quick.filter(|_| same_range.is_none())
                    && parts <= used_parts
                    && const_part >> parts & 1 != 0
                    && n_ranges == 1 + u32::from(ref_or_null_part & const_part != 0)
                {
                    rows = rows.min(of_range);
                }
                fanout = rows;
                cost = prefix_rowcount * self.find_cost_for_ref(table, key, fanout, worst_seeks);
            } else {
                continue;
            }
            let u = &mut self.o.j.keyuses[start];
            (u.bound_keyparts, u.fanout, u.read_cost) = (found_part, fanout, cost);
            let ref_cost = cost + prefix_rowcount * row_evaluate_cost(fanout);
            let both_many = best_type >= IdxType::NotUnique && idx_type >= IdxType::NotUnique;
            let is_new = if both_many || best_type == idx_type {
                ref_cost < best_cost
            } else {
                best_type > idx_type
            };
            if is_new || best.is_none() && ref_cost < best_cost {
                best = Some((start, table_deps));
                (best_cost, best_type) = (ref_cost, idx_type);
            }
            if best_type == IdxType::ClusteredPk && !self.test_all_ref_keys {
                break;
            }
        }
        best
    }

    /// `cache_record_length`: bytes of a row in the join buffer.
    fn cache_record_length(&mut self, idx: usize) -> u32 {
        let mut length = 0u32;
        for i in self.o.j.const_tables..idx {
            let tab = self.o.j.best_ref[i];
            if self.o.j.tabs[tab].used_fieldlength == 0 {
                let table = &self.o.r.tables[self.o.j.tabs[tab].table()];
                self.o.j.tabs[tab].used_fieldlength = calc_used_field_length(table);
            }
            // Wraps as MySQL's does: that of a blob can be almost 4 GiB.
            length = length.wrapping_add(self.o.j.tabs[tab].used_fieldlength);
        }
        length
    }

    /// `calculate_scan_cost`: gives the cost and the rows that conditions on the table alone leave.
    fn calculate_scan_cost(
        &mut self,
        tab: usize,
        idx: usize,
        prefix_rowcount: f64,
        found_condition: bool,
        disable_jbuf: bool,
        has_ref: bool,
    ) -> (f64, f64) {
        let (found, records) = (
            self.o.j.tabs[tab].found_records as f64,
            self.o.j.tabs[tab].records as f64,
        );
        let quick_rows = self.o.j.tabs[tab].quick.condition_rows;
        let rows = if self.o.r.thd.optimizer_switch(OPTIMIZER_SWITCH_COND_FANOUT_FILTER) {
            found * f64::from(self.o.calculate_condition_filter(tab, None, 0, found, !disable_jbuf))
        } else if self.o.j.tabs[tab].range_scan.is_some() && quick_rows as f64 != found {
            quick_rows as f64
        } else if found_condition {
            found * 0.75
        } else {
            found
        };
        if let Some(range) = &self.o.j.tabs[tab].range_scan {
            return (prefix_rowcount * (range.cost + row_evaluate_cost(found - rows)), rows);
        }
        let stats_records = self.o.j.tabs[tab].stats_records;
        let table = self.o.j.tabs[tab].table();
        let scan = match self.o.r.lex[table].force_index && !has_ref {
            // By an index that is not known yet
            true => self.o.r.tables[table].read_cost(u32::MAX, 1.0, records),
            false => self.o.r.tables[table].scan_cost_with(stats_records),
        };
        let once = scan + row_evaluate_cost(records - rows);
        let times = if disable_jbuf {
            prefix_rowcount
        } else {
            let size = self.o.r.thd.variables.join_buffer_size as f64;
            1.0 + f64::from(self.cache_record_length(idx)) * prefix_rowcount / size
        };
        (times * once, rows)
    }

    /// `lateral_derived_cost`: to fill the derived table anew for each row of the last table it depends on, for one read of it
    fn lateral_derived_cost(&self, table: TableId, idx: usize, prefix_rowcount: f64) -> f64 {
        let Some(derived) = self.o.r.lex[table].derived else {
            return 0.0;
        };
        let inner = &self.o.r.lex[derived];
        let depends = |p: &&Position| self.o.map_of(p.tab) & inner.m_lateral_deps != 0;
        let before = &self.o.j.positions[self.o.j.const_tables..idx];
        let Some(last) = before.iter().rfind(depends).filter(|_| prefix_rowcount != 0.0) else {
            return 0.0;
        };
        let rows = inner.estimated_rowcount as f64;
        let bytes = f64::from(self.o.r.tables[table].share.reclength) * rows;
        let (_, write) = tmptable_costs(bytes, self.o.r.thd.variables.max_heap_table_size);
        last.prefix_rowcount * (inner.estimated_cost + rows * write) / prefix_rowcount
    }

    /// `best_access_path`: fills `positions[idx]` with the cheapest way to read a table after those before it.
    fn best_access_path(&mut self, tab: usize, remaining: TableMap, idx: usize, prefix_rowcount: f64) {
        self.o.j.positions[idx] = self.access_path_at(tab, remaining, idx, prefix_rowcount, false);
    }

    /// The same, for a place that is looked at again.
    fn access_path_at(
        &mut self,
        tab: usize,
        remaining: TableMap,
        idx: usize,
        prefix_rowcount: f64,
        disable_jbuf: bool,
    ) -> Position {
        let table = self.o.j.tabs[tab].table();
        let disable_jbuf = disable_jbuf
            || idx == self.o.j.const_tables
            || !self
                .o
                .r
                .lex
                .hint_table_state(self.o.r.thd, table, OptHints::Bnl, OPTIMIZER_SWITCH_BNL)
            || self.o.has_lateral();
        let mut found_condition = false;
        let no_index = self.o.r.tables[table].state.cached_table_flags & HA_NO_INDEX_ACCESS != 0;
        let mut best = None;
        // `find_best_ref`: a hint wants the range.
        let is_forced = self.o.j.tabs[tab]
            .range_scan
            .as_ref()
            .is_some_and(|r| r.is_forced_by_hint());
        if !no_index && !is_forced {
            best = self.find_best_ref(tab, remaining, idx, prefix_rowcount, &mut found_condition);
        }
        let (mut rows_fetched, mut read_cost) = (f64::MAX, f64::MAX);
        if let Some((start, _)) = best {
            let u = &self.o.j.keyuses[start];
            (rows_fetched, read_cost) = (u.fanout, u.read_cost);
        }
        let (found, scan_time) = (self.o.j.tabs[tab].found_records, self.o.j.tabs[tab].read_time);
        let scan_on_index = self.o.r.tables[table].state.cached_table_flags & HA_TABLE_SCAN_ON_INDEX != 0;
        let covering = self.o.r.lex[table].covering_keys != 0;
        let read_before = !remaining & !self.excluded_tables;
        let mut filter_effect = COND_FILTER_ALLPASS;
        let mut uses_jbuf = false;
        let t = &self.o.j.tabs[tab];
        // The range is on the same key as the reference, and has no more parts of it.
        let same_key = best.zip(t.index_range()).is_some_and(|((start, _), range)| {
            let u = &self.o.j.keyuses[start];
            let info = &self.o.r.tables[table].share.keys[u.key as usize];
            let all = u.bound_keyparts == make_prev_keypart_map(info.key_part.len() as u32);
            let used = if all {
                u32::MAX
            } else {
                u.bound_keyparts.trailing_ones()
            };
            range.index == u.key && used >= t.quick.key_parts[u.key as usize]
        });
        let is_dearer_or_none = match &t.range_scan {
            Some(range) => matches!(range.kind, AccessPathKind::RowIdIntersection(_)) && read_cost < range.cost,
            None => true,
        };
        let on_index = scan_on_index && covering && best.is_some() && is_dearer_or_none;
        let forced = self.o.r.lex[table].force_index && best.is_some() && t.range_scan.is_none();
        let ref_is_better = rows_fetched < found as f64 && read_cost <= scan_time || same_key || on_index || forced;
        if !ref_is_better {
            let (scan_cost, rows) =
                self.calculate_scan_cost(tab, idx, prefix_rowcount, found_condition, disable_jbuf, best.is_some());
            let total = scan_cost + row_evaluate_cost(prefix_rowcount * rows);
            if best.is_none() || total < read_cost + row_evaluate_cost(prefix_rowcount * rows_fetched) {
                (read_cost, rows_fetched) = (scan_cost, rows);
                if found > 0 {
                    let filter = self
                        .o
                        .calculate_condition_filter(tab, None, read_before, found as f64, false);
                    filter_effect = (f64::from(found as f32 * filter) / rows).min(1.0) as f32;
                }
                best = None;
                uses_jbuf = !disable_jbuf;
            }
        }
        if rows_fetched == 0.0 && self.o.r.lex[self.o.block].outer_join & self.o.map_of(tab) != 0 {
            rows_fetched = 1.0;
        }
        if let Some((start, _)) = best {
            filter_effect = self
                .o
                .calculate_condition_filter(tab, Some(start), read_before, rows_fetched, false);
        }
        read_cost += self.lateral_derived_cost(table, idx, prefix_rowcount);
        let position = Position {
            tab,
            rows_fetched,
            read_cost,
            filter_effect,
            key: best.map(|b| b.0),
            ref_depend_map: best.map_or(0, |b| b.1),
            use_join_buffer: uses_jbuf,
            ..Default::default()
        };
        let limit = self.o.r.lex[self.o.expression].select_limit_cnt as f64;
        if best.is_none()
            && idx == self.o.j.const_tables
            && Some(table) == self.o.j.sort_by_table
            && limit >= rows_fetched
        {
            // `(TABLE *)1`: the rows have to be sorted whatever the plan.
            self.o.j.sort_by_table = Some(TableId(u32::MAX));
        }
        position
    }
}

impl Optimizer<'_, '_> {
    /// `add_field_to_cond_set_processor`: the columns that WHERE says something about.
    fn fill_cond_sets(&mut self) {
        let mut fields = Vec::new();
        if let Some(cond) = self.j.where_cond {
            self.r.items.walk(cond, Walk::Postfix, &mut |items, id| {
                if let ItemKind::Field(f) = &items[id].kind {
                    fields.push((f.table, f.field_index));
                }
                false
            });
            // A multiple equality's constant is no child of it.
        }
        for tab in &mut self.j.tabs {
            let n = self.r.tables[tab.table()].share.fields.len() as u32;
            tab.cond_set = Bitmap::new(n);
            for &(table, field) in &fields {
                if table == tab.table {
                    tab.cond_set.set(field.into());
                }
            }
        }
    }

    /// `calculate_condition_filter`: which share of the rows that the access method gives WHERE lets through.
    pub(crate) fn calculate_condition_filter(
        &self,
        tab: usize,
        keyuse: Option<usize>,
        used_tables: TableMap,
        fanout: f64,
        is_join_buffering: bool,
    ) -> f32 {
        let t = &self.j.tabs[tab];
        let (table, map) = (t.table(), self.map_of(tab));
        let remaining = !used_tables & !map & self.j.all_table_map;
        let expression = &self.r.lex[self.expression];
        let ordered = !self.j.order.is_empty() || !self.j.group_list.is_empty();
        let matters = is_join_buffering
            || remaining != 0
            || expression.outer_query_block.is_some()
            || !self.r.lex[self.block].sj_nests.is_empty()
            || ordered && expression.select_limit_cnt != HA_POS_ERROR
            || self.r.lex.is_explain
            || self.r.thd.variables.option_bits & OPTION_BIG_SELECTS == 0;
        if !self.r.thd.optimizer_switch(OPTIMIZER_SWITCH_COND_FANOUT_FILTER)
            || !matters
            || fanout < 1.0
            || t.found_records < 1
            || t.records < 1
            || t.cond_set.is_empty()
        {
            return COND_FILTER_ALLPASS;
        }
        let share = &self.r.tables[table].share;
        let mut known = Bitmap::new(share.fields.len() as u32);
        if let Some(first) = keyuse {
            let (key, bound) = (self.j.keyuses[first].key, self.j.keyuses[first].bound_keyparts);
            if self.j.keyuses[first].keypart == FT_KEYPART {
                // All of its columns are searched.
                let parts = &share.keys[key as usize].key_part;
                parts.iter().for_each(|p| known.set(p.field_index.into()));
            }
            for i in self.uses_of(first) {
                let u = &self.j.keyuses[i];
                if u.keypart == FT_KEYPART || u.key != key || bound >> u.keypart & 1 == 0 {
                    break;
                }
                let part = &share.keys[key as usize].key_part[u.keypart as usize];
                known.set(part.field_index.into());
            }
        } else if let Some(range) = &t.range_scan {
            get_fields_used(range, &self.r.tables[table], &mut known);
        }
        if t.cond_set.is_subset(&known) {
            return COND_FILTER_ALLPASS;
        }
        let records = t.records as f64;
        let mut filter = COND_FILTER_ALLPASS;
        // Ranges on columns of their own: how many rows they leave is known.
        for key in (0..share.keys.len()).filter(|&k| t.quick.has(k as u32)) {
            let parts = &share.keys[key].key_part[..t.quick.key_parts[key] as usize];
            if parts.iter().any(|p| known.is_set(p.field_index.into())) {
                continue;
            }
            parts.iter().for_each(|p| known.set(p.field_index.into()));
            filter *= (t.quick.rows[key] as f32 / records as f32).min(1.0);
        }
        if let Some(cond) = self.j.where_cond {
            let filtering = Filtering {
                items: self.r.items,
                tables: self.r.tables,
                filter_for_table: map,
                read_tables: used_tables,
                fields_to_ignore: &known,
                rows_in_table: records,
            };
            filter *= filtering.of(cond);
        }
        filter = filter.max(1.0 / t.records as f32);
        if f64::from(filter) * fanout < f64::from(0.05_f32) {
            filter = 0.05 / fanout as f32;
        }
        filter
    }
}

/// `calc_used_field_length`
fn calc_used_field_length(table: &Table) -> u32 {
    let (mut length, mut has_null, mut has_blob) = (0, false, false);
    for i in table.read_set.iter() {
        let field = &table.share.fields[i as usize];
        length += field.pack_length();
        has_blob |= field.flags & BLOB_FLAG != 0 || field.is_array();
        has_null |= field.flags & NOT_NULL_FLAG == 0 || matches!(field.kind, FieldKind::Bit { bit_len: 1.., .. });
    }
    if has_null {
        length += table.share.null_fields.div_ceil(8);
    }
    length += u32::from(table.nullable);
    if has_blob {
        let rest = table.share.reclength.wrapping_sub(length);
        // As unsigned numbers do in MySQL: an engine without statistics makes it wrap.
        length = length.wrapping_add(table.file.stats().mean_rec_length.wrapping_sub(rest).max(4));
    }
    length
}
