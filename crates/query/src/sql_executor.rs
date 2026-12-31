// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_executor.cc (the creation of access paths).

//! From the order of the tables and their conditions to the tree of access paths.
//! Not here: semijoins, batched key access, derived tables, UPDATE and DELETE.

use crate::AccessPath;
use crate::iterators::{HashJoinCondition, JoinKind};
use crate::opt_costmodel::row_evaluate_cost;
use crate::sql_opt_exec_shared::*;
use crate::sql_optimizer::Optimizer;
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
    fn attach_filter(&mut self, path: AccessPath, conditions: Vec<ItemId>, outer: &mut TableMap) -> AccessPath {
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
                        (Some(list), _) => list.push(Pending { cond, table: idx }),
                        (None, Some((nested, _))) => above.push(Pending { cond, table: nested }),
                        (None, None) => below.push(cond),
                    }
                }
                _ => below.push(item),
            }
        }
    }

    fn is_join_condition(&self, cond: ItemId, tab: usize) -> bool {
        self.r.items[cond].base.used_tables & !self.map_of(tab) != 0
    }

    fn uses_hash_join(&self, i: usize) -> bool {
        self.j.tabs[self.j.best_ref[i]].op_type == OpType::Bnl
    }

    fn tables_between(&self, first: usize, end: usize) -> TableMap {
        (first..end).fold(0, |all, i| all | self.map_of(self.j.best_ref[i]))
    }

    /// `QEP_TAB::access_path`, `SetCostOnTableAccessPath`
    fn table_access_path(&self, tab: usize) -> AccessPath {
        let t = &self.j.tabs[tab];
        let table = t.table();
        // `use_order`
        let use_order =
            self.j.ordered_index_usage != super::sql_optimizer::OrderedIndexUsage::Void && t.idx == self.j.const_tables;
        let mut path = match t.join_type {
            JoinType::Ref | JoinType::RefOrNull | JoinType::EqRef => AccessPath::index_lookup(
                table,
                t.lookup.clone(),
                t.join_type,
                use_order || t.reversed_access,
                t.reversed_access,
            ),
            JoinType::Const | JoinType::System => AccessPath::const_table(table),
            JoinType::IndexScan => AccessPath::index_scan(table, t.index, use_order, t.reversed_access),
            _ => AccessPath::table_scan(table),
        };
        self.set_table_cost(tab, false, &mut path);
        path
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
            if let Some((_, true)) = self.constant_truth(part) {
                continue;
            }
            match self.hash_condition(part, build_tables, probe_tables) {
                Some(c) => equalities.push(c),
                None => extra.push(part),
            }
        }
        let mut build = build;
        if kind == JoinKind::Inner {
            *conditions = std::mem::take(&mut extra);
        } else {
            let used = |o: &Self, c: ItemId| o.r.items[c].base.used_tables;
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

    /// A constant condition and whether it holds (`ConditionIsAlwaysTrue`).
    fn constant_truth(&mut self, cond: ItemId) -> Option<(ItemId, bool)> {
        if !self.r.items[cond].base.const_item() {
            return None;
        }
        let holds = self.r.eval(|cx| cx.val_bool(cond)).ok()?;
        Some((cond, holds == Some(true)))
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
        (left_is_build || within(0, probe) && within(1, build)).then_some(HashJoinCondition {
            condition: cond,
            left_is_build,
        })
    }

    /// `ConnectJoins`: the tables from number `first` up to `last`, which is not one of them.
    fn connect_joins(
        &mut self,
        upper_first: usize,
        first: usize,
        last: usize,
        under_outer_join: bool,
        mut pending: Option<&mut PendingLists>,
        outer: &mut TableMap,
    ) -> Result<AccessPath, Reported> {
        let mut path: Option<AccessPath> = None;
        let of = |o: &Self, i: usize| o.j.best_ref[i];
        let mut top = PendingLists::default();
        let mut top_level_outer_join = !under_outer_join && self.j.tabs[of(self, first)].last_inner.is_some();
        if top_level_outer_join {
            path = Some(AccessPath::fake_single_row());
        }
        let mut i = first;
        while i < last {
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
            // `FindSubstructure`: the inner side of an outer join that begins here.
            let end = self.outer_join_end(i, first, under_outer_join);
            if let Some(end) = end {
                let (left_tables, right_tables) = (self.tables_between(first, i), self.tables_between(i, end));
                let mut own = PendingLists::default();
                let has_pending = pending.is_some();
                let mut inner_outer = 0;
                let mut subtree;
                let (conditions, mut join_conditions);
                {
                    let lists = match pending {
                        Some(p) => p,
                        None => &mut own,
                    };
                    subtree = self.connect_joins(first, i, end, true, Some(&mut *lists), &mut inner_outer)?;
                    // Those of joins further out stay for them.
                    conditions = pick_out(&mut lists.conditions, i);
                    join_conditions = pick_out(&mut lists.join_conditions, i);
                }
                *outer |= inner_outer;
                let anti = !has_pending && self.j.not_exists_optimize.contains(&self.j.tabs[tab].table());
                let kind = if anti { JoinKind::Anti } else { JoinKind::Outer };
                path = Some(match path {
                    None => subtree.limit_offset(1, 0, false, false),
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
            let mut table_path = self.table_access_path(tab);
            let inside = self.j.tabs[tab].first_inner.is_some();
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
                self.split_conditions(tab, &mut below, &mut above, to_join);
            }
            if hash {
                let (joins, rest) = below.into_iter().partition(|&c| self.is_join_condition(c, tab));
                (join_conditions, below) = (joins, rest);
            }
            if !self.j.tabs[tab].condition_is_pushed_to_sort {
                let has_filter = !below.is_empty();
                let expected = table_path.num_output_rows;
                table_path = self.attach_filter(table_path, below, outer);
                if has_filter && expected >= 0.0 {
                    self.set_table_cost(tab, true, &mut table_path);
                }
            }
            for &item in &self.j.tabs[tab].lookup.items {
                *outer |= self.r.items[item].base.used_tables;
            }
            if let Some(filesort) = &self.j.tabs[tab].filesort {
                table_path = table_path.sort((**filesort).clone(), false);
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

    /// Where the outer join ends whose inner side begins with table `i`, unless it is the one that is being made.
    fn outer_join_end(&self, i: usize, first: usize, under_outer_join: bool) -> Option<usize> {
        if under_outer_join && i == first {
            return None;
        }
        Some(self.j.tabs[self.j.best_ref[i]].last_inner? + 1)
    }

    /// `create_root_access_path_for_join`
    pub(crate) fn create_root_access_path(&mut self) -> Result<AccessPath, Reported> {
        let mut path;
        let (first, last) = (self.j.const_tables, self.j.primary_tables);
        if first == last {
            path = AccessPath::fake_single_row();
            if let Some(cond) = self.j.where_cond {
                path = path.filter(cond);
            }
        } else {
            path = self.connect_joins(first, first, last, false, None, &mut 0)?;
        }
        path = self.attach_steps(path);
        let join = &self.j;
        Ok(self.r.attach_having_and_limit(self.expression, join, path))
    }
}
