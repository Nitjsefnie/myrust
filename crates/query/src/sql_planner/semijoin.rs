// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_planner.cc (advance_sj_state, fix_semijoin_strategies and what they call).

//! How the plan keeps the rows of a semijoin's inner tables from giving duplicates, and what each way costs.

use super::TableOrder;
use crate::opt_costmodel::TableCosts;
use crate::opt_costmodel::row_evaluate_cost;
use crate::optimizer_switch::*;
use crate::sql_opt_exec_shared::*;
use crate::sql_optimizer::Conditions;
use handler::HA_PART_KEY_SEG;
use item::{ItemId, ItemKind, TableId, TableMap};

/// `tmptable_create_cost`, `tmptable_readwrite_cost`: of a table for so many bytes, in memory or not.
pub(crate) fn tmptable_costs(bytes: f64, max_heap_table_size: u64) -> (f64, f64) {
    match bytes < max_heap_table_size as f64 {
        true => (1.0, 0.1),
        false => (20.0, 0.5),
    }
}

impl TableOrder<'_, '_, '_> {
    fn nest_of(&self, position: usize) -> Option<TableId> {
        self.o.j.tabs[self.o.j.positions[position].tab].emb_sj_nest
    }

    /// (`sj_inner_tables`, `sj_depends_on`, `sj_enabled_strategies`)
    fn nest_maps(&self, nest: TableId) -> (TableMap, TableMap, u64) {
        let t = &self.o.r.lex[nest];
        let join = t.nested_join.as_ref().expect("it is a nest");
        (t.sj_inner_tables, join.sj_depends_on, join.sj_enabled_strategies)
    }

    /// The cost and the rows before place `first`.
    fn prefix(&self, first: usize) -> (f64, f64) {
        if first == self.o.j.const_tables {
            return (0.0, 1.0);
        }
        let p = &self.o.j.positions[first - 1];
        (p.prefix_cost, p.prefix_rowcount)
    }

    /// Of `consider_plan`: whether a weedout is used only where it is allowed.
    pub(super) fn uses_allowed_strategies(&self, idx: usize) -> bool {
        (self.o.j.const_tables..=idx).all(|i| {
            let p = &self.o.j.positions[i];
            p.sj_strategy != SjStrategy::DupsWeedout
                || (p.first_dupsweedout_table..=i).all(|j| {
                    let nest = self.nest_of(j);
                    nest.is_none_or(|n| self.nest_maps(n).2 & OPTIMIZER_SWITCH_DUPSWEEDOUT != 0)
                })
        })
    }

    /// `advance_sj_state`: `tab` was put at place `idx`; which strategies are possible now, and the cheapest of them.
    pub(super) fn advance_sj_state(&mut self, remaining_incl: TableMap, tab: usize, idx: usize) {
        let nest = self.o.j.tabs[tab].emb_sj_nest;
        let maps = nest.map(|n| self.nest_maps(n));
        let remaining = remaining_incl & !self.o.map_of(tab);
        let first = self.o.j.const_tables;
        let mut pos = self.o.j.positions[idx].clone();
        let (mut best_cost, mut best_rowcount) = (pos.prefix_cost, pos.prefix_rowcount);
        let mut strategy = SjStrategy::None;
        pos.cur_embedding_map = self.cur_embedding_map;
        if idx == first {
            (
                pos.dups_producing_tables,
                pos.dupsweedout_tables,
                pos.sjm_scan_need_tables,
            ) = (0, 0, 0);
            (pos.first_firstmatch_table, pos.first_loosescan_table) = (None, None);
        } else {
            let before = &self.o.j.positions[idx - 1];
            pos.dups_producing_tables = before.dups_producing_tables;
            pos.first_firstmatch_table = before.first_firstmatch_table;
            pos.first_firstmatch_rtbl = before.first_firstmatch_rtbl;
            pos.firstmatch_need_tables = before.firstmatch_need_tables;
            pos.first_loosescan_table = match before.sj_strategy {
                SjStrategy::LooseScan => None,
                _ => before.first_loosescan_table,
            };
            pos.loosescan_need_tables = before.loosescan_need_tables;
            pos.sjm_scan_need_tables = match before.sj_strategy {
                SjStrategy::MaterializeScan => 0,
                _ => before.sjm_scan_need_tables,
            };
            pos.sjm_scan_last_inner = before.sjm_scan_last_inner;
            pos.dupsweedout_tables = before.dupsweedout_tables;
            pos.first_dupsweedout_table = before.first_dupsweedout_table;
        }
        let mut handled = 0;
        let nest_at = |me: &Self, at: usize| if at == idx { nest } else { me.nest_of(at) };
        if pos.first_firstmatch_table.is_some_and(|f| nest_at(self, f) != nest) {
            pos.first_firstmatch_table = None;
        }
        if let Some((inner, outer_corr, _)) = maps.filter(|m| m.2 & OPTIMIZER_SWITCH_FIRSTMATCH != 0) {
            if pos.dups_producing_tables == 0 && remaining & outer_corr == 0 {
                pos.first_firstmatch_table = Some(idx);
                pos.firstmatch_need_tables = 0;
                pos.first_firstmatch_rtbl = remaining;
            }
            if let Some(start) = pos.first_firstmatch_table {
                pos.firstmatch_need_tables |= inner;
                if outer_corr & pos.first_firstmatch_rtbl != 0 {
                    pos.first_firstmatch_table = None;
                } else if pos.firstmatch_need_tables & remaining == 0 {
                    let at_target = match start > first {
                        true => self.o.j.positions[start - 1].cur_embedding_map,
                        false => 0,
                    };
                    if at_target & self.cur_embedding_map != self.cur_embedding_map {
                        pos.first_firstmatch_table = None;
                    } else {
                        self.o.j.positions[idx] = pos.clone();
                        (best_cost, best_rowcount) = self
                            .firstmatch_access_paths(start, idx, remaining, false, false)
                            .expect("each table can be read");
                        strategy = SjStrategy::FirstMatch;
                        handled = pos.firstmatch_need_tables;
                    }
                }
            }
        }
        self.advance_loose_scan(remaining_incl, tab, idx, &mut pos);
        if let Some(start) = pos
            .first_loosescan_table
            .filter(|_| remaining & pos.loosescan_need_tables == 0)
        {
            self.o.j.positions[idx] = pos.clone();
            if let Some(costs) = self.firstmatch_access_paths(start, idx, remaining, true, false) {
                (best_cost, best_rowcount) = costs;
                strategy = SjStrategy::LooseScan;
                let nest = nest_at(self, start).expect("it begins with an inner table");
                handled = self.nest_maps(nest).0;
            }
        }
        if let Some((inner, ..)) = maps {
            pos.dups_producing_tables |= inner;
        }
        pos.dups_producing_tables &= !handled;
        self.o.j.positions[idx] = pos.clone();
        let sjm = self.order_allows_materialization(remaining, nest, idx);
        let other_nest = |me: &Self, p: &Position| nest.is_some() && nest != nest_at(me, p.sjm_scan_last_inner);
        match (sjm, nest, maps) {
            (SjStrategy::MaterializeScan, Some(_), Some((inner, depends_on, _))) => {
                if pos.sjm_scan_need_tables != 0 && other_nest(self, &pos) {
                    pos.sjm_scan_need_tables = 0;
                } else {
                    pos.sjm_scan_need_tables = inner | depends_on;
                    pos.sjm_scan_last_inner = idx;
                }
            }
            (SjStrategy::MaterializeLookup, Some(nest), Some((inner, ..))) => {
                // `semijoin_mat_lookup_access_paths`
                let (cost, rows) = self.prefix(idx + 1 - inner.count_ones() as usize);
                let opt = self.sjm(nest);
                let cost = cost + opt.materialization_cost + rows * opt.lookup_cost;
                if cost < best_cost || pos.dups_producing_tables != 0 {
                    strategy = SjStrategy::MaterializeLookup;
                    (best_cost, best_rowcount) = (cost, rows);
                    pos.dups_producing_tables &= !inner;
                }
            }
            _ => {}
        }
        if pos.sjm_scan_need_tables != 0 && other_nest(self, &pos) {
            pos.sjm_scan_need_tables = 0;
        }
        if pos.sjm_scan_need_tables != 0 && pos.sjm_scan_need_tables & remaining == 0 {
            self.o.j.positions[idx] = pos.clone();
            let last_inner = pos.sjm_scan_last_inner;
            let nest = self.nest_of(last_inner).expect("it is an inner table");
            let (cost, rows) = self.mat_scan_access_paths(last_inner, idx, remaining, nest, false);
            if cost < best_cost || pos.dups_producing_tables != 0 {
                strategy = SjStrategy::MaterializeScan;
                (best_cost, best_rowcount) = (cost, rows);
                pos.dups_producing_tables &= !self.nest_maps(nest).0;
            }
        }
        if let Some((inner, depends_on, _)) = maps {
            if pos.dupsweedout_tables == 0 {
                pos.first_dupsweedout_table = idx;
            }
            pos.dupsweedout_tables |= inner | depends_on;
        }
        if pos.dupsweedout_tables != 0 && remaining & pos.dupsweedout_tables == 0 {
            self.o.j.positions[idx] = pos.clone();
            let start = pos.first_dupsweedout_table;
            let (cost, rows) = self.dupsweedout_access_paths(start, idx);
            let allowed = nest_at(self, start).is_some_and(|n| self.nest_maps(n).2 & OPTIMIZER_SWITCH_DUPSWEEDOUT != 0);
            if cost < best_cost && allowed || pos.dups_producing_tables != 0 {
                strategy = SjStrategy::DupsWeedout;
                (best_cost, best_rowcount) = (cost, rows);
                pos.dups_producing_tables &= !pos.dupsweedout_tables;
            }
        }
        pos.sj_strategy = strategy;
        if strategy != SjStrategy::None {
            (pos.prefix_cost, pos.prefix_rowcount) = (best_cost, best_rowcount);
        }
        self.o.j.positions[idx] = pos;
    }

    /// The part of `advance_sj_state` about LooseScan: the inner tables one after the other, and then those outside that they depend on.
    fn advance_loose_scan(&self, remaining_incl: TableMap, tab: usize, idx: usize, pos: &mut Position) {
        let lex = &self.o.r.lex;
        let t = &self.o.j.tabs[tab];
        // `outer_join_nest`
        let outer_join_nest = |tab: usize| {
            let nest = lex[self.o.j.tabs[tab].table()].embedding?;
            if lex[nest].is_sj_nest() {
                lex[nest].embedding
            } else {
                Some(nest)
            }
        };
        if let Some(start) = pos.first_loosescan_table {
            let first = self.o.j.positions[start].tab;
            let own = self.o.j.tabs[first].emb_sj_nest.expect("it begins with an inner table");
            let goes_on = match self.nest_maps(own).0 & remaining_incl != 0 {
                true => {
                    let is_apart = outer_join_nest(tab) != outer_join_nest(first) || lex[t.table()].outer_join;
                    t.emb_sj_nest == Some(own) && !(idx == start + 1 && is_apart)
                }
                false => t.emb_sj_nest.is_none(),
            };
            if !goes_on {
                pos.first_loosescan_table = None;
            }
        }
        let Some(nest) = t.emb_sj_nest else {
            return;
        };
        let (inner, depends_on, strategies) = self.nest_maps(nest);
        let join = lex[nest].nested_join.as_ref().expect("it is a nest");
        if strategies & OPTIMIZER_SWITCH_LOOSE_SCAN != 0
            && join.sj_inner_exprs.len() <= 64
            && remaining_incl & inner == inner
            && pos.dups_producing_tables == 0
            && remaining_incl & join.sj_corr_tables == 0
            && remaining_incl & depends_on != 0
            && t.keyuse.is_some()
            && !lex[t.table()].uses_materialization()
        {
            pos.first_loosescan_table = Some(idx);
            pos.loosescan_need_tables = inner | depends_on;
        }
    }

    /// `get_bound_sj_equalities`: those of the semijoin's equalities whose outer side is known, itself or by a column that is equal.
    fn bound_sj_equalities(&self, nest: TableId, not_available: TableMap) -> u64 {
        let items = &self.o.r.items;
        let join = self.o.r.lex[nest].nested_join.as_ref().expect("it is a nest");
        let mut bound = 0;
        for (i, (&outer, &inner)) in join.sj_outer_exprs.iter().zip(&join.sj_inner_exprs).enumerate() {
            let is_bound = items[outer].base.used_tables & not_available == 0 || {
                let is_field = |i: &ItemId| matches!(items[*i].kind, ItemKind::Field(_));
                [outer, inner].into_iter().find(is_field).is_some_and(|field| {
                    let own = match &items[field].kind {
                        ItemKind::Field(f) => (f.item_equal, f.table),
                        _ => (None, None),
                    };
                    let upper = own.1.and_then(|t| self.o.r.lex[t].embedding);
                    let upper = upper.and_then(|n| match self.o.r.lex[n].is_sj_nest() {
                        true => self.o.r.lex[n].embedding,
                        false => Some(n),
                    });
                    let level = match upper {
                        Some(nest) => self.o.j.table_cond_equal.get(&nest).copied(),
                        None => self.o.j.cond_equal,
                    };
                    let found = own.0.or_else(|| self.o.find_item_equal(level, field).map(|f| f.0));
                    found.is_some_and(|multi_eq| {
                        let (fields, constant) = self.o.multi_eq(multi_eq);
                        let known = |&f: &ItemId| items[f].base.used_tables & !not_available != 0;
                        constant.is_some() || fields.iter().any(known)
                    })
                })
            };
            bound |= u64::from(is_bound) << i;
        }
        bound
    }

    /// `semijoin_loosescan_fill_driving_table_position`: an index of the first inner table whose order brings equal values together.
    fn loosescan_position(&self, tab: usize, remaining: TableMap, idx: usize) -> Option<Position> {
        let t = &self.o.j.tabs[tab];
        let (table, nest) = (t.table(), t.emb_sj_nest?);
        let not_available = self.excluded_tables | remaining;
        let bound = self.bound_sj_equalities(nest, not_available);
        let count = (self.o.r.lex[nest].nested_join.as_ref())
            .expect("it is a nest")
            .sj_inner_exprs
            .len();
        let all = if count == 64 { !0 } else { (1u64 << count) - 1 };
        let open = &self.o.r.tables[table];
        let mut best: Option<Position> = None;
        let mut of_range = None;
        let uses: Vec<usize> = self.o.uses_of(t.keyuse?).collect();
        for uses in uses.chunk_by(|&a, &b| self.o.j.keyuses[a].key == self.o.j.keyuses[b].key) {
            let start = &self.o.j.keyuses[uses[0]];
            let (key, info) = (start.key, &open.share.keys[start.key as usize]);
            let (mut handled, mut handled_parts, mut max_part) = (0u64, 0u64, 0);
            for u in uses.iter().map(|&i| &self.o.j.keyuses[i]) {
                let part = info.key_part.get(u.keypart as usize);
                let is_prefix = part.is_none_or(|p| p.key_part_flag & HA_PART_KEY_SEG != 0);
                if let Some(no) = u.sj_pred_no
                    && self.excluded_tables & u.used_tables == 0
                    && remaining & u.used_tables != 0
                    && !is_prefix
                {
                    handled |= 1 << no;
                    handled_parts |= 1 << u.keypart;
                    max_part = u.keypart;
                }
            }
            let bound_parts = start.bound_keyparts;
            if handled | bound != all
                || handled_parts == 0
                || ((1u64 << (max_part + 1)) - 1) & !(bound_parts | handled_parts) != 0
            {
                continue;
            }
            if t.index_range().is_some_and(|r| r.index == key) {
                of_range = Some(max_part);
            }
            let cost = best.as_ref().map_or(f64::MAX, |b| b.read_cost);
            let found = Position {
                tab,
                loosescan_key: Some(key),
                loosescan_parts: max_part + 1,
                ..Default::default()
            };
            if bound_parts & 1 != 0 {
                if start.read_cost < cost {
                    best = Some(Position {
                        read_cost: start.read_cost,
                        rows_fetched: start.fanout,
                        key: Some(uses[0]),
                        ..found
                    });
                }
            } else if self.o.r.lex[table].covering_keys >> key & 1 != 0 {
                let rows = open.file.stats().records as f64;
                let scan = open.index_scan_cost(key, rows);
                if scan < cost {
                    let per_key = match open.has_records_per_key(key, max_part as usize) {
                        true => open.records_per_key(key, max_part as usize),
                        false => 1.0,
                    };
                    best = Some(Position {
                        read_cost: scan,
                        rows_fetched: rows / per_key,
                        ..found
                    });
                }
            }
        }
        if let Some((max_part, range)) = of_range
            .zip(t.range_scan.as_ref())
            .filter(|_| idx == self.o.j.const_tables)
            && best.as_ref().is_none_or(|b| range.cost < b.read_cost)
        {
            best = Some(Position {
                tab,
                loosescan_key: t.range_key(),
                loosescan_parts: max_part + 1,
                read_cost: range.cost,
                rows_fetched: range.num_output_rows,
                ..Default::default()
            });
        }
        let mut pos = best?;
        pos.filter_effect = (self.o).calculate_condition_filter(tab, pos.key, !not_available, pos.rows_fetched, false);
        Some(pos)
    }

    fn sjm(&self, nest: TableId) -> &SemijoinMatOptimize {
        &self.o.r.lex[nest].nested_join.as_ref().expect("it is a nest").sjm
    }

    /// `semijoin_order_allows_materialization`: the inner tables stand together, and nothing in them depends on other tables.
    fn order_allows_materialization(&self, remaining: TableMap, nest: Option<TableId>, idx: usize) -> SjStrategy {
        let Some(nest) = nest.filter(|&n| !self.sjm(n).positions.is_empty()) else {
            return SjStrategy::None;
        };
        let (inner, depends_on, _) = self.nest_maps(nest);
        let count = inner.count_ones() as usize;
        if remaining & inner != 0 || (1..count).any(|i| self.nest_of(idx - i) != Some(nest)) {
            return SjStrategy::None;
        }
        let opt = self.sjm(nest);
        match remaining & depends_on != 0 || !opt.lookup_allowed {
            true if opt.scan_allowed => SjStrategy::MaterializeScan,
            true => SjStrategy::None,
            false => SjStrategy::MaterializeLookup,
        }
    }

    /// `semijoin_firstmatch_loosescan_access_paths`. `is_final`: the places are changed, too. `None`: no index suits LooseScan.
    fn firstmatch_access_paths(
        &mut self,
        first: usize,
        last: usize,
        mut remaining: TableMap,
        loosescan: bool,
        is_final: bool,
    ) -> Option<(f64, f64)> {
        let (mut cost, rowcount) = self.prefix(first);
        let (mut outer_fanout, mut inner_fanout) = (1.0, 1.0);
        let mut inner_count = 0;
        for i in first..=last {
            remaining |= self.o.map_of(self.o.j.positions[i].tab);
            inner_count += usize::from(self.nest_of(i).is_some());
        }
        // With one inner table a join buffer may stay.
        let no_jbuf_before = match loosescan {
            true => 1 + (first..=last).rfind(|&i| self.nest_of(i).is_some()).unwrap_or(first),
            false if inner_count > 1 => last + 1,
            false => first,
        };
        for i in first..=last {
            let mut pos = self.o.j.positions[i].clone();
            let (tab, is_inner) = (pos.tab, self.nest_of(i).is_some());
            if loosescan && i == first {
                self.test_all_ref_keys = true;
                self.access_path_at(tab, remaining, i, rowcount, i < no_jbuf_before);
                self.test_all_ref_keys = false;
                let old = pos;
                pos = Position {
                    first_loosescan_table: old.first_loosescan_table,
                    ..self.loosescan_position(tab, remaining, i)?
                };
                let rows = rowcount * pos.rows_fetched;
                pos.prefix_cost = cost + pos.read_cost + row_evaluate_cost(rows);
                pos.prefix_rowcount = rows * f64::from(pos.filter_effect);
                if is_final {
                    self.o.j.positions[i] = pos.clone();
                }
            } else if pos.use_join_buffer {
                let prefix = rowcount * inner_fanout * outer_fanout;
                pos = Position {
                    sj_strategy: pos.sj_strategy,
                    n_sj_tables: pos.n_sj_tables,
                    first_firstmatch_table: pos.first_firstmatch_table,
                    prefix_cost: pos.prefix_cost,
                    prefix_rowcount: pos.prefix_rowcount,
                    ..self.access_path_at(tab, remaining, i, prefix, i < no_jbuf_before)
                };
                if is_final {
                    self.o.j.positions[i] = pos.clone();
                }
            }
            remaining &= !self.o.map_of(tab);
            let read = rowcount * inner_fanout * outer_fanout * pos.rows_fetched;
            cost += pos.read_cost + row_evaluate_cost(read);
            let fanout = pos.rows_fetched * f64::from(pos.filter_effect);
            match is_inner {
                true => inner_fanout *= fanout,
                false => outer_fanout *= fanout,
            }
        }
        Some((cost, rowcount * outer_fanout))
    }

    /// `semijoin_mat_scan_access_paths`
    fn mat_scan_access_paths(
        &mut self,
        last_inner: usize,
        last_outer: usize,
        mut remaining: TableMap,
        nest: TableId,
        is_final: bool,
    ) -> (f64, f64) {
        let count = self.nest_maps(nest).0.count_ones() as usize;
        let (mut cost, rowcount) = self.prefix(last_inner + 1 - count);
        let opt = self.sjm(nest);
        cost += opt.materialization_cost + rowcount * opt.scan_cost;
        let inner_fanout = opt.expected_rowcount;
        for i in last_inner + 1..=last_outer {
            remaining |= self.o.map_of(self.o.j.positions[i].tab);
        }
        let mut outer_fanout = 1.0;
        for i in last_inner + 1..=last_outer {
            let tab = self.o.j.positions[i].tab;
            let prefix = rowcount * inner_fanout * outer_fanout;
            let pos = self.access_path_at(tab, remaining, i, prefix, false);
            remaining &= !self.o.map_of(tab);
            outer_fanout *= pos.rows_fetched;
            cost += pos.read_cost + row_evaluate_cost(rowcount * inner_fanout * outer_fanout);
            outer_fanout *= f64::from(pos.filter_effect);
            if is_final {
                let old = &self.o.j.positions[i];
                self.o.j.positions[i] = Position {
                    sj_strategy: old.sj_strategy,
                    prefix_cost: old.prefix_cost,
                    prefix_rowcount: old.prefix_rowcount,
                    ..pos
                };
            }
        }
        (cost, rowcount * outer_fanout)
    }

    /// `semijoin_dupsweedout_access_paths`
    fn dupsweedout_access_paths(&self, first: usize, last: usize) -> (f64, f64) {
        let (mut cost, rowcount) = self.prefix(first);
        let (mut inner_fanout, mut outer_fanout, mut max_outer_fanout) = (1.0, 1.0, 1.0);
        let mut rowsize = if first == self.o.j.const_tables { 0 } else { 8 };
        for i in first..=last {
            let p = &self.o.j.positions[i];
            cost += p.read_cost + row_evaluate_cost(rowcount * inner_fanout * outer_fanout * p.rows_fetched);
            let filter = f64::from(p.filter_effect);
            let fanout = p.rows_fetched * filter;
            if self.nest_of(i).is_some() {
                inner_fanout *= fanout;
                continue;
            }
            max_outer_fanout *= self.o.stats_records(p.tab) as f64 * filter;
            if inner_fanout > 1.0 {
                outer_fanout *= inner_fanout * fanout;
                inner_fanout = 1.0;
            } else {
                outer_fanout *= fanout;
            }
            let table = self.o.j.tabs[p.tab].table();
            rowsize += self.o.r.tables[table].file.ref_length();
        }
        if max_outer_fanout < outer_fanout {
            if max_outer_fanout > 0.0 {
                inner_fanout *= outer_fanout / max_outer_fanout;
            }
            outer_fanout = max_outer_fanout;
        }
        let size = self.o.r.thd.variables.max_heap_table_size;
        let (create, per_row) = tmptable_costs(outer_fanout * f64::from(rowsize), size);
        cost += create + per_row * (rowcount * outer_fanout + rowcount * inner_fanout * outer_fanout);
        (cost, rowcount * outer_fanout)
    }

    /// `fix_semijoin_strategies`: from the end, each table with a strategy makes sure of those before it that the strategy covers.
    pub(super) fn fix_semijoin_strategies(&mut self) {
        if self.o.r.lex[self.o.block].sj_nests.is_empty() {
            return;
        }
        self.o.j.positions = self.o.j.best_positions.clone();
        let (mut remaining, mut handled) = (0, 0);
        for at in (self.o.j.const_tables..self.o.j.tables).rev() {
            let pos = self.o.j.positions[at].clone();
            let map = self.o.map_of(pos.tab);
            if handled & map != 0 || pos.sj_strategy == SjStrategy::None {
                remaining |= map;
                continue;
            }
            let first;
            let mut covered = at;
            match pos.sj_strategy {
                SjStrategy::MaterializeLookup | SjStrategy::MaterializeScan => {
                    let is_scan = pos.sj_strategy == SjStrategy::MaterializeScan;
                    covered = if is_scan { pos.sjm_scan_last_inner } else { at };
                    let nest = self.nest_of(covered).expect("it is an inner table");
                    let inner = self.sjm(nest).positions.clone();
                    first = covered + 1 - inner.len();
                    for (i, p) in inner.into_iter().enumerate() {
                        self.o.j.positions[first + i] = p;
                    }
                    if is_scan {
                        self.mat_scan_access_paths(covered, at, remaining, nest, true);
                    }
                }
                SjStrategy::FirstMatch => {
                    first = pos.first_firstmatch_table.expect("it is the strategy");
                    self.firstmatch_access_paths(first, at, remaining, false, true);
                }
                SjStrategy::LooseScan => {
                    first = pos.first_loosescan_table.expect("it is the strategy");
                    self.firstmatch_access_paths(first, at, remaining, true, true);
                    let nest = self.nest_of(first).expect("it is an inner table");
                    covered = first + self.nest_maps(nest).0.count_ones() as usize - 1;
                }
                _ => first = pos.first_dupsweedout_table,
            }
            let nest = self.nest_of(at);
            let is_antijoin = nest.is_some_and(|n| self.o.r.lex[n].is_aj_nest());
            let positions = &mut self.o.j.positions;
            if pos.sj_strategy == SjStrategy::FirstMatch && is_antijoin {
                positions[at].sj_strategy = SjStrategy::None;
            } else {
                positions[first].sj_strategy = pos.sj_strategy;
                positions[first].n_sj_tables = covered - first + 1;
            }
            for i in first..=at {
                if i != first {
                    self.o.j.positions[i].sj_strategy = SjStrategy::None;
                }
                handled |= self.o.map_of(self.o.j.positions[i].tab);
            }
            if is_antijoin && pos.sj_strategy == SjStrategy::FirstMatch {
                self.o.j.positions[first].sj_strategy = SjStrategy::None;
            }
            remaining |= map;
        }
        self.o.j.best_positions = self.o.j.positions.clone();
    }
}
