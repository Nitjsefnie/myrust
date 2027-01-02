// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_executor.cc (the creation of access paths).

//! From the order of the tables and their conditions to the tree of access paths.

use crate::Resolver;
use crate::access_path::TableFunctionPath;
use crate::access_path::*;
use crate::cost_model::CostModel;
use crate::iterators::{Filesort, Generation, HashJoinCondition, JoinKind, RANGE_INFO_SIZE};
use crate::opt_costmodel::{TableCosts, row_evaluate_cost};
use crate::sql_opt_exec_shared::*;
use crate::sql_optimizer::Conditions;
use crate::sql_optimizer::HA_POS_ERROR;
use crate::sql_optimizer::{Optimizer, Weedout};
use crate::table_function::TableFunctionJson;
use handler::PARTITION_BYTES_IN_POS;
use item::item_cmpfunc::{ItemFuncComparison, TrigType};
use item::*;
use session::Reported;

/// `PendingCondition`: one that is to be tested above the outer join whose first inner table has this number.
#[derive(Clone, Copy)]
struct Pending {
    cond: ItemId,
    table: usize,
}

#[derive(Default)]
struct PendingLists {
    conditions: Vec<Pending>,
    join_conditions: Vec<Pending>,
}

/// `CallingContext`
#[derive(Clone, Copy, PartialEq, Eq)]
enum Calling {
    TopLevel,
    Semijoin,
    OuterJoin,
    Weedout,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Substructure {
    None,
    OuterJoin,
    Semijoin,
    Weedout,
}

struct Found {
    kind: Substructure,
    end: usize,
    add_limit_1: bool,
    weedout: Option<Weedout>,
}

/// `PickOutConditionsForTableIndex`
fn pick_out(from: &mut Vec<Pending>, table: usize) -> Vec<ItemId> {
    let (picked, rest): (Vec<_>, Vec<_>) = from.drain(..).partition(|p| p.table == table);
    *from = rest;
    picked.into_iter().map(|p| p.cond).collect()
}

impl Optimizer<'_, '_> {
    /// `ExtractConditions`
    fn conjuncts(&self, cond: ItemId, out: &mut Vec<ItemId>) {
        match self.kind(cond) {
            ItemKind::Cond(c) if c.is_and => c.list.iter().for_each(|&c| self.conjuncts(c, out)),
            _ => out.push(cond),
        }
    }

    /// `PossiblyAttachFilter`
    fn attach_filter(&mut self, path: AccessPath, mut conditions: Vec<ItemId>, outer: &mut TableMap) -> AccessPath {
        let mut impossible = false;
        conditions.retain(|&c| match self.constant_truth(c) {
            Some(false) => {
                // BKAIterator needs the table that is read by many ranges.
                impossible |= !path.contains_mrr();
                true
            }
            known => known.is_none(),
        });
        if impossible {
            return AccessPath::pruned(path, "Impossible filter");
        }
        for &c in &conditions {
            *outer |= self.r.items[c].base.used_tables;
        }
        match conditions[..] {
            [] => path,
            [one] => path.filter(one),
            _ => {
                let all = self.quick_cond(true, conditions);
                path.filter(all)
            }
        }
    }

    /// `SplitConditions`
    fn split_conditions(
        &self,
        tab: usize,
        below: &mut Vec<ItemId>,
        above: &mut Vec<Pending>,
        mut join_conditions: Option<&mut Vec<Pending>>,
        semijoin: Option<usize>,
    ) {
        let mut parts = Vec::new();
        if let Some(cond) = self.j.tabs[tab].condition {
            self.conjuncts(cond, &mut parts);
        }
        for item in parts {
            match self.trigger(item) {
                Some((idx, TrigType::FoundMatch)) => above.push(Pending {
                    cond: self.args(item)[0],
                    table: idx,
                }),
                Some((idx, TrigType::IsNotNullCompl)) => {
                    let inner = self.args(item)[0];
                    let mut cond = inner;
                    while self.trigger(cond).is_some() {
                        cond = self.args(cond)[0];
                    }
                    match (&mut join_conditions, self.trigger(inner)) {
                        (Some(list), None) if semijoin.is_some() => list.push(Pending {
                            cond,
                            table: semijoin.expect("just asked"),
                        }),
                        (Some(list), _) => list.push(Pending { cond, table: idx }),
                        (None, Some((nested, _))) => above.push(Pending { cond, table: nested }),
                        (None, None) => below.push(cond),
                    }
                }
                _ => match (&mut join_conditions, semijoin) {
                    // shortcut: of several inner tables every join condition is tested with the outer rows, not with the first table it can be.
                    (Some(list), Some(table)) if self.is_join_condition(item, tab) => {
                        list.push(Pending { cond: item, table })
                    }
                    _ => below.push(item),
                },
            }
        }
    }

    fn is_join_condition(&self, cond: ItemId, tab: usize) -> bool {
        self.r.items[cond].base.used_tables & !self.map_of(tab) != 0
    }

    fn op_type(&self, i: usize) -> OpType {
        self.j.tabs[self.j.best_ref[i]].op_type
    }

    /// `QueryMixesOuterBKAAndBNL`: a hash join below a batched outer join would hide from it which rows have a match, so neither is used.
    fn mixes_outer_bka_and_bnl(&self) -> bool {
        let mut all = self.j.const_tables..self.j.primary_tables;
        all.clone().any(|i| self.op_type(i) == OpType::Bnl)
            && all.any(|i| self.op_type(i) == OpType::Bka && self.j.tabs[self.j.best_ref[i]].last_inner.is_some())
    }

    fn uses_hash_join(&self, i: usize) -> bool {
        self.op_type(i) == OpType::Bnl && !self.mixes_outer_bka_and_bnl()
    }

    /// `UseBKA`: not for an outer join with several inner tables.
    fn uses_bka(&self, i: usize) -> bool {
        let last_inner = self.j.tabs[self.j.best_ref[i]].last_inner;
        self.op_type(i) == OpType::Bka && last_inner.is_none_or(|l| l == i) && !self.mixes_outer_bka_and_bnl()
    }

    /// `CreateBKAAccessPath`
    fn bka_join(&self, outer: AccessPath, inner: AccessPath, tab: usize, kind: JoinKind) -> AccessPath {
        let t = &self.j.tabs[tab];
        let open = &self.r.tables[t.table()];
        let key = t.lookup.key.expect("the table is read by an index");
        let batch = inner.mrr_batch().expect("the table is read by many ranges");
        let path = BkaJoinPath {
            outer,
            inner,
            kind,
            // The engine does not count what it puts before the position of a partitioned table (`ha_innopart::info_low`).
            mrr_length_per_rec: open.file.ref_length() as usize + RANGE_INFO_SIZE
                - open.part_info.as_ref().map_or(0, |_| PARTITION_BYTES_IN_POS),
            rec_per_key: open.records_per_key(key, t.lookup.key_parts as usize - 1),
            batch,
        };
        AccessPath::new(AccessPathKind::BkaJoin(Box::new(path)), -1.0)
    }

    fn tables_between(&self, first: usize, end: usize) -> TableMap {
        (first..end).fold(0, |all, i| all | self.map_of(self.j.best_ref[i]))
    }

    /// `QEP_TAB::access_path`, `SetCostOnTableAccessPath`
    fn table_access_path(&self, tab: usize) -> AccessPath {
        let t = &self.j.tabs[tab];
        let table = t.table();
        // `use_order`
        let use_order = t.loose_scan.is_some()
            || self.j.ordered_index_usage != super::sql_optimizer::OrderedIndexUsage::Void
                && t.idx == self.j.const_tables;
        let mut path = match t.join_type {
            JoinType::Ref | JoinType::RefOrNull | JoinType::EqRef => AccessPath::index_lookup(
                table,
                t.lookup.clone(),
                t.join_type,
                use_order || t.reversed_access,
                t.reversed_access,
            ),
            JoinType::Ft => {
                let ft_func = t.ft_func.expect("the plan has chosen it");
                AccessPath::full_text_search(table, t.lookup.clone(), ft_func, use_order)
            }
            // That of the inner table of an outer join is not read while the plan is made.
            JoinType::Const | JoinType::System => {
                let not_read = t.idx >= self.j.const_tables && t.lookup.key_parts > 0;
                AccessPath::const_table(table, not_read.then(|| t.lookup.clone()))
            }
            JoinType::IndexScan => AccessPath::index_scan(table, t.index, use_order, t.reversed_access),
            _ if t.use_quick == QuickType::DynamicRange => {
                let block = self.block;
                AccessPath::new(AccessPathKind::DynamicIndexRangeScan { table, block, tab }, -1.0)
            }
            _ if t.range_scan.is_some() => *t.range_scan.clone().expect("just asked"),
            _ => match &self.r.lex[table] {
                r if r.is_recursive_reference => {
                    let block = r.query_block.expect("it stands in a query");
                    let expression = self.r.lex[block].master.expect("it is part of a query");
                    let stored_rows = self.r.lex[expression].stored_rows.clone();
                    AccessPath::new(AccessPathKind::FollowTail { table, stored_rows }, -1.0)
                }
                _ => AccessPath::table_scan(table),
            },
        };
        self.set_table_cost(tab, false, &mut path);
        let guards: Vec<_> = t.lookup.cond_guards.iter().flatten().copied().collect();
        if guards.is_empty() {
            return path;
        }
        let mut table_scan = AccessPath::table_scan(table);
        table_scan.num_output_rows = self.stats_records(tab) as f64;
        table_scan.cost = self.r.tables[table].table_scan_cost();
        let (rows, cost) = (path.num_output_rows, path.cost);
        let (child, table_scan) = (Box::new(path), Box::new(table_scan));
        let kind = AccessPathKind::Alternative {
            child,
            table_scan,
            table,
            guards,
        };
        let mut path = AccessPath::new(kind, rows);
        path.cost = cost;
        path
    }

    /// `GetTableAccessPath`: a table of a query is filled first.
    pub(crate) fn table_path_with_materialization(&mut self, tab: usize) -> Result<AccessPath, Reported> {
        let path = self.table_access_path(tab);
        let table = self.j.tabs[tab].table();
        if let Some(exec) = self.j.tabs[tab].sj_mat_exec.clone() {
            return self.materialized_semijoin(&exec, table, path);
        }
        let t = &self.r.lex[table];
        if let Some(function) = &t.table_function {
            let (rows, cost) = (path.num_output_rows, path.cost);
            let function = TableFunctionPath {
                table,
                function: TableFunctionJson::clone(function),
                table_path: path,
            };
            let mut made = AccessPath::new(AccessPathKind::MaterializedTableFunction(Box::new(function)), rows);
            made.cost = cost;
            return Ok(made);
        }
        if t.derived.is_none() || !t.uses_materialization() {
            return Ok(path);
        }
        let invalidators = self.j.tabs[tab].invalidators.clone();
        let (rows, cost) = (path.num_output_rows, path.cost);
        let mut made = self.r.access_path_for_derived_table(table, invalidators, path);
        if made.num_output_rows < 0.0 {
            (made.num_output_rows, made.cost) = (rows, cost);
        }
        Ok(made)
    }

    fn set_table_cost(&self, tab: usize, after_filter: bool, path: &mut AccessPath) {
        let Some(p) = &self.j.tabs[tab].position else {
            return;
        };
        let filtered = p.rows_fetched * f64::from(p.filter_effect);
        path.num_output_rows = if after_filter { filtered } else { p.rows_fetched };
        let cost = p.read_cost + row_evaluate_cost(filtered);
        path.cost = if p.prefix_rowcount <= 0.0 {
            cost
        } else {
            cost * filtered / p.prefix_rowcount
        };
        path.init_cost = -1.0;
    }

    fn nested_loop(&self, outer: AccessPath, inner: AccessPath, kind: JoinKind, tab: usize) -> AccessPath {
        let (outer_rows, inner_rows, outer_cost) = (outer.num_output_rows, inner.num_output_rows, outer.cost);
        let mut path = AccessPath::nested_loop_join(outer, inner, kind);
        if let Some(p) = &self.j.tabs[tab].position
            && outer_rows >= 0.0
            && inner_rows >= 0.0
        {
            let filter = f64::from(p.filter_effect);
            let joined = outer_rows * if filter > 0.0 { inner_rows / filter } else { 0.0 };
            path.num_output_rows = joined * filter;
            path.cost = outer_cost + p.read_cost + row_evaluate_cost(joined);
        }
        path
    }

    /// `NewRemoveDuplicatesOnIndexAccessPath`, `NewNestedLoopSemiJoinWithDuplicateRemovalAccessPath`; `driving`: the table of LooseScan.
    fn remove_duplicates(
        &self,
        child: AccessPath,
        inner: Option<AccessPath>,
        driving: usize,
        key_length: u32,
        tab: usize,
    ) -> AccessPath {
        let costs = match &inner {
            Some(inner) => {
                let joined = self.nested_loop(child.clone(), inner.clone(), JoinKind::Semi, tab);
                (joined.num_output_rows, joined.cost, joined.init_cost)
            }
            None => (child.num_output_rows, child.cost, child.init_cost),
        };
        let t = &self.j.tabs[driving];
        let kind = AccessPathKind::RemoveDuplicatesOnIndex {
            child: Box::new(child),
            inner: inner.map(Box::new),
            table: t.table(),
            key: t.index,
            key_length,
        };
        let mut path = AccessPath::new(kind, costs.0);
        (path.cost, path.init_cost) = (costs.1, costs.2);
        path
    }

    /// `CreateHashJoinAccessPath`. What is left in `conditions` is to be tested above the join.
    fn hash_join(
        &mut self,
        tab: usize,
        (build, build_tables): (AccessPath, TableMap),
        (probe, probe_tables): (AccessPath, TableMap),
        kind: JoinKind,
        conditions: &mut Vec<ItemId>,
        outer: &mut TableMap,
    ) -> AccessPath {
        let mut parts = Vec::new();
        conditions.drain(..).for_each(|c| self.conjuncts(c, &mut parts));
        let (mut equalities, mut extra) = (Vec::new(), Vec::new());
        for part in parts {
            if self.constant_truth(part) == Some(true) {
                continue;
            }
            if self.functype(part) == Some(Functype::Eq) {
                self.ensure_fields_are_available(part, probe_tables, build_tables);
            }
            match self.hash_condition(part, build_tables, probe_tables) {
                Some(c) => equalities.push(c),
                None => extra.push(part),
            }
        }
        extra.extend(
            equalities
                .iter()
                .filter(|e| !e.store_full_sort_key)
                .map(|e| e.condition),
        );
        let mut build = build;
        if kind == JoinKind::Inner {
            *conditions = std::mem::take(&mut extra);
        } else {
            let used = |o: &Self, c: ItemId| o.r.items[c].base.used_tables;
            // A condition that only knows the other side, since its columns were replaced by those of the first table, may be one of this side.
            for &c in &extra {
                if used(self, c) & probe_tables != 0 && used(self, c) & (build_tables | RAND_TABLE_BIT) == 0 {
                    self.adjust_equal_fields(c, build_tables);
                    self.r.items.update_used_tables(c);
                }
            }
            let of_build = extra
                .extract_if(.., |c| used(self, *c) & (probe_tables | RAND_TABLE_BIT) == 0)
                .collect();
            for &c in &extra {
                *outer |= used(self, c);
            }
            build = self.attach_filter(build, of_build, outer);
        }
        if kind == JoinKind::Anti && equalities.is_empty() && extra.is_empty() {
            build = build.limit_offset(1, 0, false, false);
        }
        // A column of a table that is not read can only be NULL, and an equality with it never holds.
        let pruned = [&probe, &build].map(|path| {
            let mut tables = Vec::new();
            path.pruned_tables(&mut tables);
            tables.iter().fold(0, |all, &t| all | self.r.lex[t].map)
        });
        let pruned = pruned[0] | pruned[1];
        let needs_pruned = |c: &HashJoinCondition| self.r.items[c.condition].base.not_null_tables & pruned != 0;
        if pruned != 0 && equalities.iter().any(needs_pruned) {
            if !matches!(build.kind, AccessPathKind::ZeroRows { .. }) {
                build = AccessPath::pruned(build, "Join condition requires pruned table");
            }
            equalities.clear();
        }
        let (outer_rows, inner_rows, inner_cost) = (probe.num_output_rows, build.num_output_rows, build.cost);
        let mut path = AccessPath::hash_join(probe, build, kind, equalities, extra);
        if let Some(p) = &self.j.tabs[tab].position
            && outer_rows >= 0.0
            && inner_rows >= 0.0
        {
            let joined = outer_rows * inner_rows;
            path.num_output_rows = joined * f64::from(p.filter_effect);
            path.cost = inner_cost + p.read_cost + row_evaluate_cost(joined);
        }
        path
    }

    /// A constant condition: whether it holds (`ConditionIsAlwaysTrue`).
    fn constant_truth(&mut self, cond: ItemId) -> Option<bool> {
        if !self.r.items[cond].base.const_item() {
            return None;
        }
        let holds = self.r.eval_item(cond, |cx| cx.val_bool(cond)).ok()?.ok()?;
        Some(holds == Some(true))
    }

    /// `FindEqualField`: another column of the multiple equality that `field` was taken from, in one of these tables.
    fn find_equal_field(&self, field: ItemId, tables: TableMap) -> Option<ItemId> {
        let ItemKind::Field(f) = self.kind(field) else {
            return None;
        };
        let (fields, _) = self.multi_eq(f.item_equal?);
        let of_tables = |f: &ItemId| self.r.items[*f].base.used_tables & !tables == 0;
        let mut others = fields.iter().filter(|&&f| self.field_pos(f) != self.field_pos(field));
        others.find(|f| of_tables(f)).copied()
    }

    /// `find_and_adjust_equal_fields`: columns of functions below `item` become equal ones of these tables.
    fn adjust_equal_fields(&mut self, item: ItemId, tables: TableMap) {
        if matches!(self.kind(item), ItemKind::Subselect(_) | ItemKind::Sum(_)) {
            return;
        }
        let is_func = matches!(self.kind(item), ItemKind::Func(_) | ItemKind::Cond(_));
        for (i, child) in self.args(item).into_iter().enumerate() {
            match self.find_equal_field(child, tables).filter(|_| is_func) {
                Some(other) => self.r.items.set_child(item, i, other),
                None => self.adjust_equal_fields(child, tables),
            }
        }
    }

    /// `Item_func_eq::ensure_multi_equality_fields_are_available`: an equality that one side of the join cannot know gets an equal column that
    /// it does know.
    fn ensure_fields_are_available(&mut self, eq: ItemId, left: TableMap, right: TableMap) {
        let args = self.args(eq);
        let used = |o: &Self, i: usize| o.r.items[args[i]].base.used_tables;
        let (first, second) = (used(self, 0), used(self, 1));
        let within = |used: TableMap, tables: TableMap| used & !tables == 0;
        if first == 0
            || second == 0
            || within(first, left) && within(second, right)
            || within(first, right) && within(second, left)
        {
            return;
        }
        let (arg, tables) = match () {
            () if within(first, left) => (1, right),
            () if within(first, right) => (1, left),
            () if within(second, left) => (0, right),
            () if within(second, right) => (0, left),
            () => return,
        };
        match self.kind(args[arg]) {
            ItemKind::Field(_) => {
                if let Some(other) = self.find_equal_field(args[arg], tables) {
                    self.r.items.set_child(eq, arg, other);
                }
            }
            _ => self.adjust_equal_fields(args[arg], tables),
        }
        self.r.items.update_used_tables(eq);
    }

    /// `IsHashEquijoinCondition`: `=` with one operand of each side.
    fn hash_condition(&self, cond: ItemId, build: TableMap, probe: TableMap) -> Option<HashJoinCondition> {
        let ItemKind::Func(f) = self.kind(cond) else {
            return None;
        };
        if f.imp.functype() != Functype::Eq {
            return None;
        }
        let comparison = f.imp.as_any().downcast_ref::<ItemFuncComparison>()?;
        if !comparison.comparator()?.is_hashable() {
            return None;
        }
        let used = |i: usize| self.r.items[f.args[i]].base.used_tables & !PSEUDO_TABLE_BITS;
        let within = |i: usize, tables: TableMap| used(i) != 0 && used(i) & !tables == 0;
        let left_is_build = within(0, build) && within(1, probe);
        let longest = |i: usize| self.r.items[f.args[i]].base.max_char_length();
        let too_long = self.r.items[f.args[0]].base.cmp_context == Some(handler::ItemResult::String)
            && comparison.compare_collation().is_some_and(|cs| {
                let chars = longest(0).max(longest(1)) as usize;
                cs.strnxfrmlen(cs.mbmaxlen as usize * chars) > 1024
            });
        (left_is_build || within(0, probe) && within(1, build)).then_some(HashJoinCondition {
            condition: cond,
            left_is_build,
            store_full_sort_key: !too_long,
        })
    }

    /// `FindSubstructure`: whether the inner side of an outer join, a semijoin or a weedout begins with table `this`, and where it ends.
    fn find_substructure(&mut self, first: usize, this: usize, last: usize, context: Calling) -> Found {
        let of = |o: &Self, i: usize| o.j.best_ref[i];
        let t = &self.j.tabs[of(self, this)];
        let mut outer_end = t.last_inner.filter(|&l| l < last).map(|l| l + 1);
        let mut semi_end = (this..last)
            .find(|&j| self.j.tabs[of(self, j)].firstmatch_return == Some(this.checked_sub(1)))
            .map(|j| j + 1);
        let mut weedout = t.flush_weedout.clone();
        if context == Calling::Weedout && this == first {
            weedout = None;
        }
        let mut add_limit_1 = false;
        if let Some(w) = &weedout {
            let covers = outer_end.is_some_and(|o| o <= w.end);
            if w.end > last || semi_end.is_some_and(|s| s <= w.end) {
                self.unhandled_duplicates.push(w.clone());
                weedout = None;
            } else if covers {
                match w.tabs.is_empty() {
                    true => add_limit_1 = true,
                    false => self.unhandled_duplicates.push(w.clone()),
                }
                weedout = None;
            } else if outer_end.or(semi_end).is_some() {
                weedout = None;
            }
        }
        if semi_end.is_some() && semi_end == outer_end {
            add_limit_1 = true;
            semi_end = None;
        }
        if context == Calling::Semijoin && this == first && semi_end == Some(last) {
            semi_end = None;
        } else if context == Calling::OuterJoin && this == first && outer_end == Some(last) {
            outer_end = None;
        }
        if outer_end.is_some() {
            semi_end = None;
        }
        let (kind, end) = match (semi_end, outer_end, &weedout) {
            (Some(end), ..) => (Substructure::Semijoin, end),
            (_, Some(end), _) => (Substructure::OuterJoin, end),
            (.., Some(w)) => (Substructure::Weedout, w.end),
            _ => (Substructure::None, 0),
        };
        Found {
            kind,
            end,
            add_limit_1,
            weedout,
        }
    }

    /// `CreateWeedoutOrLimitAccessPath`
    fn weedout_path(&self, path: AccessPath, weedout: &Weedout) -> AccessPath {
        let tables: Vec<_> = (weedout.tabs.iter())
            .map(|&i| self.j.tabs[self.j.best_ref[i]].table())
            .collect();
        let (rows, cost, init_cost) = (path.num_output_rows, path.cost, path.init_cost);
        let mut path = match tables.is_empty() {
            true => path.limit_offset(1, 0, false, false),
            false => {
                let child = Box::new(path);
                AccessPath::new(AccessPathKind::Weedout { child, tables }, rows)
            }
        };
        path.num_output_rows = rows;
        (path.cost, path.init_cost) = (cost, init_cost);
        path
    }

    /// The tables of a stretch of the plan, with a weedout around all of them for what could not be handled further in.
    fn connect_top_level(&mut self, first: usize, last: usize) -> Result<AccessPath, Reported> {
        let saved = std::mem::take(&mut self.unhandled_duplicates);
        let saved_invalidators = std::mem::take(&mut self.pending_invalidators);
        let mut path = self.connect_joins(first, first, last, Calling::TopLevel, None, &mut 0)?;
        self.pending_invalidators = saved_invalidators;
        let unhandled = std::mem::replace(&mut self.unhandled_duplicates, saved);
        if !unhandled.is_empty() {
            // `NewWeedoutAccessPathForTables`: every table that may give duplicates is left out.
            let gives = |i: usize| {
                unhandled
                    .iter()
                    .any(|w| i >= w.first && i < w.end && !w.tabs.contains(&i))
            };
            let tabs: Vec<usize> = (first..last).filter(|&i| !gives(i)).collect();
            for &i in &tabs {
                let table = self.j.tabs[self.j.best_ref[i]].table();
                self.r.tables[table].prepare_for_position();
            }
            let end = last;
            let weedout = Weedout { first, end, tabs };
            path = self.weedout_path(path, &weedout);
            self.j.weedouts.push(weedout);
        }
        Ok(path)
    }

    /// `lateral_derived_tables_depend_on_me`: the places of the derived tables of which the table at `i` is the last they depend on
    fn lateral_tables_of(&self, i: usize) -> Vec<usize> {
        let table = |p: usize| self.j.tabs[self.j.best_ref[p]].table();
        let deps = |p: usize| (self.r.lex[table(p)].derived).map_or(0, |d| self.r.lex[d].m_lateral_deps);
        let last = |deps: TableMap| (0..self.j.tables).rev().find(|&p| self.r.lex[table(p)].map & deps != 0);
        let is_last = |&p: &usize| deps(p) != 0 && last(deps(p)) == Some(i);
        (0..self.j.tables).filter(is_last).collect()
    }

    /// `NewInvalidatorAccessPathForTable`: with each row of `child` the table at `lateral` is out of date.
    fn invalidator(&mut self, child: AccessPath, by: usize, lateral: usize) -> AccessPath {
        let name: Box<[u8]> = self.r.lex[self.j.tabs[self.j.best_ref[by]].table()]
            .alias
            .to_vec()
            .into();
        let generation = Generation::default();
        let tab = self.j.best_ref[lateral];
        let told = (String::from_utf8_lossy(&name).into_owned(), generation.clone());
        self.j.tabs[tab].invalidators.push(told);
        let (rows, cost) = (child.num_output_rows, child.cost);
        let kind = AccessPathKind::CacheInvalidator {
            child: Box::new(child),
            name,
            generation,
        };
        let mut path = AccessPath::new(kind, rows);
        path.cost = cost;
        path
    }

    /// `ConnectJoins`: the tables from number `first` up to `last`, which is not one of them.
    fn connect_joins(
        &mut self,
        upper_first: usize,
        first: usize,
        last: usize,
        context: Calling,
        mut pending: Option<&mut PendingLists>,
        outer: &mut TableMap,
    ) -> Result<AccessPath, Reported> {
        let mut path: Option<AccessPath> = None;
        let of = |o: &Self, i: usize| o.j.best_ref[i];
        let mut top = PendingLists::default();
        let mut top_level_outer_join =
            context == Calling::TopLevel && pending.is_none() && self.j.tabs[of(self, first)].last_inner.is_some();
        if top_level_outer_join {
            path = Some(AccessPath::fake_single_row());
        }
        // The semijoin whose inner side this is, by its first table.
        let semijoin = match context == Calling::Semijoin {
            true => self.j.tabs[of(self, last - 1)]
                .firstmatch_return
                .map(|r| r.map_or(0, |r| r + 1)),
            false => None,
        };
        let mut i = first;
        while i < last {
            // Those of joins further in, whose rows may be made of NULL only.
            let ready: Vec<_> = self.pending_invalidators.extract_if(.., |p| p.1 < last).collect();
            for (by, lateral) in ready {
                path = path.map(|p| self.invalidator(p, by, lateral));
            }
            if top_level_outer_join && Some(i) == self.j.tabs[of(self, first)].last_inner.map(|l| l + 1) {
                let conditions = std::mem::take(&mut top.conditions)
                    .into_iter()
                    .map(|p| p.cond)
                    .collect();
                path = path.map(|p| self.attach_filter(p, conditions, outer));
                top_level_outer_join = false;
            }
            let pending = match &mut pending {
                Some(p) => Some(&mut **p),
                None if top_level_outer_join => Some(&mut top),
                None => None,
            };
            let tab = of(self, i);
            let found = self.find_substructure(first, i, last, context);
            let end = found.end;
            if matches!(found.kind, Substructure::OuterJoin | Substructure::Semijoin) {
                let is_semi = found.kind == Substructure::Semijoin;
                let (left_tables, right_tables) = (self.tables_between(first, i), self.tables_between(i, end));
                let has_pending = pending.is_some();
                let (mut own, mut inner_outer) = (PendingLists::default(), 0);
                let calling = if is_semi { Calling::Semijoin } else { Calling::OuterJoin };
                let mut subtree;
                let (mut conditions, mut join_conditions);
                if is_semi {
                    let hash = self.uses_hash_join(i);
                    match pending {
                        Some(lists) if !hash => {
                            let conditions = std::mem::take(&mut lists.conditions);
                            own.conditions = conditions;
                            subtree = self.connect_joins(first, i, end, calling, Some(&mut own), &mut inner_outer)?;
                            lists.conditions = std::mem::take(&mut own.conditions);
                        }
                        _ => subtree = self.connect_joins(first, i, end, calling, Some(&mut own), &mut inner_outer)?,
                    }
                    conditions = own.conditions.iter().map(|p| p.cond).collect();
                    join_conditions = own.join_conditions.iter().map(|p| p.cond).collect::<Vec<_>>();
                } else {
                    let lists = match pending {
                        Some(p) => p,
                        None => &mut own,
                    };
                    subtree = self.connect_joins(first, i, end, calling, Some(&mut *lists), &mut inner_outer)?;
                    // Those of joins further out stay for them.
                    conditions = pick_out(&mut lists.conditions, i);
                    join_conditions = pick_out(&mut lists.join_conditions, i);
                }
                *outer |= inner_outer;
                let table = self.j.tabs[tab].table();
                let marked = |o: &Self, c: &ItemId| o.j.antijoin_conditions.contains(c);
                let mut anti = !is_semi && !has_pending && self.j.not_exists_optimize.contains(&table);
                let before = conditions.len() + join_conditions.len();
                conditions.retain(|c| !marked(self, c));
                join_conditions.retain(|c| !marked(self, c));
                anti |= conditions.len() + join_conditions.len() < before;
                let kind = match is_semi {
                    true => JoinKind::Semi,
                    false if anti => JoinKind::Anti,
                    false => JoinKind::Outer,
                };
                if path.is_none() || found.add_limit_1 {
                    subtree = subtree.limit_offset(1, 0, false, false);
                }
                let before = i.checked_sub(1).filter(|_| i != first).map(|b| of(self, b));
                let loose = before.and_then(|b| Some((b, self.j.tabs[b].loose_scan.filter(|l| l.0 != i - 1)?.1)));
                path = Some(match path {
                    Some(left) if loose.is_some() => {
                        let (driving, key_length) = loose.expect("just asked");
                        subtree = self.attach_filter(subtree, join_conditions, outer);
                        if is_semi {
                            self.remove_duplicates(left, Some(subtree), driving, key_length, tab)
                        } else {
                            // The semijoin lies below an outer join of the same tables: duplicates go above it.
                            let joined = self.nested_loop(left, subtree, kind, tab);
                            let joined = self.attach_filter(joined, std::mem::take(&mut conditions), outer);
                            self.remove_duplicates(joined, None, driving, key_length, tab)
                        }
                    }
                    None => subtree,
                    Some(left) if self.uses_bka(i) => {
                        let joined = self.bka_join(left, subtree, tab, kind);
                        self.attach_filter(joined, join_conditions, outer)
                    }
                    Some(left) if self.uses_hash_join(i) && inner_outer & left_tables == 0 => {
                        let (build, probe) = ((subtree, right_tables), (left, left_tables));
                        let joined = self.hash_join(tab, build, probe, kind, &mut join_conditions, outer);
                        self.attach_filter(joined, join_conditions, outer)
                    }
                    Some(left) => {
                        subtree = self.attach_filter(subtree, join_conditions, outer);
                        self.nested_loop(left, subtree, kind, tab)
                    }
                });
                path = path.map(|p| self.attach_filter(p, conditions, outer));
                i = end;
                continue;
            }
            if let Some(weedout) = found.weedout {
                let subtree = self.connect_joins(first, i, end, Calling::Weedout, pending, outer)?;
                let subtree = self.weedout_path(subtree, &weedout);
                path = Some(match path {
                    None => subtree,
                    Some(left) => self.nested_loop(left, subtree, JoinKind::Inner, tab),
                });
                i = end;
                continue;
            }
            if let Some((last_inner, _)) = self.j.tabs[tab].loose_scan.filter(|l| l.0 != i)
                && let Some(left) = path.take_if(|_| i != first)
            {
                let end = last_inner + 1;
                let subtree = self.connect_joins(first, i, end, Calling::TopLevel, pending, outer)?;
                path = Some(self.nested_loop(left, subtree, JoinKind::Inner, tab));
                i = end;
                continue;
            }
            let mut table_path = self.table_path_with_materialization(tab)?;
            let inside = self.j.tabs[tab].last_inner.is_some() || self.j.tabs[tab].first_inner.is_some();
            let left_tables = if inside {
                self.tables_between(upper_first, first)
            } else {
                self.tables_between(first, i)
            };
            let hash = self.uses_hash_join(i);
            let (mut below, mut above, mut join_conditions) = (Vec::new(), Vec::new(), Vec::new());
            let mut lists = pending;
            {
                let to_join = lists.as_mut().filter(|_| hash).map(|p| &mut p.join_conditions);
                self.split_conditions(tab, &mut below, &mut above, to_join, semijoin);
            }
            if hash {
                let (joins, rest) = below.into_iter().partition(|&c| self.is_join_condition(c, tab));
                (join_conditions, below) = (joins, rest);
            }
            let is_bka = self.uses_bka(i);
            if is_bka {
                let (table, lookup) = (self.j.tabs[tab].table(), self.j.tabs[tab].lookup.clone());
                let is_on = self
                    .r
                    .lex
                    .mrr_hints(self.r.thd, table, lookup.key.expect("it is read by an index"))
                    .0;
                table_path = AccessPath::mrr(table, lookup, is_on);
                self.set_table_cost(tab, false, &mut table_path);
            }
            if !self.j.tabs[tab].condition_is_pushed_to_sort {
                let has_filter = !below.is_empty();
                let expected = table_path.num_output_rows;
                table_path = self.attach_filter(table_path, below, outer);
                if has_filter && expected >= 0.0 {
                    // Below a sort it costs what the table does.
                    let sorts = self.j.tabs[tab].filesort.is_some();
                    self.set_table_cost(tab, !sorts, &mut table_path);
                }
            }
            if let Some((_, key_length)) = self.j.tabs[tab].loose_scan.filter(|l| l.0 == i) {
                table_path = self.remove_duplicates(table_path, None, tab, key_length, tab);
            }
            for &item in &self.j.tabs[tab].lookup.items {
                *outer |= self.r.items[item].base.used_tables;
            }
            if let Some(filesort) = &self.j.tabs[tab].filesort {
                table_path = table_path.sort((**filesort).clone());
                self.set_table_cost(tab, false, &mut table_path);
            }
            for lateral in self.lateral_tables_of(i) {
                if lateral < last {
                    table_path = self.invalidator(table_path, i, lateral);
                } else {
                    self.pending_invalidators.push((i, lateral));
                }
            }
            path = Some(match path {
                None => table_path,
                Some(left) if hash => {
                    if let Some(lists) = &mut lists {
                        join_conditions.extend(pick_out(&mut lists.join_conditions, i));
                    }
                    let (build, probe) = ((left, left_tables), (table_path, self.map_of(tab)));
                    let joined = self.hash_join(tab, build, probe, JoinKind::Inner, &mut join_conditions, outer);
                    self.attach_filter(joined, join_conditions, outer)
                }
                Some(left) if is_bka => self.bka_join(left, table_path, tab, JoinKind::Inner),
                Some(left) => self.nested_loop(left, table_path, JoinKind::Inner, tab),
            });
            if let Some(lists) = lists {
                lists.conditions.extend(above);
            }
            i += 1;
        }
        let path = path.expect("there is a table");
        if top_level_outer_join {
            let conditions = top.conditions.into_iter().map(|p| p.cond).collect();
            return Ok(self.attach_filter(path, conditions, outer));
        }
        Ok(path)
    }

    /// Of `GetTableAccessPath`: the inner tables of a semijoin fill a table, without rows that have a NULL.
    fn materialized_semijoin(
        &mut self,
        exec: &SemijoinMatExec,
        table: TableId,
        reader: AccessPath,
    ) -> Result<AccessPath, Reported> {
        let start = exec.inner_table_index;
        let mut subtree = self.connect_top_level(start, start + exec.table_count)?;
        let nest = self.r.lex[exec.sj_nest].nested_join.as_ref().expect("it is a nest");
        let fields = nest.sj_inner_exprs.clone();
        let mut not_null = Vec::new();
        for &field in &fields {
            if self.r.items[field].base.nullable {
                let is_not_null = Box::new(item::item_cmpfunc::ItemFuncIsnull::new(true));
                let mut cond = self.r.items.add(Item::func(is_not_null, [field]));
                self.r.fix_fields(&mut cond)?;
                not_null.push(cond);
            }
        }
        subtree = self.attach_filter(subtree, not_null, &mut 0);
        let copy = self.r.convert_items_to_copy(&fields, table);
        Ok(self.r.finish_materialization(MaterializePath {
            operands: vec![MaterializeOperand::single(subtree, self.block, Some(copy))],
            table,
            table_path: reader,
            cte: None,
            unit: None,
            ref_slice: None,
            rematerialize: false,
            reset_with_join: self.r.lex[self.block].uncacheable & crate::UNCACHEABLE_DEPENDENT != 0,
            limit_rows: HA_POS_ERROR,
            reject_multiple_rows: false,
            invalidators: Vec::new(),
            invalidator_names: Vec::new(),
            subquery_cost: 0.0,
            subquery_rows: 0.0,
        }))
    }

    /// A temporary table of the plan as it is read.
    fn tmp_table_path(&self, table: TableId) -> AccessPath {
        AccessPath::table_scan(table)
    }

    /// `create_root_access_path_for_join`
    pub(crate) fn create_root_access_path(&mut self) -> Result<AccessPath, Reported> {
        let mut path;
        if self.j.select_count {
            let table = self.r.lex[self.block].leaf_tables[0];
            path = AccessPath::new(AccessPathKind::UnqualifiedCount { table }, -1.0);
            let join = &self.j;
            return Ok(self.r.attach_having_and_limit(self.expression, self.block, join, path));
        }
        let (first, last) = (self.j.const_tables, self.j.primary_tables);
        if first == last {
            path = AccessPath::fake_single_row();
            if self.r.lex[self.block].is_table_value_constructor {
                let rows = self.r.lex[self.block].row_value_list.as_ref().map_or(1, Vec::len);
                self.j.best_rowcount = rows as u64;
                path = AccessPath::new(AccessPathKind::TableValueConstructor { block: self.block }, rows as f64);
                (path.cost, path.init_cost) = (0.0, 0.0);
            }
            if let Some(cond) = self.j.where_cond {
                path = path.filter(cond);
            }
            let is_materialized = self
                .j
                .tmp_tabs
                .first()
                .is_some_and(|t| t.op_type == OpType::Materialize);
            if last > 0 && is_materialized {
                path = self.materialize_tab(path, 0);
            }
        } else {
            path = self.connect_top_level(first, last)?;
        }
        let start = usize::from(first == last);
        for i in start..self.j.tmp_tabs.len() {
            path = self.attach_tmp_tab(path, i);
        }
        if self.aggregates_at_end() {
            path = self.aggregate_path(path, None);
        }
        if !self.j.windowing_steps {
            for w in self.r.lex[self.block].windows.clone() {
                path = self.window_path(path, w, None);
            }
        }
        let join = &self.j;
        Ok(self.r.attach_having_and_limit(self.expression, self.block, join, path))
    }

    /// `NewAggregateAccessPath`: of the groups that a temporary table takes, or of the result.
    fn aggregate_path(&self, child: AccessPath, tab: Option<usize>) -> AccessPath {
        let (sum_funcs, fields) = match tab {
            Some(tab) => {
                let param = self.j.tmp_tabs[tab].tmp_table_param.as_ref().expect("it has a table");
                let sums = param.items_to_copy.iter().map(|(i, _)| *i).filter(|&i| self.is_sum(i));
                (sums.collect(), self.j.fields.clone())
            }
            None => (self.j.sum_funcs.clone(), self.j.current_fields.clone()),
        };
        let group_fields = match self.j.implicit_grouping {
            true => Vec::new(),
            false => self.j.group_fields.clone(),
        };
        let mut path = AccessPath::new(
            AccessPathKind::Aggregate(Box::new(AggregatePath {
                child,
                group_fields: group_fields.clone(),
                sum_funcs,
                fields,
                rollup: self.j.rollup.then(|| self.r.lex[self.block].rollup_items.clone()),
            })),
            -1.0,
        );
        let implicit = self.r.lex[self.block].is_implicitly_grouped();
        self.r
            .cost_model()
            .estimate_aggregate(&mut path, &group_fields, implicit, self.j.rollup);
        path
    }

    fn materialize_tab(&self, path: AccessPath, i: usize) -> AccessPath {
        let param = self.j.tmp_tabs[i].tmp_table_param.as_ref().expect("it has a table");
        self.materialize_rows(path, i, Some(param.items_to_copy.clone()))
    }

    /// `copy`: what goes into which column; `None`: the rows are in the record of the table already.
    fn materialize_rows(&self, path: AccessPath, i: usize, copy: Option<Vec<(ItemId, u16)>>) -> AccessPath {
        let tab = &self.j.tmp_tabs[i];
        let param = tab.tmp_table_param.as_ref().expect("it has a table");
        let mut made = AccessPath::materialize(MaterializePath {
            operands: vec![MaterializeOperand::single(path, self.block, copy)],
            table: tab.table(),
            table_path: self.tmp_table_path(tab.table()),
            cte: None,
            unit: Some(self.expression),
            ref_slice: tab.ref_item_slice,
            rematerialize: true,
            reset_with_join: false,
            limit_rows: param.end_write_records,
            reject_multiple_rows: false,
            invalidators: Vec::new(),
            invalidator_names: Vec::new(),
            subquery_cost: 0.0,
            subquery_rows: 0.0,
        });
        self.r.cost_model().estimate_materialize(&mut made);
        made
    }

    /// What one temporary table does to the rows below it.
    fn attach_tmp_tab(&mut self, mut path: AccessPath, i: usize) -> AccessPath {
        let tab = self.j.tmp_tabs[i].clone();
        let table = tab.table();
        let param = tab.tmp_table_param.clone().expect("it has a table");
        if tab.op_type == OpType::AggregateThenMaterialize && !param.precomputed_group_by {
            path = self.aggregate_path(path, Some(i));
        }
        let into_table = tab.op_type == OpType::AggregateIntoTmpTable;
        if let Some(having) = tab.having.filter(|_| !into_table) {
            path = path.uncosted_filter(having);
        }
        let mut filesort = tab.filesort.clone();
        let (mut dup_filesort, mut limit_1) = (None, false);
        if tab.needs_duplicate_removal {
            let slice = tab.ref_item_slice.expect("its rows are read by items of their own");
            (dup_filesort, limit_1) = self.duplicate_removal(slice, table, &mut filesort);
        }
        if into_table {
            let sums = self.sums_of(table);
            let aggregate = TemptableAggregatePath {
                child: path,
                param: (*param).clone(),
                table,
                table_path: self.tmp_table_path(table),
                ref_slice: tab.ref_item_slice.expect("its rows are read by items of their own"),
                sums,
            };
            path = AccessPath::new(AccessPathKind::TemptableAggregate(Box::new(aggregate)), -1.0);
            if let Some(having) = tab.having {
                path = path.uncosted_filter(having);
            }
        } else if tab.op_type == OpType::WindowingFunction {
            let window = param.window.expect("it is the table of one");
            path = self.window_path(path, window, Some(&tab));
            if !(self.r.lex.windows[window as usize].is_last && self.j.window_short_circuit) {
                path = self.materialize_rows(path, i, None);
            }
        } else {
            let first_sort = dup_filesort.as_ref().or(filesort.as_deref());
            // `MaterializeIsDoingDeduplication`
            let deduplicates = !self.r.tables[table].share.keys.is_empty() || self.r.tables[table].hash_field.is_some();
            let streams =
                first_sort.is_some_and(|s| s.using_addon_fields(self.r.items, self.r.tables)) && !deduplicates;
            path = if streams {
                AccessPath::stream(StreamPath {
                    child: path,
                    block: self.block,
                    table,
                    items_to_copy: param.items_to_copy.clone(),
                    ref_slice: tab.ref_item_slice,
                })
            } else {
                self.materialize_tab(path, i)
            };
        }
        if let Some(cond) = tab.condition {
            path = path.uncosted_filter(cond);
        }
        if limit_1 {
            path = path.limit_offset(1, 0, false, false);
        } else if let Some(sort) = dup_filesort {
            path = path.sort(sort);
        }
        match filesort {
            Some(sort) => path.sort(*sort),
            None => path,
        }
    }

    /// `NewWindowAccessPath`
    fn window_path(&self, child: AccessPath, window: u32, tab: Option<&JoinTab>) -> AccessPath {
        let rows = child.num_output_rows;
        let param = tab.and_then(|t| t.tmp_table_param.as_ref());
        let mut path = AccessPath::new(
            AccessPathKind::Window(Box::new(WindowPath {
                child,
                block: self.block,
                window,
                table: tab.map(|t| t.table()),
                items_to_copy: param.map(|p| p.items_to_copy.clone()).unwrap_or_default(),
                output_slice: tab.and_then(|t| t.ref_item_slice),
                needs_buffering: self.r.lex.windows[window as usize].needs_buffering,
            })),
            rows,
        );
        // `EstimateWindowCost`
        // The old optimizer does not count it.
        path.cost = if rows >= 0.0 { 0.0 } else { -1.0 };
        path
    }

    /// The aggregates whose groups are rows of this table, each with an item for its column.
    fn sums_of(&mut self, table: TableId) -> Vec<(ItemId, ItemId)> {
        let mut found = Vec::new();
        for sum in self.j.sum_funcs.clone() {
            if let Some(&(t, column)) = self.result_fields.get(&sum)
                && t == table
            {
                found.push((sum, self.r.tmp_field_item(t, column)));
            }
        }
        found
    }

    /// Rows that are told apart by sorting them: by the select list, in the order of ORDER BY where that is possible.
    fn duplicate_removal(
        &mut self,
        slice: usize,
        table: TableId,
        filesort: &mut Option<Box<Filesort>>,
    ) -> (Option<Filesort>, bool) {
        let mut desired = self.j.order.clone();
        if desired.is_empty() {
            desired = self.j.filesort_pushed_order.clone();
        }
        let fields = match self.j.rollup {
            true => self.j.current_fields.clone(),
            false => self.r.lex[self.block].fields.clone(),
        };
        let (order, all_used) = self.order_from_distinct(&desired, &fields, false);
        if order.is_empty() {
            return (None, true);
        }
        let mut force_sort_rowids = false;
        if all_used {
            (desired, *filesort) = (Vec::new(), None);
        } else if let Some(f) = filesort {
            force_sort_rowids = !f.using_addon_fields(self.r.items, self.r.tables);
        }
        let removal = self.filesort_in_slice(Some(slice), table, &order, force_sort_rowids, true);
        if !desired.is_empty() && filesort.is_none() {
            let sort = self.filesort_in_slice(Some(slice), table, &desired, force_sort_rowids, false);
            *filesort = Some(Box::new(sort));
        }
        (Some(removal), false)
    }
}

impl Resolver<'_> {
    pub(crate) fn cost_model(&self) -> CostModel<'_> {
        CostModel {
            lex: self.lex,
            items: self.items,
            tables: self.tables,
        }
    }

    /// `EstimateMaterializeCost`, `MoveCompositeIteratorsFromTablePath`
    pub(crate) fn finish_materialization(&self, path: MaterializePath) -> AccessPath {
        let model = self.cost_model();
        let has_composites = matches!(
            path.table_path.kind,
            AccessPathKind::Filter { .. } | AccessPathKind::Sort { .. } | AccessPathKind::LimitOffset { .. }
        );
        let mut made = AccessPath::materialize(path);
        if !has_composites {
            model.estimate_materialize(&mut made);
            return made;
        }
        made = made.move_composites_from_table_path();
        let mut bottom = &mut made;
        while !matches!(bottom.kind, AccessPathKind::Materialize(_)) {
            match bottom.child_mut() {
                Some(child) => bottom = child,
                None => return made,
            }
        }
        model.estimate_materialize(bottom);
        model.recalculate(&mut made);
        made
    }

    /// `GetAccessPathForDerivedTable`: `table_path` reads the table once its query has filled it.
    pub(crate) fn access_path_for_derived_table(
        &mut self,
        table: TableId,
        invalidators: Vec<(String, Generation)>,
        table_path: AccessPath,
    ) -> AccessPath {
        let (invalidator_names, invalidators) = invalidators.into_iter().unzip();
        let t = &self.lex[table];
        let (expression, cte) = (t.derived.expect("the caller looked"), t.common_table_expr);
        let e = &self.lex[expression];
        let (limit, offset, reject_multiple_rows) = (e.select_limit_cnt, e.offset_limit_cnt, e.reject_multiple_rows);
        let mut path = MaterializePath {
            operands: Vec::new(),
            table,
            table_path,
            cte,
            unit: Some(expression),
            ref_slice: None,
            rematerialize: false,
            reset_with_join: e.uncacheable & crate::UNCACHEABLE_DEPENDENT != 0,
            limit_rows: HA_POS_ERROR,
            reject_multiple_rows,
            invalidators,
            invalidator_names,
            subquery_cost: 0.0,
            subquery_rows: 0.0,
        };
        if !e.operands.is_empty() {
            path.operands.clone_from(&e.operands);
            path.limit_rows = limit;
            path.reject_multiple_rows &= offset == 0;
            let made = self.finish_materialization(path);
            return match offset {
                0 => made,
                _ => made.limit_offset(limit, offset, false, reject_multiple_rows),
            };
        }
        let root = e.root_access_path.clone().expect("the query was optimized");
        let block = self.lex.global_parameters(expression);
        let copy = self.convert_items_to_copy(self.lex.get_field_list(expression), table);
        path.operands = vec![MaterializeOperand::single(root, block, Some(copy))];
        self.finish_materialization(path)
    }
}
