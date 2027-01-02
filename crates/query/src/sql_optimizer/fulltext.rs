// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_optimizer.cc (add_ft_keys, JOIN::optimize_fts_query, fts_index_access, test_if_skip_sort_order,
// check_access_path_with_fts), sql/sql_select.cc (create_ref_for_key), sql/item_func.cc (Item_func_match::set_hints),
// sql/sql_base.cc (init_ftfuncs).

//! MATCH ... AGAINST in the plan: when its index gives the rows, and what the engine is told about what is wanted of it.

use super::{Conditions, HA_POS_ERROR, Optimizer, OrderedIndexUsage};
use crate::sql_opt_exec_shared::*;
use crate::sql_resolver::non_aggregated_matches;
use crate::{AccessPath, AccessPathKind, Order, OrderDirection, Resolver};
use errors::ER_NOT_SUPPORTED_YET;
use handler::{FT_BOOL, FT_NO_RANKING, FT_SORTED, FtOperation, HA_CAN_FULLTEXT_EXT, NO_SUCH_KEY, Record};
use item::*;
use session::Reported;

impl Resolver<'_> {
    /// `init_ftfuncs`: searches for what each MATCH of the block asks.
    pub fn init_ftfuncs(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        for id in self.lex[block].ftfunc_list.clone() {
            self.eval_item(id, |cx| cx.init_search(id))??;
        }
        Ok(())
    }

    /// Forgets what was found.
    pub fn close_ftfuncs(&mut self, block: QueryBlockId) {
        for &id in &self.lex[block].ftfunc_list {
            match_of(self.items, id).cleanup();
        }
    }
}

/// A MATCH that `id` is known to be.
fn match_of(items: &Items, id: ItemId) -> &ItemFuncMatch {
    items.as_match(id).expect("the caller looked")
}

impl Optimizer<'_, '_> {
    fn is_match(&self, id: ItemId) -> bool {
        self.r.items.is_function_of_type(id, Functype::Ft)
    }

    /// `add_ft_keys`: the MATCHes that every row has to fulfil can give the rows by their index. Tells the engine what the rank is compared with.
    /// `simple`: the condition is the whole of WHERE.
    pub(super) fn add_ft_keys(
        &mut self,
        uses: &mut Vec<KeyUse>,
        cond: ItemId,
        usable_tables: TableMap,
        simple: bool,
    ) -> Result<(), Reported> {
        if let ItemKind::Cond(c) = self.kind(cond) {
            if c.is_and {
                for item in c.list.clone() {
                    self.add_ft_keys(uses, item, usable_tables, false)?;
                }
            }
            return Ok(());
        }
        let Some(mut functype) = self.functype(cond) else {
            return Ok(());
        };
        let (mut func, mut args) = (cond, self.args(cond));
        if functype == Functype::Match {
            func = args[0];
            // It may be a reference.
            let Some(of) = self.functype(func) else {
                return Ok(());
            };
            (functype, args) = (of, self.args(func));
        }
        let mut found = None;
        if functype == Functype::Ft {
            found = Some((func, FtOperation::No, 0.0));
        } else if let [left, right] = args[..] {
            let sides = match functype {
                Functype::Ge => Some((left, right, FtOperation::Ge)),
                Functype::Gt => Some((left, right, FtOperation::Gt)),
                Functype::Le => Some((right, left, FtOperation::Ge)),
                Functype::Lt => Some((right, left, FtOperation::Gt)),
                _ => None,
            };
            if let Some((rank, value, op)) = sides
                && self.is_match(rank)
                && self.r.items[value].base.const_item()
            {
                let value = self.r.eval_item(value, |cx| cx.val_real(value))??.unwrap_or(0.0);
                // With less than that, rows that are not found fulfil the condition, too.
                if value > 0.0 || op == FtOperation::Gt && value >= 0.0 {
                    found = Some((rank, op, value));
                }
            }
        }
        let Some((id, op, value)) = found else {
            return Ok(());
        };
        let (master, func) = self.r.items.match_master(id);
        func.set_hints_op(op, value);
        let (key, Some(table)) = (func.key.get(), func.table_ref.get()) else {
            return Ok(());
        };
        let t = &self.r.lex[table];
        if key == NO_SUCH_KEY || usable_tables & t.map == 0 || t.keys_in_use_for_query >> key & 1 == 0 {
            return Ok(());
        }
        func.simple_expression.set(simple);
        let against = *self.args(master).last().expect("it searches for something");
        uses.push(KeyUse {
            table_ref: table,
            val: master,
            used_tables: self.r.items[against].base.used_tables,
            key,
            keypart: FT_KEYPART,
            optimize: 0,
            ref_table_rows: u64::MAX,
            null_rejecting: false,
            cond_guard: None,
            sj_pred_no: None,
            bound_keyparts: 0,
            fanout: 0.0,
            read_cost: 0.0,
        });
        if let Some(tab) = self.tab_of(table) {
            self.j.tabs[tab].keys |= 1 << key;
        }
        Ok(())
    }

    /// `create_ref_for_key` of a MATCH
    pub(super) fn create_ft_ref(&mut self, tab: usize, keyuse: usize) {
        let (func, key) = (self.j.keyuses[keyuse].val, self.j.keyuses[keyuse].key);
        let against = *self.args(func).last().expect("it searches for something");
        self.r.items.match_master(func).1.score_from_index_scan.set(true);
        let t = &mut self.j.tabs[tab];
        t.lookup = IndexLookup {
            key: Some(key),
            key_parts: 1,
            key_buff: Record::new(0, 0),
            key_copy: vec![None],
            items: vec![against],
            cond_guards: vec![None],
            ..Default::default()
        };
        (t.join_type, t.index, t.ft_func) = (JoinType::Ft, key, Some(func));
    }

    /// `Item_func_match::set_hints`. `no_cond`: the MATCH is not in WHERE.
    fn set_hints(&self, id: ItemId, flag: u32, limit: u64, no_cond: bool) {
        let func = match_of(self.r.items, id);
        let j = &self.j;
        if j.implicit_grouping || !j.group_list.is_empty() || j.select_distinct {
            // More rows are read than sent, and in no order.
            if flag & FT_NO_RANKING != 0 {
                func.set_hint_flag(FT_NO_RANKING);
            }
            return;
        }
        func.set_hint_flag(flag);
        if j.primary_tables == 1 && (no_cond || func.simple_expression.get()) {
            func.set_hint_limit(limit);
        }
    }

    /// `test_if_ft_index_order`: the MATCH that ORDER BY is about, if that is all, the best first.
    fn test_if_ft_index_order(&self, order: &[Order]) -> Option<ItemId> {
        let [one] = order else { return None };
        let item = self.r.items.slot(one.item);
        let by_rank = one.direction == OrderDirection::Desc && self.is_match(item);
        by_rank.then(|| self.r.items.match_master(item).0)
    }

    /// `JOIN::optimize_fts_query`
    pub(super) fn optimize_fts_query(&mut self) -> Result<(), Reported> {
        for i in self.j.const_tables..self.j.tables {
            let tab = self.j.best_ref[i];
            if self.j.tabs[tab].join_type != JoinType::Ft {
                continue;
            }
            let ft_func = self.j.tabs[tab].ft_func.expect("the plan has chosen it");
            let (items, map) = (&*self.r.items, self.map_of(tab));
            for &id in &self.r.lex[self.block].ftfunc_list {
                let func = match_of(items, id);
                let is_other = id != ft_func && func.master.get().is_none() && items[id].base.used_tables & map != 0;
                if is_other && func.can_skip_ranking() {
                    self.set_hints(id, FT_NO_RANKING, HA_POS_ERROR, false);
                }
            }
            let func = match_of(items, ft_func);
            let by_rank = || self.j.order.is_empty() || self.test_if_ft_index_order(&self.j.order) == Some(ft_func);
            if i == self.j.const_tables && func.hints.get().flags & FT_BOOL == 0 && by_rank() {
                self.set_hints(ft_func, FT_SORTED, self.j.select_limit, false);
            }
            if func.can_skip_ranking() {
                let limit = if self.j.order.is_empty() {
                    self.j.select_limit
                } else {
                    HA_POS_ERROR
                };
                self.set_hints(ft_func, FT_NO_RANKING, limit, false);
            }
        }
        self.r.init_ftfuncs(self.block)
    }

    /// `JOIN::fts_index_access`: nothing is read but the number of the document, which the result of the search has (`FTS_DOCID_IN_RESULT`).
    pub(super) fn fts_index_access(&self, tab: usize) -> bool {
        let open = &self.r.tables[self.j.tabs[tab].table()];
        let doc_id = open.fts_doc_id_field();
        let ordered = self.j.order.is_empty() || self.j.ordered_index_usage == OrderedIndexUsage::OrderBy;
        open.state.cached_table_flags & HA_CAN_FULLTEXT_EXT != 0
            && !self.j.grouped
            && ordered
            && open.read_set.iter().all(|i| Some(i) == doc_id.map(u32::from))
    }

    /// The part of `test_if_skip_sort_order` for ORDER BY the rank. An engine with `HA_CAN_FULLTEXT_EXT` sorts when the rows are first asked for
    /// (`FTS_ORDERED_RESULT`), so that it can still be told to.
    pub(super) fn skip_sort_by_ft_index(&mut self, tab: usize, select_limit: u64) -> Option<(bool, Option<u32>)> {
        if !self.j.simple_order {
            return None;
        }
        let ft_func = self.test_if_ft_index_order(&self.j.order)?;
        let func = match_of(self.r.items, ft_func);
        if func.ft_handler.borrow().is_none() {
            return None;
        }
        let t = &self.j.tabs[tab];
        if t.join_type == JoinType::Ft {
            let same = t.ft_func.is_some_and(|own| self.r.items.eq(ft_func, own));
            if same {
                self.set_hints(ft_func, FT_SORTED, select_limit, false);
            }
            return same.then_some((true, t.lookup.key));
        }
        if t.condition.is_some() || select_limit == HA_POS_ERROR || select_limit > func.get_count() {
            return None;
        }
        // No other row is wanted, so that it does not matter that the index has only those that it finds.
        let key = func.key.get();
        self.set_hints(ft_func, FT_SORTED, select_limit, true);
        func.score_from_index_scan.set(true);
        let t = &mut self.j.tabs[tab];
        (t.join_type, t.index, t.ft_func) = (JoinType::Ft, key, Some(ft_func));
        (t.lookup.key, t.lookup.key_parts) = (Some(key), 0);
        Some((true, Some(key)))
    }

    /// The tables whose MATCHes are in the select list, or were put there because another clause needs them
    /// (`contains_non_aggregated_fts`).
    pub(super) fn fulltext_tables(&self) -> Vec<TableId> {
        let mut found = Vec::new();
        if !self.r.lex[self.block].ftfunc_list.is_empty() {
            for &field in &self.j.fields {
                non_aggregated_matches(self.r.items, field, &mut found);
            }
        }
        let table = |id| match_of(self.r.items, id).table_ref.get();
        found.into_iter().filter_map(table).collect()
    }

    /// `JOIN::check_access_path_with_fts`: the rows of a rollup cannot have a rank that is computed after them.
    pub(super) fn check_access_path_with_fts(&mut self, root: &AccessPath) -> Result<(), Reported> {
        let tables = self.fulltext_tables();
        let (mut path, mut found) = (Some(root), false);
        while let Some(p) = path.filter(|_| !tables.is_empty()) {
            if let AccessPathKind::Aggregate(a) = &p.kind {
                let mut used = Vec::new();
                a.child.used_tables(&mut used);
                found |= used.iter().any(|t| tables.contains(t));
            }
            path = p.child();
        }
        if !found {
            return Ok(());
        }
        let what = "reading non-aggregated results of the MATCH full-text search function after GROUP BY WITH ROLLUP";
        Err(self.r.thd.my_error(ER_NOT_SUPPORTED_YET, &[what.into()]))
    }
}
