// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_optimizer.cc (pull_out_semijoin_tables, optimize_semijoin_nests_for_materialization,
// calculate_materialization_costs, update_equalities_for_sjm), sql/sql_select.cc (setup_semijoin_materialized_table,
// setup_semijoin_dups_elimination).

//! Semijoins in the plan: which tables need none, what it costs to put the inner tables into a table, and where duplicates are removed.

use super::Conditions;
use super::{Optimizer, Weedout};
use crate::optimizer_switch::*;
use crate::sql_lex::*;
use crate::sql_opt_exec_shared::*;
use crate::sql_planner::{TableOrder, tmptable_costs};
use crate::sql_tmp_table::{TempTableParam, TmpTableRequest};
use handler::{CONVERT_IF_BIGGER_TO_BLOB, FieldType, HA_KEY_BLOB_LENGTH, HA_KEY_NULL_LENGTH, HA_NOSAME, ItemResult};
use item::*;
use session::Reported;

fn join_of(t: &mut TableRef) -> &mut NestedJoin {
    t.nested_join.as_mut().expect("it is a nest")
}

impl Optimizer<'_, '_> {
    /// `find_eq_ref_candidate`: a unique key gives one row for each of the tables outside of `inner`.
    fn find_eq_ref_candidate(&self, tab: usize, inner: TableMap) -> bool {
        let Some(first) = self.j.tabs[tab].keyuse else {
            return false;
        };
        let uses: Vec<usize> = self.uses_of(first).collect();
        let share = &self.r.tables[self.j.tabs[tab].table()].share;
        let mut by_key = uses.chunk_by(|&a, &b| self.j.keyuses[a].key == self.j.keyuses[b].key);
        by_key.any(|uses| {
            let key = &share.keys[self.j.keyuses[uses[0]].key as usize];
            if key.flags & HA_NOSAME == 0 {
                return false;
            }
            let mut bound = 0u64;
            for u in uses.iter().map(|&i| &self.j.keyuses[i]) {
                let part = &key.key_part[u.keypart as usize];
                let nullable = self.r.items[u.val].base.nullable && part.null_bit != 0 && !u.null_rejecting;
                if u.used_tables & inner == 0 && u.optimize & KEY_OPTIMIZE_REF_OR_NULL == 0 && !nullable {
                    bound |= 1 << u.keypart;
                }
            }
            bound == handler::make_prev_keypart_map(key.user_defined_key_parts.into())
        })
    }

    /// `pull_out_semijoin_tables`: a table that has one row at most for those outside cannot give duplicates.
    pub(super) fn pull_out_semijoin_tables(&mut self) {
        for nest in self.r.lex[self.block].sj_nests.clone() {
            if self.r.lex[nest].is_aj_nest() {
                continue;
            }
            let tables = join_of(&mut self.r.lex[nest]).tables.clone();
            let used = join_of(&mut self.r.lex[nest]).used_tables;
            let is_table = |o: &Self, t: TableId| o.r.lex[t].nested_join.is_none();
            let dependent = tables
                .iter()
                .map(|&t| self.r.lex[t].dep_tables)
                .filter(|d| d & used != 0);
            let dependent = dependent.fold(0, |all, d| all | d);
            let mut pulled = 0;
            loop {
                let next = tables.iter().copied().find(|&t| {
                    let map = self.r.lex[t].map;
                    let tab = self
                        .tab_of(t)
                        .filter(|_| is_table(self, t) && (pulled | dependent) & map == 0);
                    tab.is_some_and(|tab| self.find_eq_ref_candidate(tab, used & !pulled))
                });
                let Some(next) = next else {
                    break;
                };
                let map = self.r.lex[next].map;
                pulled |= map;
                let join = join_of(&mut self.r.lex[nest]);
                join.sj_corr_tables |= map;
                join.sj_depends_on |= map;
            }
            let (embedding, list) = (self.r.lex[nest].embedding, self.r.lex[nest].join_list);
            let join = join_of(&mut self.r.lex[nest]);
            join.used_tables &= !pulled;
            join.not_null_tables &= !pulled;
            let rest = join.used_tables;
            self.r.lex[nest].sj_inner_tables = rest;
            if pulled == 0 {
                continue;
            }
            let (out, kept): (Vec<_>, Vec<_>) = tables
                .into_iter()
                .partition(|&t| is_table(self, t) && self.r.lex[t].map & rest == 0);
            join_of(&mut self.r.lex[nest]).tables = kept;
            for &t in &out {
                (self.r.lex[t].embedding, self.r.lex[t].join_list) = (embedding, list);
            }
            let upper = match list {
                JoinList::Block(block) => &mut self.r.lex[block].table_nest,
                JoinList::Nest(nest) => &mut join_of(&mut self.r.lex[nest]).tables,
            };
            upper.extend(out);
            if rest == 0 {
                upper.retain(|&t| t != nest);
                self.r.lex[self.block].sj_nests.retain(|&t| t != nest);
            }
        }
    }

    /// `update_semijoin_strategies`, `set_semijoin_embedding`, `optimize_semijoin_nests_for_materialization`
    pub(crate) fn prepare_semijoins(&mut self) -> Result<(), Reported> {
        for tab in 0..self.j.tabs.len() {
            let mut nests = self.embeddings(self.j.tabs[tab].table()).into_iter();
            self.j.tabs[tab].emb_sj_nest = nests.rfind(|&n| self.r.lex[n].is_sj_or_aj_nest);
        }
        let strategies = OPTIMIZER_SWITCH_FIRSTMATCH
            | OPTIMIZER_SWITCH_LOOSE_SCAN
            | OPTIMIZER_SWITCH_MATERIALIZATION
            | OPTIMIZER_SWITCH_DUPSWEEDOUT;
        let strategies = self.r.thd.variables.optimizer_switch & strategies;
        for nest in self.r.lex[self.block].sj_nests.clone() {
            // The query block is gone with its hints: one of its tables has them.
            let last = self.r.lex[nest].nested_join.as_ref().and_then(|n| n.tables.last());
            let strategies = last.map_or(strategies, |&t| self.r.sj_enabled_strategies(t, strategies));
            let join = join_of(&mut self.r.lex[nest]);
            (join.sj_enabled_strategies, join.sjm) = (strategies, Default::default());
            if strategies & OPTIMIZER_SWITCH_MATERIALIZATION == 0 || join.sj_corr_tables != 0 {
                continue;
            }
            // `semijoin_types_allow_materialization`
            let pairs = join.sj_outer_exprs.clone().into_iter().zip(join.sj_inner_exprs.clone());
            let pairs: Vec<_> = pairs.collect();
            let mut lookup_allowed = true;
            let mut length = 0u32;
            for &(_, inner) in &pairs {
                let of_part = self.key_length_tmp_table(inner);
                let data_type = self.r.items[inner].base.data_type;
                lookup_allowed &= data_type != FieldType::Bit && !self.is_blob_field(inner) && of_part <= 3072;
                length = length.saturating_add(of_part);
            }
            let inner = self.r.lex[nest].sj_inner_tables;
            if pairs.is_empty()
                || pairs.len() > 16
                || !pairs.iter().all(|&(a, b)| self.types_allow_materialization(a, b))
                || inner & self.j.const_table_map != 0
            {
                continue;
            }
            TableOrder::new(self, Some(nest)).choose_table_order()?;
            let count = inner.count_ones() as usize;
            let first = self.j.const_tables;
            let positions = self.j.best_positions[first..first + count].to_vec();
            // `get_partial_join_cost`
            let (mut cost, mut rows) = (0.0, 1.0);
            for p in positions.iter().filter(|p| p.rows_fetched > 0.0) {
                rows *= p.rows_fetched;
                cost += p.read_cost + crate::opt_costmodel::row_evaluate_cost(rows);
                rows *= f64::from(p.filter_effect);
            }
            let fields: Vec<ItemId> = pairs.iter().map(|p| p.1).collect();
            let mut opt = self.calculate_materialization_costs(cost, rows, &fields);
            (opt.lookup_allowed, opt.scan_allowed) = (lookup_allowed && length <= 3072, true);
            opt.positions = positions;
            join_of(&mut self.r.lex[nest]).sjm = opt;
        }
        Ok(())
    }

    /// `Item::is_blob_field`
    fn is_blob_field(&self, item: ItemId) -> bool {
        let b = &self.r.items[item].base;
        let characters = b.max_length / b.collation.collation.mbmaxlen;
        b.data_type.is_blob()
            || matches!(b.data_type, FieldType::Vector | FieldType::Geometry)
            || characters > CONVERT_IF_BIGGER_TO_BLOB
    }

    /// `get_key_length_tmp_table`
    fn key_length_tmp_table(&self, item: ItemId) -> u32 {
        let real = self.r.items.real_item(item);
        let b = &self.r.items[real].base;
        let length = match self.kind(real) {
            ItemKind::Field(f) => match f.table {
                Some(table) => self.r.tables[table].share.fields[f.field_index as usize].key_length(),
                None => b.max_length,
            },
            _ => b.max_length,
        };
        let has_length = b.data_type.is_blob()
            || matches!(
                b.data_type,
                FieldType::Vector | FieldType::Varchar | FieldType::Geometry
            );
        length
            .saturating_add(u32::from(b.nullable) * u32::from(HA_KEY_NULL_LENGTH))
            .saturating_add(u32::from(has_length) * u32::from(HA_KEY_BLOB_LENGTH))
    }

    /// `types_allow_materialization`
    pub(crate) fn types_allow_materialization(&self, outer: ItemId, inner: ItemId) -> bool {
        let (a, b) = (&self.r.items[outer], &self.r.items[inner]);
        match (a.result_type(), b.result_type()) {
            (ItemResult::Row, _) | (_, ItemResult::Row) => return false,
            (ItemResult::String, ItemResult::String) => {}
            // The value looked up becomes a number.
            (_, inner) => return inner != ItemResult::String,
        }
        if !std::ptr::eq(a.base.collation.collation, b.base.collation.collation) {
            return false;
        }
        let (outer, inner) = (a.base.data_type, b.base.data_type);
        match inner.is_temporal() {
            true => inner.is_temporal_with_date() || outer.is_temporal() && !outer.is_temporal_with_date(),
            false => !outer.is_temporal(),
        }
    }

    /// `get_tmp_table_rec_length`: about how long a row with these columns is; the sum may overflow, as that of MySQL does.
    fn tmp_table_rec_length(&self, fields: &[ItemId]) -> u32 {
        let length = |&f: &ItemId| {
            let item = &self.r.items[f];
            match item.result_type() {
                ItemResult::Real => 8,
                ItemResult::Int if item.base.max_length >= 10 => 8,
                ItemResult::Int => 4,
                ItemResult::Decimal => 10,
                _ if item.base.is_temporal() || item.base.data_type == FieldType::Geometry => 8,
                _ => item.base.max_length,
            }
        };
        let visible = fields.iter().filter(|&&f| !self.r.items[f].base.hidden);
        visible.map(length).fold(0, u32::wrapping_add)
    }

    /// `calculate_materialization_costs`: `cost` and `rows` are those of the query whose columns `fields` go into the table.
    pub(crate) fn calculate_materialization_costs(
        &self,
        cost: f64,
        rows: f64,
        fields: &[ItemId],
    ) -> SemijoinMatOptimize {
        let used = fields.iter().fold(0, |all, &f| all | self.r.items[f].base.used_tables);
        let tabs = (0..self.j.tabs.len()).filter(|&t| self.map_of(t) & used != 0);
        let most: f64 = tabs.map(|t| self.j.tabs[t].quick.condition_rows as f64).product();
        let distinct = rows.min(most);
        let length = f64::from(self.tmp_table_rec_length(fields));
        let (create, per_row) = tmptable_costs(length * distinct, self.r.thd.variables.max_heap_table_size);
        SemijoinMatOptimize {
            expected_rowcount: distinct,
            materialization_cost: cost + create + per_row * rows,
            lookup_cost: per_row,
            scan_cost: per_row * distinct,
            ..Default::default()
        }
    }

    /// The part of `get_best_combination` about tables that semijoins are put into: the inner tables go behind all others.
    pub(super) fn place_materialized_semijoins(&mut self) -> Result<(), Reported> {
        let positions = std::mem::take(&mut self.j.best_positions);
        let (mut outer, mut inner) = (Vec::new(), Vec::new());
        let mut made = Vec::new();
        // The position before it in MySQL's array, whose numbers EXPLAIN shows, is the last of the plan, or the semijoin before.
        let mut beside = positions.last().cloned().unwrap_or_default();
        let mut at = 0;
        while at < positions.len() {
            let pos = &positions[at];
            if !pos.sj_strategy.is_materialize() {
                outer.push(pos.clone());
                at += 1;
                continue;
            }
            let count = pos.n_sj_tables;
            let before = outer.last().filter(|_| outer.len() > self.j.const_tables);
            let fanout = before.map_or(1.0, |p: &Position| p.prefix_rowcount);
            let nest = self.j.tabs[pos.tab].emb_sj_nest.expect("it is an inner table");
            let is_scan = pos.sj_strategy == SjStrategy::MaterializeScan;
            let sjm = self.setup_semijoin_materialized_table(nest, is_scan, fanout, &beside)?;
            beside = sjm.clone();
            made.push((sjm.tab, inner.len(), count));
            outer.push(sjm);
            for p in &positions[at..at + count] {
                self.j.tabs[p.tab].materialized_in = Some(nest);
                inner.push(Position {
                    sj_strategy: SjStrategy::None,
                    ..p.clone()
                });
            }
            at += count;
        }
        self.j.primary_tables = outer.len();
        for (tab, first, table_count) in made {
            let exec = self.j.tabs[tab].sj_mat_exec.as_mut().expect("just made");
            (exec.inner_table_index, exec.table_count) = (outer.len() + first, table_count);
        }
        outer.extend(inner);
        self.j.tables = outer.len();
        self.j.best_ref = outer.iter().map(|p| p.tab).collect();
        self.j.best_positions = outer;
        Ok(())
    }

    /// `setup_semijoin_materialized_table`: the table, and its place in the plan.
    fn setup_semijoin_materialized_table(
        &mut self,
        nest: TableId,
        is_scan: bool,
        fanout: f64,
        beside: &Position,
    ) -> Result<Position, Reported> {
        let join = self.r.lex[nest].nested_join.clone().expect("it is a nest");
        let fields = join.sj_inner_exprs;
        let alias = format!("<subquery{}>", join.query_block_number);
        let is_anti = self.r.lex[nest].is_aj_nest();
        let embedding = match is_anti {
            true => Some(nest),
            false => self
                .embeddings(nest)
                .into_iter()
                .find(|&n| self.r.lex[n].join_cond.is_some()),
        };
        let table = self.r.lex.add_table_ref(TableRef {
            query_block: Some(self.block),
            internal_tmp_table: true,
            alias: alias.as_bytes().into(),
            table_name: alias.as_bytes().into(),
            embedding,
            effective_algorithm: ViewAlgorithm::Temptable,
            ..Default::default()
        });
        self.r.lex[table].set_tableno(self.j.map2table.len() as u32);
        let mut param = TempTableParam {
            allow_group_via_temp_table: true,
            skip_create_table: true,
            ..Default::default()
        };
        let request = TmpTableRequest {
            fields: &fields,
            distinct: true,
            save_sum_fields: true,
            all_columns: true,
            rows_limit: super::HA_POS_ERROR,
            alias: "",
            ..Default::default()
        };
        self.r
            .create_tmp_table_as(table, self.block, &mut param, request, &mut Default::default())?;
        let nullable = self.r.lex.is_inner_table_of_outer_join(table);
        self.r.lex[table].nullable = nullable;
        self.r.tables[table].nullable = nullable;
        self.r.tables[table].use_all_columns();
        let context = self.r.lex[self.block].context.expect("every block has one");
        let first = self.r.tables[table].hidden_field_count;
        let columns = first..first + fields.len() as u16;
        let mat_fields: Vec<ItemId> = columns.map(|i| self.r.new_field_item(context, table, i)).collect();
        join_of(&mut self.r.lex[nest]).sjm.mat_fields.clone_from(&mat_fields);
        // `create_keyuse_for_table`
        let keyuse = self.j.keyuses.len();
        for (i, &val) in join.sj_outer_exprs.iter().enumerate() {
            self.j.keyuses.push(KeyUse {
                table_ref: table,
                val,
                used_tables: self.r.items[val].base.used_tables,
                key: 0,
                keypart: i as u32,
                optimize: 0,
                ref_table_rows: 0,
                null_rejecting: true,
                cond_guard: None,
                sj_pred_no: None,
                bound_keyparts: 0,
                fanout: 0.0,
                read_cost: 0.0,
            });
        }
        let rows = join.sjm.expected_rowcount;
        let tab = self.j.tabs.len();
        self.j.map2table.push(tab);
        self.j.all_table_map |= self.r.lex[table].map;
        self.j.tabs.push(JoinTab {
            table: Some(table),
            is_table_ref: true,
            records: rows as u64,
            found_records: rows as u64,
            stats_records: rows as u64,
            read_time: join.sjm.scan_cost,
            worst_seeks: 1.0,
            join_cond_ref: Some(table),
            keyuse: (!is_scan).then_some(keyuse),
            keys: u64::from(!is_scan),
            sj_mat_exec: Some(SemijoinMatExec {
                sj_nest: nest,
                inner_table_index: 0,
                table_count: 0,
            }),
            ..Default::default()
        });
        let (rows_fetched, read_cost) = match is_scan {
            true => (rows.trunc(), join.sjm.scan_cost * fanout),
            false => (1.0, join.sjm.lookup_cost * fanout),
        };
        let prefix_rowcount = beside.prefix_rowcount * rows_fetched;
        Ok(Position {
            tab,
            rows_fetched,
            read_cost,
            filter_effect: 1.0,
            key: (!is_scan).then_some(keyuse),
            prefix_rowcount,
            prefix_cost: beside.prefix_cost + read_cost + crate::opt_costmodel::row_evaluate_cost(prefix_rowcount),
            ..Default::default()
        })
    }

    /// `update_equalities_for_sjm`: outside of the nest the columns of its table stand for those selected in it.
    pub(super) fn update_equalities_for_sjm(&mut self) {
        let execs = self.j.tabs.iter().filter_map(|t| t.sj_mat_exec.clone());
        for exec in execs.collect::<Vec<_>>() {
            let nest = exec.sj_nest;
            let upper = self
                .embeddings(nest)
                .into_iter()
                .find(|&n| self.r.lex[n].join_cond.is_some());
            let cond = match self.r.lex[nest].join_cond {
                Some(cond) => Some(cond),
                None => upper.map_or(self.j.where_cond, |u| self.r.lex[u].join_cond),
            };
            let Some(cond) = cond else {
                continue;
            };
            let join = self.r.lex[nest].nested_join.as_ref().expect("it is a nest");
            let pairs = join
                .sj_inner_exprs
                .iter()
                .copied()
                .zip(join.sjm.mat_fields.iter().copied());
            let pairs: Vec<(ItemId, ItemId)> = pairs.collect();
            self.substitute_mat_fields(cond, self.r.lex[nest].sj_inner_tables, &pairs);
            self.r.items.update_used_tables(cond);
            for u in 0..self.j.keyuses.len() {
                let (table, val) = (self.j.keyuses[u].table_ref, self.j.keyuses[u].val);
                let tab = self
                    .tab_of(table)
                    .filter(|&t| self.j.tabs[t].materialized_in != Some(nest));
                let (Some(_), Some(new)) = (tab, self.mat_field_of(val, &pairs)) else {
                    continue;
                };
                let used = self.r.items[new].base.used_tables;
                (self.j.keyuses[u].val, self.j.keyuses[u].used_tables) = (new, used);
            }
        }
    }

    fn mat_field_of(&self, item: ItemId, pairs: &[(ItemId, ItemId)]) -> Option<ItemId> {
        let real = self.r.items.real_item(item);
        let found = pairs
            .iter()
            .find(|p| self.r.items.eq(self.r.items.real_item(p.0), real));
        found.map(|p| p.1)
    }

    /// `equality_substitution_transformer`
    fn substitute_mat_fields(&mut self, cond: ItemId, inner: TableMap, pairs: &[(ItemId, ItemId)]) {
        if let ItemKind::Cond(c) = self.kind(cond) {
            for item in c.list.clone() {
                self.substitute_mat_fields(item, inner, pairs);
            }
            return;
        }
        let args = self.args(cond);
        match self.functype(cond) {
            Some(Functype::MultiEq) => {
                let fields = args.iter().copied();
                let new: Vec<_> = fields.filter_map(|f| self.mat_field_of(f, pairs)).collect();
                if let ItemKind::Func(f) = &mut self.r.items[cond].kind {
                    f.args.extend(new);
                }
            }
            Some(Functype::Eq) => {
                for (i, other) in [(0, 1), (1, 0)] {
                    let outside = self.r.items[args[other]].base.used_tables & !inner != 0;
                    if let Some(new) = self.mat_field_of(args[i], pairs).filter(|_| outside) {
                        self.r.items.set_child(cond, i, new);
                        return;
                    }
                }
            }
            _ => {}
        }
    }

    /// `setup_semijoin_dups_elimination`; `no_jbuf_after`: behind this table rows have to come in order.
    pub(super) fn setup_semijoin_dups_elimination(&mut self, no_jbuf_after: usize) {
        if self.r.lex[self.block].sj_nests.is_empty() {
            return;
        }
        let mut at = self.j.const_tables;
        while at < self.j.primary_tables {
            let of = |o: &Self, i: usize| o.j.best_ref[i];
            let pos = self.j.best_positions[at].clone();
            let count = pos.n_sj_tables.max(1);
            let mut last = at + count - 1;
            match pos.sj_strategy {
                SjStrategy::DupsWeedout => {
                    let buffered = |i: usize| self.j.tabs[of(self, i)].use_join_cache != JoinCache::None;
                    let first = match (at..=last).any(|i| buffered(i) && i <= no_jbuf_after) {
                        true => self.j.const_tables,
                        false => at,
                    };
                    let first_inner = |i: usize| self.j.tabs[of(self, i)].first_inner;
                    if let Some(mut outer) = first_inner(last).filter(|&f| first_inner(first) != Some(f)) {
                        // The weedout ends behind the outer join that it would end in.
                        while let Some(upper) = self.j.tabs[of(self, outer)].first_upper {
                            if Some(upper) == first_inner(first) {
                                break;
                            }
                            outer = upper;
                        }
                        last = last.max(self.j.tabs[of(self, outer)].last_inner.unwrap_or(last));
                    }
                    let tabs: Vec<usize> = (first..=last).filter(|&i| self.is_told_apart(of(self, i))).collect();
                    for &i in &tabs {
                        let table = self.j.tabs[of(self, i)].table();
                        self.r.tables[table].prepare_for_position();
                    }
                    let end = last + 1;
                    let weedout = Weedout { first, end, tabs };
                    self.j.weedouts.push(weedout.clone());
                    let (start, stop) = (of(self, first), of(self, last));
                    self.j.tabs[start].flush_weedout = Some(weedout.clone());
                    self.j.tabs[stop].check_weedout = Some(weedout);
                }
                SjStrategy::LooseScan => {
                    let tab = of(self, at);
                    let key = pos.loosescan_key.expect("it has one");
                    let share = &self.r.tables[self.j.tabs[tab].table()].share;
                    let parts = &share.keys[key as usize].key_part[..pos.loosescan_parts as usize];
                    let length = parts.iter().map(|p| u32::from(p.store_length)).sum();
                    self.j.tabs[tab].loose_scan = Some((last, length));
                    self.j.tabs[tab].index = key;
                    if last > at {
                        let tab = of(self, last);
                        self.j.tabs[tab].firstmatch_return = Some(Some(at));
                    }
                }
                SjStrategy::FirstMatch => {
                    let mut jump_to = at.checked_sub(1);
                    for i in at..=last {
                        let is_inner = |i: usize| self.j.tabs[of(self, i)].emb_sj_nest.is_some();
                        if !is_inner(i) {
                            jump_to = Some(i);
                        } else if i == last || !is_inner(i + 1) {
                            let tab = of(self, i);
                            self.j.tabs[tab].firstmatch_return = Some(jump_to);
                        }
                    }
                }
                _ => {
                    at += 1;
                    continue;
                }
            }
            at += count;
        }
    }

    /// `sj_table_is_included`: the position of its row is needed to tell rows apart.
    fn is_told_apart(&self, tab: usize) -> bool {
        let t = &self.j.tabs[tab];
        if t.emb_sj_nest.is_some() {
            return false;
        }
        if t.join_type != JoinType::EqRef {
            return true;
        }
        let used = t
            .lookup
            .items
            .iter()
            .fold(0, |all, &i| all | self.r.items[i].base.used_tables);
        let own = self.r.lex[t.table()].embedding;
        let tabs = (0..self.j.map2table.len()).filter(|i| used & !PSEUDO_TABLE_BITS & 1 << i != 0);
        tabs.into_iter()
            .any(|i| self.r.lex[self.j.tabs[self.j.map2table[i]].table()].embedding != own)
    }
}
