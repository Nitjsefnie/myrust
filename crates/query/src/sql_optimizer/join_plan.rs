// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_optimizer.cc (make_join_plan, get_best_combination, make_join_query_block, finalize_table_conditions
// and what they call), sql/sql_executor.cc (join_read_const_table).

//! From tables and conditions to an order of tables with an access method and a condition for each.
//! Not here: the range optimizer (a condition on a key whose value is not one is tested on every row), semijoins, derived tables.

use super::Conditions;
use super::Optimizer;
use super::order::Which;
use crate::AccessPathKind;
use crate::OrderDirection;
use crate::filtering_effect::{COND_FILTER_STALE, COND_FILTER_STALE_NO_CONST};
use crate::iterators::RANGE_INFO_SIZE;
use crate::opt_costmodel::{TableCosts, choose_ds_mrr};
use crate::opt_explain::{calc_join_type, used_key_parts};
use crate::optimizer_switch::*;
use crate::range_optimizer::{IndexRangeScan, RangeRequest, RangeResult};
use crate::sql_derived::PLACEHOLDER_TABLE_ROW_ESTIMATE;
use crate::sql_opt_exec_shared::*;
use crate::sql_planner::TableOrder;
use errors::HaError;
use handler::*;
use item::item_cmpfunc::{ItemFuncIsnull, ItemFuncTrigCond, TrigType};
use item::*;
use parser::OptHints;
use session::Reported;
use session::query_options::*;

impl Optimizer<'_, '_> {
    /// `make_join_plan`
    pub(crate) fn make_join_plan(&mut self) -> Result<(), Reported> {
        self.init_planner_arrays()?;
        let outer_join = self.r.lex[self.block].outer_join;
        let recursive = self.r.lex[self.block].recursive_reference;
        if outer_join != 0 || recursive.is_some() {
            if !self.propagate_dependencies()
                && let Some(table) = recursive
            {
                // A LEFT JOIN or STRAIGHT_JOIN wants another table before the recursive one.
                let alias = &self.r.lex[table].alias[..];
                let code = errors::ER_CTE_RECURSIVE_FORBIDDEN_JOIN_ORDER;
                return Err(self.r.thd.my_error(code, &[alias.into()]));
            }
            for i in 0..self.j.tabs.len() {
                self.j.tabs[i].key_dependent = self.j.tabs[i].dependent;
            }
        }
        let mut sargables = Vec::new();
        if self.j.where_cond.is_some() || outer_join != 0 {
            sargables = self.update_ref_and_keys(self.j.where_cond, !outer_join)?;
        }
        let has_semijoins = !self.r.lex[self.block].sj_nests.is_empty();
        if has_semijoins {
            self.pull_out_semijoin_tables();
        }
        if self.r.lex[self.block].active_options & OPTION_NO_CONST_TABLES == 0 {
            self.extract_const_tables()?;
            self.extract_func_dependent_tables()?;
        }
        if self.j.const_tables > 0 {
            self.update_sargable_from_const(&sargables);
        }
        self.estimate_rowcount()?;
        if self.r.lex[self.block].active_options & SELECT_STRAIGHT_JOIN == 0 {
            self.apply_join_order_hints();
        }
        if !self.j.plan_is_const() {
            self.optimize_keyuse();
        }
        self.j.allow_outer_refs = true;
        if has_semijoins {
            self.prepare_semijoins()?;
        }
        TableOrder::new(self, None).choose_table_order()?;
        self.r.thd.check_killed()?;
        self.r.thd.check_error()?;
        self.decide_subquery_strategy()?;
        if !self.j.plan_is_const() {
            // `refine_best_rowcount`: one row at most would make a derived table a constant.
            if self.j.best_rowcount <= 1 && self.r.lex[self.expression].derived_table.is_some() {
                self.j.best_rowcount = PLACEHOLDER_TABLE_ROW_ESTIMATE;
            }
            let limit = self.r.lex[self.expression].select_limit_cnt;
            self.j.best_rowcount = self.j.best_rowcount.min(limit);
        }
        self.get_best_combination()?;
        if self.r.lex[self.block].materialized_derived_table_count > 0 {
            self.finalize_derived_keys();
        }
        if self.j.const_table_map != self.j.found_const_table_map {
            self.j.zero_result_cause = Some("no matching row in const table");
        }
        Ok(())
    }

    /// `build_bitmap_for_nested_joins`
    fn build_bitmap_for_nested_joins(&mut self, nest: &[TableId], mut first_unused: u32) -> u32 {
        for &t in nest {
            let is_outer = self.r.lex[t].join_cond.is_some();
            let Some(nest) = &mut self.r.lex[t].nested_join else {
                continue;
            };
            (nest.nj_map, nest.nj_total, nest.nj_counter) = (0, 0, 0);
            if is_outer {
                nest.nj_map = 1 << first_unused;
                nest.nj_total = nest.tables.len() as u32;
                first_unused += 1;
            }
            let tables = nest.tables.clone();
            // The tables of a semijoin count one by one for the outer join around it.
            if self.r.lex[t].is_sj_nest()
                && let Some(upper) = self.r.lex[t].embedding
            {
                self.r.lex[upper].nested_join.as_mut().unwrap().nj_total += tables.len() as u32 - 1;
            }
            first_unused = self.build_bitmap_for_nested_joins(&tables, first_unused);
        }
        first_unused
    }

    /// The nests around a table, from the inside out.
    pub(crate) fn embeddings(&self, table: TableId) -> Vec<TableId> {
        std::iter::successors(self.r.lex[table].embedding, |&t| self.r.lex[t].embedding).collect()
    }

    pub(crate) fn init_planner_arrays(&mut self) -> Result<(), Reported> {
        let nest = self.r.lex[self.block].table_nest.clone();
        self.build_bitmap_for_nested_joins(&nest, 0);
        for (i, table) in self.r.lex[self.block].leaf_tables.clone().into_iter().enumerate() {
            let flags = HA_STATUS_VARIABLE | HA_STATUS_NO_LOCK | HA_STATUS_CONST_WHEN_UPDATED;
            let open = &mut self.r.tables[table];
            open.nullable = self.r.lex[table].nullable;
            // A temporary table that is not made yet has nothing to tell.
            if open.created
                && let Err(e) = open.info(self.r.thd, flags)
            {
                return Err(open.print_error(self.r.thd, e));
            }
            let mut stats_records = open.file.stats().records;
            let t = &self.r.lex[table];
            if let Some(expression) = t.derived.filter(|_| t.uses_materialization()) {
                stats_records = self.r.lex[expression].estimated_rowcount;
            } else if t.table_function.is_some() {
                stats_records = PLACEHOLDER_TABLE_ROW_ESTIMATE;
            } else if t.is_recursive_reference {
                let own = self.r.lex[self.block].master.expect("it is part of a query");
                stats_records = self.r.lex[own].estimated_rowcount.max(PLACEHOLDER_TABLE_ROW_ESTIMATE);
            }
            self.j.all_table_map |= t.map;
            let mut tab = JoinTab {
                table: Some(table),
                is_table_ref: true,
                idx: i,
                stats_records,
                dependent: t.dep_tables,
                join_cond_ref: Some(table),
                ..Default::default()
            };
            let embeddings = self.embeddings(table);
            if !embeddings.is_empty() || t.join_cond.is_some() {
                for &e in &embeddings {
                    tab.embedding_map |= self.r.lex[e].nested_join.as_ref().unwrap().nj_map;
                    tab.dependent |= self.r.lex[e].dep_tables;
                }
            }
            if let Some(own) = self.r.lex[self.block].recursive_reference.filter(|&own| own != table) {
                // The recursive table has to be the first.
                tab.dependent |= self.r.lex[own].map;
            }
            self.j.tabs.push(tab);
            self.j.best_ref.push(i);
            self.j.map2table.push(i);
        }
        self.j.tables = self.j.tabs.len();
        self.j.primary_tables = self.j.tables;
        self.j.positions = vec![Position::default(); self.j.tables];
        self.j.best_positions = self.j.positions.clone();
        Ok(())
    }

    /// `propagate_dependencies`; `false`: a table depends on itself.
    pub(crate) fn propagate_dependencies(&mut self) -> bool {
        for _ in 0..self.j.tabs.len() {
            for i in 0..self.j.tabs.len() {
                let (map, dependent) = (self.map_of(i), self.j.tabs[i].dependent);
                for tab in &mut self.j.tabs {
                    if tab.dependent & map != 0 {
                        tab.dependent |= dependent;
                    }
                }
            }
        }
        (0..self.j.tabs.len()).all(|i| self.j.tabs[i].dependent & self.map_of(i) == 0)
    }

    pub(crate) fn map_of(&self, tab: usize) -> TableMap {
        match self.j.tabs[tab].table {
            Some(table) if self.j.tabs[tab].is_table_ref => self.r.lex[table].map,
            _ => 0,
        }
    }

    pub(crate) fn join_cond(&self, tab: usize) -> Option<ItemId> {
        self.r.lex[self.j.tabs[tab].join_cond_ref?].join_cond
    }

    /// `stats.records`
    pub(crate) fn stats_records(&self, tab: usize) -> u64 {
        self.j.tabs[tab].stats_records
    }

    fn records_are_exact(&self, tab: usize) -> bool {
        self.r.tables[self.j.tabs[tab].table()].state.cached_table_flags & HA_STATS_RECORDS_IS_EXACT != 0
    }

    /// `mark_const_table`: the table is read now, and first in the plan.
    fn mark_const_table(&mut self, tab: usize, key: Option<usize>) {
        self.place_const_table(tab, key);
        self.make_items_const(tab);
    }

    /// Puts the table before those that are no constants.
    fn place_const_table(&mut self, tab: usize, key: Option<usize>) {
        let n = self.j.const_tables;
        self.j.positions[n] = Position {
            tab,
            key,
            rows_fetched: 1.0,
            filter_effect: 1.0,
            prefix_rowcount: 1.0,
            ..Default::default()
        };
        let at = self.j.best_ref.iter().position(|&t| t == tab).unwrap();
        self.j.best_ref[n..=at].rotate_right(1);
        self.j.tabs[tab].join_type = if key.is_some() {
            JoinType::Const
        } else {
            JoinType::System
        };
        self.j.const_table_map |= self.map_of(tab);
        self.j.const_tables += 1;
    }

    /// `TABLE::const_table`, which `Item_field::used_tables` asks: its columns can be evaluated from now on.
    fn make_items_const(&mut self, tab: usize) {
        let table = self.j.tabs[tab].table;
        for id in (0..self.r.items.len()).map(ItemId) {
            let item = &mut self.r.items[id];
            if matches!(&item.kind, ItemKind::Field(f) if f.table == table && f.ident.depended_from.is_none()) {
                item.base.used_tables = 0;
                item.base.not_null_tables = 0;
            }
        }
        if let Some(cond) = self.j.where_cond {
            self.r.items.update_used_tables(cond);
        }
        for i in 0..self.r.lex.table_refs.len() {
            if let Some(cond) = self.r.lex.table_refs[i].join_cond {
                self.r.items.update_used_tables(cond);
            }
        }
        for i in 0..self.j.keyuses.len() {
            let val = self.j.keyuses[i].val;
            self.r.items.update_used_tables(val);
        }
    }

    /// `extract_const_tables`: tables with one row or none.
    fn extract_const_tables(&mut self) -> Result<(), Reported> {
        for tab in 0..self.j.tabs.len() {
            let table = self.j.tabs[tab].table();
            // `all_partitions_pruned_away`: it is as good as empty.
            let is_pruned_away =
                (self.r.tables[table].part_info.as_ref()).is_some_and(|p| p.read_partitions.iter().next().is_none());
            if !(self.records_are_exact(tab) || is_pruned_away)
                || self.r.lex[table].fulltext_searched
                || !self.embeddings(table).is_empty()
            {
                continue;
            }
            let records = if is_pruned_away { 0 } else { self.stats_records(tab) };
            let is_const = if self.join_cond(tab).is_some() {
                records == 0
            } else {
                (self.r.tables[table].share.system || records <= 1) && self.j.tabs[tab].dependent == 0
            };
            if is_const {
                self.place_const_table(tab, None);
            }
        }
        for n in 0..self.j.const_tables {
            let tab = self.j.positions[n].tab;
            // Not before its row is read: a column of another table may be compared with it.
            self.make_items_const(tab);
            if self.join_read_const_table(tab, n)? {
                self.j.found_const_table_map |= self.map_of(tab);
                let table = self.j.tabs[tab].table();
                self.r.lex[table].optimized_away = true;
            }
        }
        Ok(())
    }

    /// `extract_func_dependent_tables`: tables of which a unique key with constant values gives one row at most.
    fn extract_func_dependent_tables(&mut self) -> Result<(), Reported> {
        'again: loop {
            let (mut ref_changed, mut found_ref) = (false, 0);
            let mut at = self.j.const_tables;
            while at < self.j.tabs.len() {
                let tab = self.j.best_ref[at];
                at += 1;
                let table = self.j.tabs[tab].table();
                let has_join_cond = self.join_cond(tab).is_some();
                let nested = !self.embeddings(table).is_empty();
                let first = self.j.tabs[tab].keyuse;
                if let Some(first) = first.filter(|_| has_join_cond && self.j.tabs[tab].embedding_map == 0) {
                    for i in self.uses_of(first) {
                        let u = self.j.keyuses[i].clone();
                        let used = self.r.items[u.val].base.used_tables;
                        if used & !self.j.const_table_map == 0
                            && u.null_rejecting
                            && self.r.eval_item(u.val, |cx| cx.is_null(u.val))??
                        {
                            self.r.tables[table].set_null_row();
                            self.j.found_const_table_map |= self.map_of(tab);
                            self.mark_const_table(tab, Some(i));
                            continue 'again;
                        }
                    }
                }
                let dependent = self.j.tabs[tab].dependent;
                if dependent != 0 {
                    if dependent & !self.j.const_table_map != 0 {
                        found_ref |= dependent;
                        continue;
                    }
                    if self.stats_records(tab) <= 1 && self.records_are_exact(tab) && !nested {
                        self.mark_const_table(tab, None);
                        if self.join_read_const_table(tab, self.j.const_tables - 1)? {
                            self.j.found_const_table_map |= self.map_of(tab);
                        }
                        continue;
                    }
                }
                // The rows of a derived table are not there yet.
                let Some(first) = first.filter(|_| self.r.tables[table].created) else {
                    continue;
                };
                // Its ON condition cannot be tested before the tables it names are known.
                if let Some(cond) = self.join_cond(tab) {
                    let known = self.j.const_table_map | self.map_of(tab) | PSEUDO_TABLE_BITS;
                    let unknown = self.r.items[cond].base.used_tables & !known;
                    if unknown != 0 {
                        found_ref |= unknown;
                        continue;
                    }
                }
                let uses: Vec<usize> = self.uses_of(first).collect();
                let share = self.r.tables[table].share.clone();
                let by_key = uses.chunk_by(|&a, &b| self.j.keyuses[a].key == self.j.keyuses[b].key);
                for uses in by_key.map(<[_]>::to_vec).collect::<Vec<_>>() {
                    let key = self.j.keyuses[uses[0]].key;
                    self.j.tabs[tab].keys |= 1 << key;
                    let (mut refs, mut const_ref, mut eq_part) = (0, 0u64, 0u64);
                    for &i in &uses {
                        let u = &self.j.keyuses[i];
                        if !matches!(self.kind(u.val), ItemKind::Null) && u.optimize == 0 {
                            if u.used_tables & !self.j.found_const_table_map == 0 {
                                const_ref |= 1 << u.keypart;
                            } else {
                                refs |= u.used_tables;
                            }
                            eq_part |= 1 << u.keypart;
                        }
                    }
                    let info = &share.keys[key as usize];
                    let all_parts = make_prev_keypart_map(info.user_defined_key_parts.into());
                    let blocked = self.r.tables[table].state.cached_table_flags & HA_BLOCK_CONST_TABLE != 0;
                    let runs_program = self.r.lex.is_explain && self.is_expensive(self.j.keyuses[uses[0]].val);
                    let searched = self.r.lex[table].fulltext_searched;
                    if eq_part & all_parts != all_parts || searched || nested || blocked || runs_program {
                        continue;
                    }
                    if info.flags & HA_NOSAME == 0 {
                        if const_ref == eq_part {
                            self.j.tabs[tab].const_keys |= 1 << key;
                        }
                    } else if const_ref == eq_part {
                        ref_changed = true;
                        self.mark_const_table(tab, Some(uses[0]));
                        let n = self.j.const_tables - 1;
                        self.j.tabs[tab].position = Some(self.j.positions[n].clone());
                        self.create_ref_for_key(tab, uses[0], self.j.found_const_table_map)?;
                        if self.join_read_const_table(tab, n)? {
                            self.j.found_const_table_map |= self.map_of(tab);
                        }
                        break;
                    } else {
                        found_ref |= refs;
                    }
                }
            }
            if self.j.const_table_map & found_ref == 0 || !ref_changed {
                return Ok(());
            }
        }
    }

    /// `join_read_const_table`: reads the one row; `false`: there is none.
    fn join_read_const_table(&mut self, tab: usize, position: usize) -> Result<bool, Reported> {
        let table = self.j.tabs[tab].table();
        let found = if self.j.tabs[tab].join_type == JoinType::System {
            self.read_const(tab, None)?
        } else {
            let key = self.j.tabs[tab].lookup.key.unwrap();
            if self.r.lex[table].covering_keys >> key & 1 != 0 {
                self.r.tables[table].set_keyread(true);
                self.j.tabs[tab].index = key;
            }
            let found = self.read_const(tab, Some(key));
            self.r.tables[table].set_keyread(false);
            found?
        };
        if !found {
            let p = &mut self.j.positions[position];
            (p.filter_effect, p.rows_fetched, p.prefix_rowcount, p.ref_depend_map) = (1.0, 0.0, 0.0, 0);
            if !self.r.lex[table].outer_join {
                return Ok(false);
            }
        }
        if let Some(cond) = self.join_cond(tab)
            && !self.r.tables[table].null_row
        {
            let holds = self.r.eval_item(cond, |cx| cx.val_int(cond))??.unwrap_or(0) != 0;
            self.r.thd.check_error()?;
            if !holds {
                self.r.tables[table].set_null_row();
            }
        }
        if let Some(cond) = self.j.where_cond {
            self.update_const_equal_items(cond)?;
        }
        for i in 0..self.r.lex.table_refs.len() {
            if let Some(cond) = self.r.lex.table_refs[i].join_cond {
                self.update_const_equal_items(cond)?;
            }
        }
        // With a row of NULLs it is found as well, in an outer join.
        Ok(true)
    }

    /// `read_system`, `read_const`
    fn read_const(&mut self, tab: usize, key: Option<u32>) -> Result<bool, Reported> {
        let id = self.j.tabs[tab].table();
        let mut lookup = std::mem::take(&mut self.j.tabs[tab].lookup);
        let read = match key {
            None => {
                let table = &mut self.r.tables[id];
                table.ha_rnd_init(self.r.thd, true).and_then(|()| {
                    loop {
                        match table.ha_rnd_next(self.r.thd) {
                            Err(HaError::RECORD_DELETED) => {}
                            read => break read,
                        }
                    }
                })
            }
            Some(key) => {
                let possible = self.r.eval(|cx| crate::iterators::construct_lookup(cx, &mut lookup))?;
                if possible {
                    let table = &mut self.r.tables[id];
                    let parts = make_prev_keypart_map(lookup.key_parts);
                    table.ha_index_init(self.r.thd, key, false).and_then(|()| {
                        let info = &table.share.clone().keys[key as usize];
                        let range = info.range(&lookup.key_buff.buf, parts, RkeyFunction::ReadKeyExact);
                        table.ha_index_read(self.r.thd, range)
                    })
                } else {
                    Err(HaError::KEY_NOT_FOUND)
                }
            }
        };
        self.j.tabs[tab].lookup = lookup;
        let table = &mut self.r.tables[id];
        let _ = table.ha_index_or_rnd_end();
        match read {
            Ok(()) => {
                table.store_record();
                Ok(true)
            }
            Err(HaError::KEY_NOT_FOUND | HaError::END_OF_FILE) => {
                table.set_no_row();
                table.restore_default_values();
                table.set_null_row();
                Ok(false)
            }
            Err(e) => Err(table.print_error(self.r.thd, e)),
        }
    }

    /// `update_const_equal_items`: the columns of a table that was read are constants now.
    fn update_const_equal_items(&mut self, cond: ItemId) -> Result<(), Reported> {
        if let ItemKind::Cond(c) = self.kind(cond) {
            for item in c.list.clone() {
                self.update_const_equal_items(item)?;
            }
            self.r.items.gather_used_tables(cond);
        } else if self.functype(cond) == Some(Functype::MultiEq) {
            let had_const = self.multi_eq(cond).1.is_some();
            self.multi_eq_update_const(cond)?;
            if !had_const && self.multi_eq(cond).1.is_some() {
                for field in self.multi_eq(cond).0.to_vec() {
                    let (table, index) = self.field_pos(field);
                    let field = &self.r.tables[table].share.fields[index as usize];
                    let possible = field.key_start & self.r.lex[table].keys_in_use_for_query;
                    let Some(tab) = self.tab_of(table) else {
                        continue;
                    };
                    self.j.tabs[tab].const_keys |= possible;
                    self.j.tabs[tab].keys |= possible;
                    let Some(first) = self.j.tabs[tab].keyuse else {
                        continue;
                    };
                    let share = self.r.tables[table].share.clone();
                    for i in self.uses_of(first) {
                        let (key, part) = (self.j.keyuses[i].key, self.j.keyuses[i].keypart);
                        let of_key = share.keys[key as usize].key_part.get(part as usize);
                        if possible >> key & 1 != 0 && of_key.is_some_and(|p| p.field_index == index) {
                            self.j.tabs[tab].set_const_key_part(key, part);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// `estimate_rowcount`
    fn estimate_rowcount(&mut self) -> Result<(), Reported> {
        for tab in 0..self.j.tabs.len() {
            let table = self.j.tabs[tab].table();
            let open = &self.r.tables[table];
            if matches!(self.j.tabs[tab].join_type, JoinType::System | JoinType::Const) {
                let seek = open.page_read_cost(1.0);
                let t = &mut self.j.tabs[tab];
                (t.records, t.found_records, t.worst_seeks, t.read_time) = (1, 1, seek, seek);
                continue;
            }
            let records = self.j.tabs[tab].stats_records;
            let scan = open.scan_cost_with(records);
            // `find_worst_seeks`
            let worst = open.page_read_cost(records as f64 / 10.0).min(scan * 3.0);
            let worst = worst.max(open.page_read_cost(2.0));
            let t = &mut self.j.tabs[tab];
            (t.records, t.found_records, t.worst_seeks, t.read_time) = (records, records, worst, scan);
            self.j.tabs[tab].quick.condition_rows = records;
            let is_inner = self.r.lex.is_inner_table_of_outer_join(table);
            let mut is_false = false;
            self.add_loose_index_scan_keys(tab);
            if self.j.tabs[tab].const_keys | self.j.tabs[tab].skip_scan_keys != 0 {
                let of_nest = || {
                    let nests = [table].into_iter().chain(self.embeddings(table));
                    nests.into_iter().find_map(|t| self.r.lex[t].join_cond)
                };
                let cond = if is_inner { of_nest() } else { self.j.where_cond };
                let sorted = self.j.select_distinct || !self.j.order.is_empty() || !self.j.group_list.is_empty();
                let limit = if sorted {
                    u64::MAX
                } else {
                    self.r.lex[self.expression].select_limit_cnt
                };
                match self.get_quick_record_count(tab, limit, cond)? {
                    RangeResult::Impossible => {
                        self.j.tabs[tab].impossible_range = true;
                        self.j.tabs[tab].found_records = 0;
                        self.j.tabs[tab].read_time = 0.0;
                        is_false = true;
                    }
                    RangeResult::None => {}
                    RangeResult::Path(path) => {
                        let t = &mut self.j.tabs[tab];
                        (t.found_records, t.read_time) = (path.num_output_rows as u64, path.cost);
                        t.range_scan = Some(path);
                    }
                }
            } else if let Some(cond) = self.join_cond(tab) {
                is_false = self.r.items[cond].base.const_item()
                    && self.r.eval_item(cond, |cx| cx.val_int(cond))??.unwrap_or(0) == 0;
            }
            if is_false && (!is_inner || self.r.lex[table].embedding.is_none()) {
                self.mark_const_table(tab, None);
                self.j.tabs[tab].join_type = JoinType::Const;
                if self.join_cond(tab).is_some() {
                    self.j.found_const_table_map |= self.map_of(tab);
                    self.r.tables[table].set_null_row();
                }
            }
        }
        Ok(())
    }

    /// `add_loose_index_scan_and_skip_scan_keys`: keys that have all columns of GROUP BY or DISTINCT might give one row for each group.
    fn add_loose_index_scan_keys(&mut self, tab: usize) {
        let of_distinct = self.with_ranges(None, |ranges| ranges.is_indexed_agg_distinct());
        let (table, map) = (self.j.tabs[tab].table(), self.map_of(tab));
        if let Some(cond) = self.j.where_cond
            && self.r.lex[self.block].original_tables_map == 1
            && map == 1
            && self.j.group_list.is_empty()
            && of_distinct.is_none()
            && !self.j.select_distinct
        {
            let is_wanted = self
                .r
                .lex
                .hint_table_state(self.r.thd, table, OptHints::SkipScan, OPTIMIZER_SKIP_SCAN);
            if is_wanted || !self.r.lex.has_hint_for_all_keys(table, OptHints::SkipScan) {
                self.j.tabs[tab].skip_scan_keys = self.keys_with_columns_of(&[cond], table).unwrap_or(!0);
            }
            return;
        }
        let roots: Vec<ItemId> = if !self.j.group_list.is_empty() {
            self.j.group_list.iter().map(|g| self.r.items.slot(g.item)).collect()
        } else if self.j.select_distinct {
            self.r.lex.visible_fields(self.r.items, self.block)
        } else if let Some(columns) = of_distinct {
            columns
        } else {
            return;
        };
        if let Some(mut keys) = self.keys_with_columns_of(&roots, table) {
            let usable = &self.r.lex[table];
            keys &= usable.keys_in_use_for_query | usable.keys_in_use_for_group_by;
            let t = &mut self.j.tabs[tab];
            t.const_keys |= keys;
            t.keys |= keys;
        }
    }

    /// The keys that have all columns in these expressions; `None` if there are no columns.
    fn keys_with_columns_of(&self, roots: &[ItemId], table: TableId) -> Option<u64> {
        let share = &self.r.tables[table].share;
        let (mut keys, mut has_fields) = (!0, false);
        for &root in roots {
            self.r.items.walk(root, Walk::Postfix, &mut |items, id| {
                if let ItemKind::Field(f) = &items[id].kind {
                    has_fields = true;
                    keys &= match f.table == Some(table) && f.ident.depended_from.is_none() {
                        true => share.fields[f.field_index as usize].part_of_key,
                        false => 0,
                    };
                }
                false
            });
        }
        has_fields.then_some(keys)
    }

    fn optimize_keyuse(&mut self) {
        for i in 0..self.j.keyuses.len() {
            let used = self.j.keyuses[i].used_tables;
            let map = used & !(self.j.const_table_map | PSEUDO_TABLE_BITS);
            let mut rows = u64::MAX;
            if map.count_ones() == 1 {
                rows = self.stats_records(map.trailing_zeros() as usize).max(100);
            }
            if used == OUTER_REF_TABLE_BIT {
                rows = 1;
            }
            self.j.keyuses[i].ref_table_rows = rows;
        }
    }

    /// `get_best_combination`: the tables in the order of the plan, and what follows from it.
    fn get_best_combination(&mut self) -> Result<(), Reported> {
        let has_materialized = self.j.best_positions.iter().any(|p| p.sj_strategy.is_materialize());
        if has_materialized {
            self.place_materialized_semijoins()?;
        }
        for i in 0..self.j.tables {
            let position = self.j.best_positions[i].clone();
            let tab = position.tab;
            self.j.best_ref[i] = tab;
            let t = &mut self.j.tabs[tab];
            t.idx = i;
            if position.sj_strategy == SjStrategy::LooseScan
                && t.range_scan.is_some()
                && t.range_key() != position.loosescan_key
            {
                // Duplicates are told by the order of the other index.
                t.range_scan = None;
            }
            // INTERSECT and EXCEPT have no keys but their own.
            let is_scanned = self.r.tables[t.table()].set_op.is_some();
            if !matches!(t.join_type, JoinType::Const | JoinType::System) {
                t.join_type = if is_scanned {
                    JoinType::All
                } else if position.key.is_some() {
                    JoinType::Ref
                } else if let Some(range) = &t.range_scan {
                    calc_join_type(&range.kind)
                } else {
                    JoinType::All
                };
            }
            t.position = Some(position);
        }
        if has_materialized {
            self.update_equalities_for_sjm();
        }
        if !self.j.plan_is_const() {
            self.set_prefix_tables();
            self.adjust_access_methods();
        }
        if self.r.lex[self.block].outer_join != 0 {
            self.make_outerjoin_info();
        }
        Ok(())
    }

    /// `set_prefix_tables`
    fn set_prefix_tables(&mut self) {
        let mut current = self.j.const_table_map
            | if self.j.allow_outer_refs {
                OUTER_REF_TABLE_BIT
            } else {
                0
            };
        let (initial, mut previous) = (current, 0);
        let mut nest = None;
        for i in self.j.const_tables..self.j.tables {
            let tab = self.j.best_ref[i];
            let own = self.j.tabs[tab].materialized_in;
            if own != nest {
                // The tables of a semijoin that is put into a table see only each other.
                let before = self.j.best_ref[i - 1];
                self.j.tabs[before].add_prefix_tables(RAND_TABLE_BIT);
                (nest, current, previous) = (own, initial, 0);
            }
            current |= self.map_of(tab);
            self.j.tabs[tab].set_prefix_tables(current, previous);
            previous = current;
        }
        let last = self.j.best_ref[self.j.tables - 1];
        self.j.tabs[last].add_prefix_tables(RAND_TABLE_BIT);
    }

    /// `adjust_access_methods`: an index with all the columns is read instead of the table.
    fn adjust_access_methods(&mut self) {
        for i in self.j.const_tables..self.j.tables {
            let tab = self.j.best_ref[i];
            let table = self.j.tabs[tab].table();
            let covering = self.r.lex[table].keys_for_keyread();
            let is_filled = !self.r.lex[table].uses_materialization();
            if self.j.tabs[tab].join_type == JoinType::All && covering != 0 && is_filled {
                if self.j.tabs[tab].pos().sj_strategy != SjStrategy::LooseScan {
                    self.j.tabs[tab].index = find_shortest_key(&self.r.tables[table], covering);
                }
                self.j.tabs[tab].join_type = JoinType::IndexScan;
            } else if self.j.tabs[tab].join_type == JoinType::Ref {
                if self.can_switch_from_ref_to_range(tab) {
                    let t = &mut self.j.tabs[tab];
                    (t.join_type, t.use_quick) = (JoinType::Range, QuickType::Range);
                    t.pos_mut().filter_effect = COND_FILTER_STALE;
                } else {
                    self.j.tabs[tab].range_scan = None;
                }
            }
        }
    }

    /// `has_lateral`: a table is made again for each row of others, so that these cannot be gathered in a join buffer.
    pub(crate) fn has_lateral(&self) -> bool {
        let is_lateral = |&t: &TableId| {
            let query = self.r.lex[t].derived;
            query.is_some_and(|q| self.r.lex[q].m_lateral_deps != 0)
        };
        self.r.lex[self.block].leaf_tables.iter().any(is_lateral)
    }

    /// `can_switch_from_ref_to_range`: the range has the same key, with more of its parts, and the reference only constants.
    fn can_switch_from_ref_to_range(&self, tab: usize) -> bool {
        let range = self.j.tabs[tab].index_range();
        range.is_some_and(|range| self.range_uses_more_than_ref(tab, range))
    }

    /// Whether the keys of a range are longer than the constants that the table is looked up by.
    pub(crate) fn range_uses_more_than_ref(&self, tab: usize, range: &IndexRangeScan) -> bool {
        let t = &self.j.tabs[tab];
        let Some(first) = t.pos().key else {
            return false;
        };
        let u = &self.j.keyuses[first];
        if range.index != u.key {
            return false;
        }
        let uses = self
            .uses_of(first)
            .map(|i| &self.j.keyuses[i])
            .filter(|k| k.key == u.key);
        let taken: Vec<_> = uses.filter(|k| k.used_tables & !t.prefix_tables == 0).collect();
        let is_const = |k: &&KeyUse| k.used_tables & !(self.j.const_table_map | PSEUDO_TABLE_BITS) == 0;
        let or_null = |k: &&KeyUse| k.optimize & KEY_OPTIMIZE_REF_OR_NULL != 0;
        let parts = taken.iter().map(|k| k.keypart + 1).max().unwrap_or(0);
        taken.iter().all(is_const) && !taken.iter().any(or_null) && parts < range.num_used_key_parts
    }

    /// `make_join_query_block`: a table that is scanned may have a key that is of use once the tables before it are read, or for a small LIMIT;
    /// `false`: no row fulfils the condition.
    fn recheck_range(&mut self, i: usize, where_cond: Option<ItemId>, used_tables: TableMap) -> Result<bool, Reported> {
        let tab = self.j.best_ref[i];
        let t = &mut self.j.tabs[tab];
        if t.needed_reg != 0 || t.join_type == JoinType::Const {
            t.range_scan = None;
        }
        let is_scan = matches!(
            t.join_type,
            JoinType::All | JoinType::Range | JoinType::IndexMerge | JoinType::IndexScan
        );
        if !is_scan || t.use_quick == QuickType::Range {
            return Ok(true);
        }
        let t = &self.j.tabs[tab];
        let is_subquery = self.r.lex[self.expression].item.is_some();
        let depends = where_cond.is_some_and(|c| self.r.items[c].base.used_tables & OUTER_REF_TABLE_BIT != 0);
        let not_first = where_cond.is_some() && t.keys != t.const_keys && (i > 0 || is_subquery && depends);
        let limit = self.r.lex[self.expression].select_limit_cnt;
        let wanted = t.pos().rows_fetched * f64::from(t.pos().filter_effect);
        let low_limit =
            t.const_keys != 0 && i == self.j.const_tables && (limit as f64) < wanted && !self.j.calc_found_rows;
        let all_keys = t.keys | t.const_keys;
        let (mut keys_to_use, mut direction) = (all_keys, OrderDirection::NotRelevant);
        let mut recheck = (not_first || low_limit) && t.pos().sj_strategy != SjStrategy::LooseScan;
        if recheck && !not_first {
            match self.keys_for_low_limit(tab, keys_to_use, limit) {
                Some(found) => (keys_to_use, direction) = found,
                None => recheck = false,
            }
        }
        if recheck {
            let mut request = RangeRequest {
                tab,
                keys_to_use,
                prev_tables: used_tables & !self.map_of(tab),
                read_tables: 0,
                limit: if self.j.calc_found_rows { u64::MAX } else { limit },
                force_quick_range: false,
                direction,
            };
            let had_range = self.j.tabs[tab].range_scan.is_some();
            let (own, join_cond) = (self.j.tabs[tab].condition, self.join_cond(tab));
            let cond = self.and_conditions(own, join_cond);
            let mut result = self.test_quick_select(request, cond)?;
            if matches!(result, RangeResult::Impossible) && join_cond.is_some() {
                // It may be the condition of the outer join only that no row fulfils.
                (request.keys_to_use, request.direction) = (all_keys, OrderDirection::NotRelevant);
                result = self.test_quick_select(request, own)?;
            }
            self.j.tabs[tab].range_scan = match result {
                RangeResult::Impossible => return Ok(false),
                RangeResult::None => None,
                RangeResult::Path(path) => Some(path),
            };
            let t = &mut self.j.tabs[tab];
            if let Some(range) = &t.range_scan {
                t.join_type = calc_join_type(&range.kind);
            } else if had_range {
                t.join_type = JoinType::All;
            }
            if had_range || t.range_scan.is_some() {
                t.pos_mut().filter_effect = COND_FILTER_STALE;
            }
        }
        let t = &mut self.j.tabs[tab];
        if (t.quick.keys | t.needed_reg) & !t.checked_keys != 0 {
            t.keys |= t.quick.keys | t.needed_reg;
            let many = t.range_scan.as_ref().is_some_and(|r| r.num_output_rows >= 100.0);
            if t.needed_reg != 0 && (t.quick.keys == 0 || many) {
                if t.join_type != JoinType::All {
                    t.pos_mut().filter_effect = COND_FILTER_STALE;
                }
                (t.use_quick, t.join_type) = (QuickType::DynamicRange, JoinType::All);
            } else {
                t.use_quick = QuickType::Range;
            }
        }
        Ok(true)
    }

    /// `make_reverse`: reads the range backwards, if it can be. `used_key_parts`: more than the key has of its own are those of the primary key.
    pub(crate) fn make_reverse(&mut self, tab: usize, used_key_parts: u32) -> bool {
        if let Some(path) = &mut self.j.tabs[tab].range_scan
            && let AccessPathKind::IndexRangeScan(scan) = &mut path.kind
        {
            let key = &self.r.tables[scan.table].share.keys[scan.index as usize];
            scan.using_extended_key_parts = used_key_parts > key.user_defined_key_parts.into();
            scan.reverse = true;
            return true;
        }
        false
    }

    /// The part of `make_join_query_block` for a small LIMIT: the keys that a range is looked for again, and the order that it has to have.
    /// `None`: the access method stays.
    fn keys_for_low_limit(&mut self, tab: usize, usable: u64, limit: u64) -> Option<(u64, OrderDirection)> {
        let (list, table) = (self.j.order.clone(), self.j.tabs[tab].table());
        if let Some(key) = self.j.tabs[tab].range_key() {
            let order = self.test_if_order_by_key(&list, tab, key);
            let used = self.j.tabs[tab]
                .range_scan
                .as_ref()
                .map_or(0, |r| used_key_parts(&r.kind));
            if !order.skip_quick
                && (order.direction == 1
                    || order.direction == -1 && self.make_reverse(tab, order.used_key_parts.max(used)))
            {
                return None;
            }
        }
        let t = &self.r.lex[table];
        let (forced, of_order) = (t.force_index_order, t.keys_in_use_for_order_by);
        let prefers = self.r.thd.optimizer_switch(OPTIMIZER_SWITCH_PREFER_ORDERING_INDEX);
        if !prefers && !forced && self.j.tabs[tab].join_type != JoinType::All {
            return Some((usable, OrderDirection::NotRelevant));
        }
        let usable = if forced { usable & of_order } else { usable };
        let (key, direction) = self.cheaper_ordering(tab, Which::Order, &list, usable, limit)?;
        let direction = match direction {
            -1 => OrderDirection::Desc,
            _ => OrderDirection::Asc,
        };
        Some((1 << key, direction))
    }

    /// `make_outerjoin_info`: which tables of the plan are the first and the last of the inner side of each outer join.
    fn make_outerjoin_info(&mut self) {
        self.reset_nj_counters();
        for i in self.j.const_tables..self.j.tables {
            let tab = self.j.best_ref[i];
            let table = self.j.tabs[tab].table();
            // The inner tables of a materialized semijoin know nothing of the joins around it; its table stands for all of them there.
            let inner_of = self.j.tabs[tab].materialized_in;
            let embeddings = self.embeddings(table).into_iter().take_while(|&n| Some(n) != inner_of);
            let embeddings = embeddings.filter(|&n| self.r.lex[n].join_cond.is_some());
            let embeddings: Vec<TableId> = embeddings.collect();
            let exec = self.j.tabs[tab].sj_mat_exec.as_ref();
            let mut weight = exec.map_or(1, |e| {
                let nest = self.r.lex[e.sj_nest].nested_join.as_ref().unwrap();
                nest.tables.len() as u32
            });
            let first_nested = |o: &Self, nest: TableId| o.r.lex[nest].nested_join.as_ref().unwrap().first_nested;
            if self.r.lex[table].outer_join {
                let upper = embeddings.first().map(|&e| first_nested(self, e));
                let t = &mut self.j.tabs[tab];
                (t.first_inner, t.last_inner, t.first_upper) = (Some(i), Some(i), upper);
                t.join_cond_ref = Some(table);
                t.cond_equal = self.j.table_cond_equal.get(&table).copied();
            }
            for (n, &nest) in embeddings.iter().enumerate() {
                if self.r.lex[nest].join_cond.is_none() {
                    continue;
                }
                let upper = embeddings.get(n + 1).map(|&e| first_nested(self, e));
                let j = self.r.lex[nest].nested_join.as_mut().unwrap();
                if j.nj_counter == 0 {
                    j.first_nested = i;
                    let t = &mut self.j.tabs[tab];
                    t.join_cond_ref = Some(nest);
                    t.cond_equal = self.j.table_cond_equal.get(&nest).copied();
                    if upper.is_some() {
                        t.first_upper = upper;
                    }
                }
                self.j.tabs[tab].first_inner.get_or_insert(j.first_nested);
                j.nj_counter += std::mem::replace(&mut weight, 1);
                if j.nj_counter < j.nj_total {
                    break;
                }
                let first = self.j.best_ref[j.first_nested];
                self.j.tabs[first].last_inner = Some(i);
            }
        }
    }

    pub(crate) fn reset_nj_counters(&mut self) {
        for t in &mut self.r.lex.table_refs {
            if let Some(nest) = &mut t.nested_join {
                nest.nj_counter = 0;
            }
        }
    }

    /// `init_ref_access`, `update_depend_map`
    pub(crate) fn init_ref_access(&mut self) -> Result<(), Reported> {
        for i in self.j.const_tables..self.j.tables {
            let tab = self.j.best_ref[i];
            if self.j.tabs[tab].join_type == JoinType::Ref {
                let key = self.j.tabs[tab].pos().key.unwrap();
                self.create_ref_for_key(tab, key, self.j.tabs[tab].prefix_tables)?;
            }
        }
        for i in 0..self.j.tables {
            let tab = self.j.best_ref[i];
            let items = &self.r.items;
            let used = self.j.tabs[tab].lookup.items.iter();
            let used = used.fold(0, |all, &i| all | items[i].base.used_tables) & !PSEUDO_TABLE_BITS;
            self.j.tabs[tab].lookup.depend_map = used | self.depends_through(used);
        }
        Ok(())
    }

    /// The tables that those in `used` are looked up by.
    pub(crate) fn depends_through(&self, used: TableMap) -> TableMap {
        let tabs = (0..self.j.map2table.len()).filter(|t| used >> t & 1 != 0);
        tabs.fold(0, |all, t| all | self.j.tabs[self.j.map2table[t]].lookup.depend_map)
    }

    /// `add_not_null_conds`: a row whose column is NULL has no match in a table that is looked up by it.
    fn add_not_null_conds(&mut self) -> Result<(), Reported> {
        for i in self.j.const_tables..self.j.tables {
            let tab = self.j.best_ref[i];
            let t = &self.j.tabs[tab];
            let by_key = matches!(t.join_type, JoinType::Ref | JoinType::EqRef | JoinType::RefOrNull);
            if !by_key || self.r.lex[t.table()].nullable {
                continue;
            }
            let (items, null_rejecting) = (t.lookup.items.clone(), t.lookup.null_rejecting);
            for (part, item) in items.into_iter().enumerate() {
                let item = self.r.items.real_item(item);
                if null_rejecting >> part & 1 == 0
                    || !matches!(self.kind(item), ItemKind::Field(_))
                    || !self.r.items[item].base.nullable
                {
                    continue;
                }
                let Some(referred) = self.tab_of(self.field_pos(item).0) else {
                    continue;
                };
                if self.has_not_null_predicate(self.j.tabs[referred].condition, item) {
                    continue;
                }
                let mut not_null = self
                    .r
                    .items
                    .add(Item::func(Box::new(ItemFuncIsnull::new(true)), [item]));
                self.r.fix_fields(&mut not_null)?;
                self.and_with_condition(referred, Some(not_null));
            }
        }
        Ok(())
    }

    fn has_not_null_predicate(&self, cond: Option<ItemId>, field: ItemId) -> bool {
        let Some(cond) = cond else {
            return false;
        };
        match self.kind(cond) {
            ItemKind::Cond(c) if c.is_and => c.list.iter().any(|&c| self.has_not_null_predicate(Some(c), field)),
            ItemKind::Func(f) => f.imp.functype() == Functype::Isnotnull && f.args[0] == field,
            _ => false,
        }
    }

    pub(crate) fn and_with_condition(&mut self, tab: usize, cond: Option<ItemId>) {
        self.j.tabs[tab].condition = self.and_conditions(self.j.tabs[tab].condition, cond);
    }

    /// `make_join_query_block`: gives each table the part of WHERE that can be tested with its row; `false`: a constant part does not hold.
    pub(crate) fn make_join_query_block(&mut self) -> Result<bool, Reported> {
        self.add_not_null_conds()?;
        let cond = self.j.where_cond;
        if let Some(cond) = cond {
            self.r.items.update_used_tables(cond);
            if self.j.plan_is_const() && Some(self.expression) == self.r.lex.unit {
                self.j.const_table_map |= RAND_TABLE_BIT;
            }
            let mut const_cond = self.make_cond_for_table(cond, self.j.const_table_map, 0, true)?;
            for i in 0..self.j.const_tables {
                let own = self.j.tabs[self.j.best_ref[i]].condition;
                const_cond = self.and_conditions(const_cond, own);
            }
            if let Some(const_cond) = const_cond
                && self.evaluate_during_optimization(const_cond)
            {
                let holds = self.r.eval_item(const_cond, |cx| cx.val_int(const_cond))??.unwrap_or(0) != 0;
                self.r.thd.check_error()?;
                if !holds {
                    return Ok(false);
                }
                let used = self.r.items[cond].base.used_tables;
                if self.j.plan_is_const() && used & !self.j.const_table_map == 0 && !self.is_expensive(cond) {
                    self.j.where_cond = None;
                }
            }
        }
        for i in self.j.const_tables..self.j.tables {
            let tab = self.j.best_ref[i];
            let t = &self.j.tabs[tab];
            let (prefix, added, first_inner, own) = (t.prefix_tables, t.added_tables, t.first_inner, t.condition);
            let mut tmp = match cond {
                Some(cond) => self.make_cond_for_table(cond, prefix, added, false)?,
                None => None,
            };
            tmp = self.and_conditions(tmp, own);
            if tmp.is_none() && cond.is_some() && self.j.tabs[tab].range_scan.is_some() {
                // The range came from the condition of an outer join. Something has to be there to look for it again.
                tmp = Some(self.bool_item(true));
            }
            if let Some(c) = tmp {
                tmp = Some(self.add_found_match_trig_cond(first_inner, c, None));
            }
            self.j.tabs[tab].condition = tmp.filter(|_| cond.is_some());
            if (tmp.is_some() || cond.is_none() || first_inner.is_some())
                && self.j.tabs[tab].position.is_some()
                && !self.recheck_range(i, cond, prefix)?
            {
                return Ok(false);
            }
            self.attach_join_conditions(i)?;
        }
        Ok(true)
    }

    /// `add_found_match_trig_cond`: WHERE is not tested for an inner table before its outer join has found a match.
    fn add_found_match_trig_cond(&mut self, mut idx: Option<usize>, mut cond: ItemId, root: Option<usize>) -> ItemId {
        while let Some(i) = idx.filter(|_| idx != root) {
            cond = self.trig_cond(cond, i, TrigType::FoundMatch);
            idx = self.j.tabs[self.j.best_ref[i]].first_upper;
        }
        cond
    }

    /// `attach_join_conditions`: the ON conditions of the outer joins whose last inner table is number `last_tab`.
    fn attach_join_conditions(&mut self, last_tab: usize) -> Result<(), Reported> {
        let tab = self.j.best_ref[last_tab];
        let mut first_inner = self.j.tabs[tab].first_inner;
        while let Some(first) = first_inner {
            let t = self.j.best_ref[first];
            if self.j.tabs[t].last_inner != Some(last_tab) {
                break;
            }
            let join_cond = self.join_cond(t).expect("an outer join has a condition");
            if let Some(cond) = self.make_cond_for_table(join_cond, self.j.const_table_map, 0, false)? {
                let cond = self.trig_cond(cond, first, TrigType::IsNotNullCompl);
                self.and_with_condition(t, Some(cond));
            }
            for i in first..=last_tab {
                let inner = self.j.best_ref[i];
                let (mut prefix, mut added) = (self.j.tabs[inner].prefix_tables, self.j.tabs[inner].added_tables);
                if i == first {
                    added = prefix;
                }
                if i == last_tab {
                    prefix |= RAND_TABLE_BIT;
                    added |= RAND_TABLE_BIT;
                }
                let Some(cond) = self.make_cond_for_table(join_cond, prefix, added, false)? else {
                    continue;
                };
                let cond = self.add_found_match_trig_cond(self.j.tabs[inner].first_inner, cond, Some(first));
                let cond = self.trig_cond(cond, first, TrigType::IsNotNullCompl);
                self.and_with_condition(inner, Some(cond));
            }
            first_inner = self.j.tabs[t].first_upper;
        }
        // The inner tables of a semijoin that fill a table: the part of the ON condition that is about them only.
        if let Some(nest) = self.j.tabs[tab].materialized_in {
            let is_exec = |t: &JoinTab| t.sj_mat_exec.as_ref().is_some_and(|e| e.sj_nest == nest);
            let mat_tab = self.j.tabs.iter().position(is_exec).expect("the nest has a table");
            let exec = self.j.tabs[mat_tab].sj_mat_exec.clone().expect("just asked");
            let start = exec.inner_table_index;
            if start + exec.table_count == last_tab + 1 {
                let nests = [nest].into_iter().chain(self.embeddings(nest));
                let cond = nests.into_iter().find_map(|n| self.r.lex[n].join_cond);
                for i in start..=last_tab {
                    let inner = self.j.best_ref[i];
                    let (prefix, added) = (self.j.tabs[inner].prefix_tables, self.j.tabs[inner].added_tables);
                    if let Some(cond) = cond
                        && let Some(part) = self.make_cond_for_table(cond, prefix, added, false)?
                    {
                        self.and_with_condition(inner, Some(part));
                    }
                }
            }
        }
        let t = &self.j.tabs[tab];
        let table = t.table();
        let is_anti = self.r.lex[table].embedding.is_some_and(|e| self.r.lex[e].is_aj_nest());
        if is_anti && t.first_inner == Some(last_tab) && self.r.lex[table].join_cond.is_none() {
            // A row with a match is none of the result; the antijoin takes the place of this condition.
            let upper = t.first_upper;
            let never = self.bool_item(false);
            self.j.antijoin_conditions.push(never);
            let cond = self.add_found_match_trig_cond(Some(last_tab), never, upper);
            let cond = self.trig_cond(cond, last_tab, TrigType::IsNotNullCompl);
            self.and_with_condition(tab, Some(cond));
            self.j.not_exists_optimize.push(table);
        }
        Ok(())
    }

    /// `finalize_table_conditions`: without what looking a row up by its key has made sure of.
    pub(crate) fn finalize_table_conditions(&mut self) -> Result<(), Reported> {
        for i in self.j.const_tables..self.j.tables {
            let tab = self.j.best_ref[i];
            let Some(cond) = self.j.tabs[tab].condition else {
                continue;
            };
            let null_extended = self.r.lex[self.block].outer_join & !self.map_of(tab);
            let cond = self.reduce_cond_for_table(cond, null_extended)?;
            if let Some(cond) = cond {
                self.r.items.update_used_tables(cond);
            }
            self.j.tabs[tab].condition = match cond {
                Some(cond) => Some(self.cache_const_expr(cond)?),
                None => None,
            };
        }
        if let Some(having) = self.j.having_cond {
            self.j.having_cond = Some(self.cache_const_expr(having)?);
        }
        Ok(())
    }

    /// `cache_const_expr_analyzer`, `cache_const_expr_transformer`: a constant expression is computed once.
    fn cache_const_expr(&mut self, id: ItemId) -> Result<ItemId, Reported> {
        let item = &self.r.items[id];
        let real = &self.r.items[self.r.items.real_item(id)];
        let is_plain = item.basic_const_item()
            || self.functype(id) == Some(Functype::TrigCond)
            || real.basic_const_item()
            || matches!(
                real.kind,
                ItemKind::Field(_)
                    | ItemKind::Subselect(_)
                    | ItemKind::Row(_)
                    | ItemKind::Cache(_)
                    | ItemKind::Param(_)
            );
        if item.base.const_for_execution() && !is_plain {
            let cache = self.r.items.new_cache(id);
            return Ok(cache);
        }
        // What a MATCH searches for is evaluated once anyway.
        if matches!(item.kind, ItemKind::Subselect(_) | ItemKind::Ref(_) | ItemKind::Sum(_))
            || self.functype(id) == Some(Functype::Ft)
        {
            return Ok(id);
        }
        for (i, child) in self.args(id).into_iter().enumerate() {
            let new = self.cache_const_expr(child)?;
            if new != child {
                self.r.items.set_child(id, i, new);
            }
        }
        Ok(id)
    }

    /// `reduce_cond_for_table`
    fn reduce_cond_for_table(&mut self, cond: ItemId, mut null_extended: TableMap) -> Result<Option<ItemId>, Reported> {
        if let ItemKind::Cond(c) = self.kind(cond) {
            let is_and = c.is_and;
            let mut kept = Vec::with_capacity(c.list.len());
            for item in c.list.clone() {
                match self.reduce_cond_for_table(item, null_extended)? {
                    Some(item) => kept.push(item),
                    None if is_and => {}
                    None => return Ok(None),
                }
            }
            match kept[..] {
                [] => return Ok(None),
                [one] if is_and => return Ok(Some(one)),
                _ => {}
            }
            if let ItemKind::Cond(c) = &mut self.r.items[cond].kind {
                c.list = kept;
            }
            return Ok(Some(cond));
        }
        match self.functype(cond) {
            Some(Functype::TrigCond) => {
                let (idx, trig_type) = self.trigger(cond).unwrap();
                if trig_type == TrigType::FoundMatch {
                    let last = self.j.tabs[self.j.best_ref[idx]].last_inner.unwrap();
                    for i in idx..=last {
                        null_extended |= self.map_of(self.j.best_ref[i]);
                    }
                }
                let arg = self.args(cond)[0];
                let Some(new) = self.reduce_cond_for_table(arg, null_extended)? else {
                    return Ok(None);
                };
                self.r.items.set_child(cond, 0, new);
            }
            Some(Functype::Eq) => {
                let args = self.args(cond);
                let (left, right) = (self.r.items.real_item(args[0]), self.r.items.real_item(args[1]));
                for (field, other) in [(left, right), (right, left)] {
                    if matches!(self.kind(field), ItemKind::Field(_))
                        && self.r.items[field].base.used_tables & null_extended == 0
                        && self.test_if_ref(field, other)?
                    {
                        return Ok(None);
                    }
                }
            }
            _ => {}
        }
        Ok(Some(cond))
    }

    /// `test_if_ref`: every row that is looked up satisfies `field = other`.
    fn test_if_ref(&mut self, field: ItemId, other: ItemId) -> Result<bool, Reported> {
        if matches!(self.kind(field), ItemKind::Field(f) if f.ident.depended_from.is_some()) {
            return Ok(false);
        }
        let (table, index) = self.field_pos(field);
        let Some(tab) = self.tab_of(table) else {
            return Ok(false);
        };
        let t = &self.j.tabs[tab];
        if self.j.const_table_map & self.map_of(tab) != 0 || t.join_type == JoinType::RefOrNull {
            return Ok(false);
        }
        // `part_of_refkey`
        let Some(key) = t.lookup.key.filter(|_| !t.lookup.has_guarded_conds()) else {
            return Ok(false);
        };
        let share = self.r.tables[table].share.clone();
        let parts = share.keys[key as usize].key_part.iter().zip(&t.lookup.items);
        let mut own = parts.filter(|(p, _)| p.field_index == index && p.key_part_flag & HA_PART_KEY_SEG == 0);
        let Some((_, &item)) = own.next() else {
            return Ok(false);
        };
        if !self.r.items.eq(item, other) {
            return Ok(false);
        }
        let can_evaluate = self.r.items[other].base.const_for_execution() && self.evaluate_during_optimization(other);
        self.ref_lookup_subsumes_comparison((table, index), other, can_evaluate)
    }

    fn ref_lookup_subsumes_comparison(
        &mut self,
        (table, index): (TableId, u16),
        right: ItemId,
        can_evaluate: bool,
    ) -> Result<bool, Reported> {
        let share = self.r.tables[table].share.clone();
        let field = &share.fields[index as usize];
        let right = self.r.items.real_item(right);
        if let Some(other) = self.r.items.field_of(right) {
            return Ok(field.eq_def(other));
        }
        if let ItemKind::Cache(c) = self.kind(right) {
            // The equality came from the left operand of IN.
            return Ok(self.r.items.field_of(c.example).is_some_and(|of| of.eq_def(field)));
        }
        if !can_evaluate || self.r.items[right].base.nullable && self.r.eval_item(right, |cx| cx.is_null(right))?? {
            return Ok(false);
        }
        let field_type = field.field_type();
        let text = matches!(field_type, FieldType::String | FieldType::Varchar);
        if field_type == FieldType::String && field.charset.pad_attribute == strings::Pad::NoPad
            || text && field.is_binary()
            || field_type == FieldType::Float && field.dec > 0 && field.dec != DECIMAL_NOT_SPECIFIED
        {
            return Ok(false);
        }
        // `save_in_field_check_truncation`
        let is_decimal = self.r.items[right].result_type() == ItemResult::Decimal;
        let mut row = share.new_record();
        self.r.eval_item(right, |cx| {
            let status = cx.save_in_field_no_warnings(right, field, Place::Row(&mut row), true);
            cx.thd.check_error()?;
            if status != TypeConversionStatus::Ok {
                return Ok(false);
            }
            if is_decimal {
                let Some(value) = cx.val_decimal(right)? else {
                    return Ok(false);
                };
                let stored = field.val_decimal(cx.thd, &row)?;
                return Ok(mysys::my_decimal::my_decimal_cmp(&value, &stored).is_eq());
            }
            Ok(true)
        })?
    }

    /// A join buffer on an inner table of FirstMatch: only where the whole stretch has one (`setup_join_buffering`).
    fn firstmatch_allows_buffer(&self, i: usize) -> bool {
        let first = (self.j.const_tables..=i).rev().find(|&k| {
            let p = &self.j.best_positions[k];
            p.sj_strategy == SjStrategy::FirstMatch && i < k + p.n_sj_tables
        });
        // A row in the buffer has one mark for a match only, which an outer join needs, too.
        let of_outer_join = self.j.tabs[self.j.best_ref[i]].first_inner.is_some();
        first.is_none_or(|first| self.j.best_positions[first].n_sj_tables == 1 && !of_outer_join)
    }

    fn is_in_loose_scan(&self, i: usize) -> bool {
        (self.j.const_tables..=i).any(|k| {
            let p = &self.j.best_positions[k];
            p.sj_strategy == SjStrategy::LooseScan && i < k + p.n_sj_tables
        })
    }

    /// Whether the engine can read the keys of many rows at once.
    fn may_use_bka(&self, tab: usize) -> bool {
        let t = &self.j.tabs[tab];
        let (table, lookup) = (&self.r.lex[t.table()], &t.lookup);
        let Some(key) = lookup.key.filter(|_| lookup.key_parts > 0) else {
            return false;
        };
        let open = &self.r.tables[t.table()];
        // What `multi_range_read_info` is asked: ten keys with twenty rows, and a buffer of 4096 bytes.
        let (size, cost) = (4096, open.read_cost(key, 10.0, 20.0));
        let hints = self.r.lex.mrr_hints(self.r.thd, t.table(), key);
        self.r
            .lex
            .hint_table_state(self.r.thd, t.table(), OptHints::Bka, OPTIMIZER_SWITCH_BKA)
            && !table.uses_materialization()
            && table.covering_keys >> key & 1 == 0
            && choose_ds_mrr(self.r.thd, hints, open, key, 20, RANGE_INFO_SIZE, cost, size).is_some()
    }

    /// Whether the table is the first of a materialized semijoin nest.
    fn is_first_materialized(&self, i: usize) -> bool {
        let mut execs = self.j.tabs.iter().filter_map(|t| t.sj_mat_exec.as_ref());
        execs.any(|e| e.inner_table_index == i)
    }

    /// `setup_join_buffering`; `no_jbuf_after`: from this table on rows have to come in order.
    pub(crate) fn setup_join_buffering(&mut self, i: usize, no_jbuf_after: usize) {
        let tab = self.j.best_ref[i];
        self.j.tabs[tab].use_join_cache = JoinCache::None;
        if i == self.j.const_tables || self.has_lateral() {
            return;
        }
        let buffered = |o: &Self, i: usize| o.j.tabs[o.j.best_ref[i]].use_join_cache != JoinCache::None;
        let t = &self.j.tabs[tab];
        let is_lateral_function = self.r.lex[t.table()].table_function.is_some() && t.dependent != 0;
        let cache = match t.join_type {
            JoinType::All | JoinType::IndexScan | JoinType::Range | JoinType::IndexMerge => JoinCache::Bnl,
            JoinType::System | JoinType::Const | JoinType::Ref | JoinType::EqRef => JoinCache::Bka,
            _ => JoinCache::None,
        };
        let possible = match cache {
            JoinCache::Bnl => self
                .r
                .lex
                .hint_table_state(self.r.thd, t.table(), OptHints::Bnl, OPTIMIZER_SWITCH_BNL),
            JoinCache::Bka => self.may_use_bka(tab),
            JoinCache::None => false,
        } && !is_lateral_function
            && !t.lookup.has_guarded_conds()
            && t.use_quick != QuickType::DynamicRange
            && i <= no_jbuf_after
            && !self.is_first_materialized(i)
            && self.firstmatch_allows_buffer(i)
            && !self.is_in_loose_scan(i)
            && t.first_inner.is_none_or(|f| f == i || buffered(self, f))
            && t.first_upper.is_none_or(|f| buffered(self, f));
        if possible {
            self.j.tabs[tab].use_join_cache = cache;
            return;
        }
        // `revise_cache_usage`: the tables of the same outer join before it do not, either.
        let (mut first_inner, mut end) = (self.j.tabs[tab].first_inner, i);
        while let Some(first) = first_inner {
            for k in first..end {
                let other = self.j.best_ref[k];
                self.j.tabs[other].use_join_cache = JoinCache::None;
            }
            end = first;
            first_inner = self.j.tabs[self.j.best_ref[first]].first_upper;
        }
    }

    /// `make_join_readinfo`: the last touches to the access methods, with the numbers of rows that EXPLAIN shows.
    pub(crate) fn make_join_readinfo(&mut self) {
        let j = &self.j;
        let prep_for_pos =
            j.need_tmp_before_win || j.select_distinct || !j.group_list.is_empty() || !j.order.is_empty();
        for i in self.j.const_tables..self.j.tables {
            let tab = self.j.best_ref[i];
            let table = self.j.tabs[tab].table();
            if prep_for_pos {
                self.r.tables[table].prepare_for_position();
            }
            match self.j.tabs[tab].use_join_cache {
                JoinCache::None => {}
                JoinCache::Bnl => self.j.tabs[tab].op_type = OpType::Bnl,
                JoinCache::Bka => self.j.tabs[tab].op_type = OpType::Bka,
            }
            let filter = self.j.tabs[tab].pos().filter_effect;
            match self.j.tabs[tab].join_type {
                JoinType::EqRef | JoinType::RefOrNull | JoinType::Ref => {
                    let key = self.j.tabs[tab].lookup.key.unwrap();
                    if self.r.lex[table].keys_for_keyread() >> key & 1 != 0 {
                        self.r.tables[table].set_keyread(true);
                    } else if let Some(pushed) = self.push_index_cond(tab, key) {
                        self.j.tabs[tab].lookup.index_condition = Some(pushed);
                        self.j.tabs[tab].lookup.disable_cache = true;
                    }
                }
                JoinType::Ft if self.fts_index_access(tab) => {
                    self.r.tables[table].set_keyread(true);
                    self.r.lex[table].covering_keys |= 1 << self.j.tabs[tab].lookup.key.expect("it has an index");
                }
                JoinType::Range if self.j.tabs[tab].use_quick != QuickType::DynamicRange => {
                    let key = self.j.tabs[tab].index_range().map(|r| r.index);
                    if let Some(key) = key.filter(|k| self.r.lex[table].keys_for_keyread() >> k & 1 == 0)
                        && let Some(pushed) = self.push_index_cond(tab, key)
                        && let Some(path) = &mut self.j.tabs[tab].range_scan
                        && let AccessPathKind::IndexRangeScan(scan) = &mut path.kind
                    {
                        scan.index_condition = Some(pushed);
                    }
                }
                _ => {}
            }
            // What the access method reads is shown, and the part of the condition that the plan took into account before is moved to the filter.
            let records = match self.j.tabs[tab].join_type {
                JoinType::All | JoinType::IndexScan if self.j.tabs[tab].sj_mat_exec.is_none() => {
                    Some(self.stats_records(tab) as f64)
                }
                JoinType::Range | JoinType::IndexMerge => {
                    self.j.tabs[tab].range_scan.as_ref().map(|r| r.num_output_rows)
                }
                _ => None,
            };
            match records {
                Some(records) if filter != COND_FILTER_STALE_NO_CONST => {
                    let p = self.j.tabs[tab].pos_mut();
                    let rows = std::mem::replace(&mut p.rows_fetched, records);
                    if filter != COND_FILTER_STALE {
                        p.filter_effect = if records == 0.0 {
                            0.0
                        } else {
                            filter * (rows / records) as f32
                        };
                    }
                }
                _ => {}
            }
            if self.j.tabs[tab].pos().filter_effect <= COND_FILTER_STALE {
                let big_selects = self.r.thd.variables.option_bits & OPTION_BIG_SELECTS != 0;
                let t = &self.j.tabs[tab];
                let filter = if self.r.lex.is_explain || self.j.select_limit != HA_POS_ERROR && !big_selects {
                    let key = t.lookup.key.and(t.pos().key);
                    let before = t.prefix_tables & !self.map_of(tab);
                    let rows = t.pos().rows_fetched;
                    self.calculate_condition_filter(tab, key, before, rows, false)
                } else {
                    1.0
                };
                self.j.tabs[tab].pos_mut().filter_effect = filter;
            }
        }
    }
}

/// Index condition pushdown (sql/sql_select.cc).
impl Optimizer<'_, '_> {
    /// `push_index_cond`: gives the engine the part of a table's condition that needs the columns of the index only.
    fn push_index_cond(&mut self, tab: usize, key: u32) -> Option<ItemId> {
        let t = &self.j.tabs[tab];
        let (table, condition) = (t.table(), t.condition?);
        let open = &self.r.tables[table];
        let share = &open.share;
        let is_scan = !matches!(t.join_type, JoinType::Ref | JoinType::EqRef | JoinType::RefOrNull);
        let other_tables_ok = !(is_scan && t.use_join_cache == JoinCache::Bnl);
        let has_virtual = share.keys[key as usize].key_part.iter().any(|p| {
            let field = &share.fields[p.field_index as usize];
            field.is_virtual_gcol()
        });
        let clustered = key == share.primary_key && open.file.primary_key_is_clustered();
        let changes_many = matches!(
            self.r.lex.sql_command,
            session::Sqlcom::UpdateMulti | session::Sqlcom::DeleteMulti
        );
        if t.reversed_access
            || has_virtual
            || clustered
            || changes_many
            || t.lookup.has_guarded_conds()
            || open.file.index_flags(share, key, 0, true) & HA_DO_INDEX_COND_PUSHDOWN == 0
            || !self.r.lex.hint_key_state(
                self.r.thd,
                table,
                key,
                OptHints::Icp,
                OPTIMIZER_SWITCH_INDEX_CONDITION_PUSHDOWN,
            )
        {
            return None;
        }
        let mut index_only = Vec::new();
        let pushed = self.make_cond_for_index(condition, table, key, other_tables_ok, &mut index_only)?;
        self.r.items.update_used_tables(pushed);
        let used = self.r.items[pushed].base.used_tables;
        if used & self.map_of(tab) == 0 {
            return None;
        }
        // With a join buffer the outer row is not at hand while the index is read.
        let of_others = used & !(self.map_of(tab) | self.j.const_table_map) != 0;
        let has_buffer = self.j.tabs[tab].use_join_cache != JoinCache::None;
        let refused = has_buffer && other_tables_ok && of_others || !self.r.tables[table].file.idx_cond_push(key);
        let mut remainder = self.make_cond_remainder(condition, true, &index_only);
        if refused {
            remainder = self.and_conditions(remainder, Some(pushed));
        }
        self.j.tabs[tab].condition = remainder;
        (!refused).then_some(pushed)
    }

    /// `make_cond_for_index`. `index_only`: what needs nothing but the index (`MARKER_ICP_COND_USES_INDEX_ONLY`).
    fn make_cond_for_index(
        &mut self,
        cond: ItemId,
        table: TableId,
        key: u32,
        other_tables_ok: bool,
        index_only: &mut Vec<ItemId>,
    ) -> Option<ItemId> {
        if let ItemKind::Cond(c) = self.kind(cond) {
            let (is_and, list) = (c.is_and, c.list.clone());
            let mut parts = Vec::new();
            for &item in &list {
                match self.make_cond_for_index(item, table, key, other_tables_ok, index_only) {
                    Some(part) => parts.push(part),
                    None if is_and => {}
                    None => return None,
                }
            }
            if list.iter().all(|i| index_only.contains(i)) {
                index_only.push(cond);
            }
            return match parts[..] {
                [] => None,
                [one] if is_and => Some(one),
                _ => Some(self.quick_cond(is_and, parts)),
            };
        }
        if !self.uses_index_fields_only(cond, table, key, other_tables_ok) {
            return None;
        }
        index_only.push(cond);
        Some(cond)
    }

    /// `make_cond_remainder`
    fn make_cond_remainder(&mut self, cond: ItemId, exclude_index: bool, index_only: &[ItemId]) -> Option<ItemId> {
        if exclude_index && index_only.contains(&cond) {
            return None;
        }
        let ItemKind::Cond(c) = self.kind(cond) else {
            return Some(cond);
        };
        let (is_and, list) = (c.is_and, c.list.clone());
        let mut parts = Vec::new();
        for item in list {
            parts.extend(self.make_cond_remainder(item, exclude_index && is_and, index_only));
        }
        match parts[..] {
            [] => None,
            [one] if is_and => Some(one),
            _ => Some(self.quick_cond(is_and, parts)),
        }
    }

    /// `uses_index_fields_only`
    fn uses_index_fields_only(&self, item: ItemId, table: TableId, key: u32, other_tables_ok: bool) -> bool {
        let all = |items: &[ItemId]| {
            let mut items = items.iter();
            items.all(|&i| self.uses_index_fields_only(i, table, key, other_tables_ok))
        };
        let base = &self.r.items[item].base;
        if base.has(PROP_STORED_PROGRAM | PROP_SUBQUERY) {
            return false;
        }
        if base.const_for_execution() {
            return true;
        }
        match self.kind(item) {
            ItemKind::Func(f) => {
                let trig = f.imp.as_any().downcast_ref::<ItemFuncTrigCond>();
                trig.is_none_or(|t| t.trig_type == TrigType::IsNotNullCompl)
                    && f.imp.functype() != Functype::DdInternal
                    && all(&f.args)
            }
            ItemKind::Cond(ItemCond { list, .. }) => all(list),
            ItemKind::Field(f) if f.table == Some(table) => {
                let field = &self.r.tables[table].share.fields[f.field_index as usize];
                field.part_of_key >> key & 1 != 0 && field.flags & BLOB_FLAG == 0
            }
            ItemKind::Field(_) => other_tables_ok,
            ItemKind::Ref(r) => self.uses_index_fields_only(self.r.items.ref_item(r), table, key, other_tables_ok),
            _ => false,
        }
    }
}

/// `find_shortest_key`
pub(crate) fn find_shortest_key(table: &Table, usable: u64) -> u32 {
    let primary = table.share.primary_key;
    let clustered = table.file.primary_key_is_clustered() && primary != MAX_KEY && usable >> primary & 1 != 0;
    let clustered = clustered.then_some(primary);
    let keys = (0..table.share.keys.len() as u32).filter(|&k| usable >> k & 1 != 0 && Some(k) != clustered);
    let best = keys.min_by_key(|&k| table.share.keys[k as usize].key_length);
    match (best, clustered) {
        (Some(k), Some(c))
            if usize::from(table.share.keys[k as usize].user_defined_key_parts) >= table.share.fields.len() =>
        {
            c
        }
        (best, clustered) => best.or(clustered).expect("a key is usable"),
    }
}
