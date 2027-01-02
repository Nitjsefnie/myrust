// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_resolver.cc (flatten_subqueries, convert_subquery_to_semijoin and what they call), sql/item_subselect.cc
// (is_semijoin_candidate).

//! IN and EXISTS in a condition become semijoins, NOT IN and NOT EXISTS antijoins: the tables of the subquery join those of the query around it.

use crate::optimizer_switch::{OPTIMIZER_SWITCH_MATERIALIZATION, OPTIMIZER_SWITCH_SEMIJOIN, OptimizerSwitch};
use crate::sql_lex::*;
use crate::*;
use item::*;
use session::query_options::*;
use session::{Reported, Sqlcom};

/// A predicate that can become a join, and the ON condition it stands in.
struct Candidate {
    item: ItemId,
    query: QueryExpressionId,
    nest: Option<TableId>,
    is_anti: bool,
    priority: u64,
}

impl Resolver<'_> {
    /// `should_switch_to_multi_table_if_subqueries`: UPDATE or DELETE of one table whose condition may become a semijoin is done as one of several.
    pub fn should_switch_to_multi_table_if_subqueries(&self, block: QueryBlockId) -> bool {
        let b = &self.lex[block];
        let wanted = OPTIMIZER_SWITCH_SEMIJOIN | OPTIMIZER_SWITCH_MATERIALIZATION;
        if b.is_ordered() || b.has_limit() || self.thd.variables.optimizer_switch & wanted == 0 {
            return false;
        }
        b.inner_query_expressions.iter().any(|&inner| {
            let item = self.lex[inner].item.map(|i| &self.items[i].kind);
            matches!(item, Some(ItemKind::Subselect(s))
                if matches!(s.kind, SubselectKind::In { .. } | SubselectKind::Exists))
        })
    }

    /// `Query_block::flatten_subqueries`
    pub fn flatten_subqueries(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        let b = &self.lex[block];
        let mut candidates = Vec::new();
        if let Some(cond) = b.where_cond {
            self.find_candidates(cond, None, &mut candidates);
        }
        let mut nests = b.table_nest.clone();
        while let Some(t) = nests.pop() {
            if let Some(nest) = &self.lex[t].nested_join {
                nests.extend(&nest.tables);
            }
            if let Some(cond) = self.lex[t].join_cond.filter(|_| !self.lex[t].is_sj_or_aj_nest) {
                self.find_candidates(cond, Some(t), &mut candidates);
            }
        }
        // `sj_convert_priority`: correlated ones first, then those with many tables.
        for (i, c) in candidates.iter_mut().enumerate() {
            let inner = self.lex[c.query].query_blocks[0];
            let dependent = self.lex[c.query].uncacheable & UNCACHEABLE_DEPENDENT != 0;
            let tables = self.lex[inner].leaf_tables.len() as u64 + u64::from(dependent) * 64;
            c.priority = tables * 65536 + (65536 - i as u64);
        }
        candidates.sort_by_key(|c| std::cmp::Reverse(c.priority));
        let mut count = self.lex[block].leaf_tables.len();
        for i in 0..candidates.len() {
            let c = &candidates[i];
            let inner = self.lex[c.query].query_blocks[0];
            let added = self.lex[inner].leaf_tables.len() + 1;
            let has_anti = self.lex[inner].table_nest.iter().any(|&t| self.has_anti_nest(t));
            if count + added > MAX_TABLES as usize || has_anti {
                // It stays what it is, a subquery with tables.
                self.transform_subselect(&mut { c.item })?;
                continue;
            }
            count += added;
            let (item, nest) = (c.item, c.nest);
            let tree = match nest {
                Some(nest) => self.lex[nest].join_cond,
                None => self.lex[block].where_cond,
            };
            let rest = tree.and_then(|tree| self.without_conjunct(tree, item));
            match nest {
                Some(nest) => self.lex[nest].join_cond = Some(rest.unwrap_or_else(|| self.items.add(Item::bool(true)))),
                None => self.lex[block].where_cond = rest,
            }
            if let Some(wrapped) = self.convert_subquery_to_semijoin(block, &candidates[i])? {
                for other in candidates[i + 1..].iter_mut().filter(|o| o.nest == nest) {
                    other.nest = Some(wrapped);
                }
            }
        }
        Ok(())
    }

    fn has_anti_nest(&self, table: TableId) -> bool {
        let t = &self.lex[table];
        let inner = t.nested_join.as_ref();
        t.is_aj_nest() || inner.is_some_and(|n| n.tables.iter().any(|&t| self.has_anti_nest(t)))
    }

    /// The condition without one operand of its AND; the operand is TRUE from now on.
    fn without_conjunct(&mut self, tree: ItemId, item: ItemId) -> Option<ItemId> {
        if tree == item {
            return None;
        }
        let ItemKind::Cond(c) = &mut self.items[tree].kind else {
            return Some(tree);
        };
        if !c.is_and {
            return Some(tree);
        }
        let list = std::mem::take(&mut c.list);
        let list: Vec<ItemId> = list
            .into_iter()
            .filter_map(|i| self.without_conjunct(i, item))
            .collect();
        match list[..] {
            [] => return None,
            [one] => return Some(one),
            _ => {}
        }
        if let ItemKind::Cond(c) = &mut self.items[tree].kind {
            c.list = list;
        }
        self.items.update_used_tables(tree);
        Some(tree)
    }

    fn find_candidates(&self, cond: ItemId, nest: Option<TableId>, out: &mut Vec<Candidate>) {
        match &self.items[cond].kind {
            ItemKind::Cond(c) if c.is_and => c.list.iter().for_each(|&i| self.find_candidates(i, nest, out)),
            ItemKind::Subselect(s) if s.strategy == SubqueryStrategy::Semijoin => out.push(Candidate {
                item: cond,
                query: s.query,
                nest,
                is_anti: Self::is_anti(s),
                priority: 0,
            }),
            _ => {}
        }
    }

    /// `Item_exists_subselect::is_semijoin_candidate`
    pub(crate) fn is_semijoin_candidate(&self, item: ItemId) -> bool {
        let ItemKind::Subselect(s) = &self.items[item].kind else {
            return false;
        };
        let left = match s.kind {
            SubselectKind::In { left } => Some(left),
            SubselectKind::Exists => None,
            _ => return false,
        };
        let e = &self.lex[s.query];
        let (b, outer) = (
            &self.lex[e.query_blocks[0]],
            &self.lex[e.outer_query_block.expect("it is a subquery")],
        );
        let literal = |item: Option<ItemId>| item.map(|i| matches!(&self.items[i].kind, ItemKind::Literal(_)));
        let value = |item: Option<ItemId>| match item.map(|i| &self.items[i].kind) {
            Some(ItemKind::Literal(Literal {
                value: CachedValue::Int(v),
                ..
            })) => Some(*v),
            _ => None,
        };
        // `limit_offset_preserves_first_row`
        let keeps_first_row = (b.offset_limit.is_none() || value(b.offset_limit) == Some(0))
            && literal(b.select_limit).is_none_or(|l| l && value(b.select_limit) != Some(0));
        let suits = self.thd.optimizer_switch(OPTIMIZER_SWITCH_SEMIJOIN)
            && self.lex.is_simple(s.query)
            && !b.is_table_value_constructor
            && !b.is_grouped()
            && !b.with_sum_func
            && b.having_cond.is_none()
            && b.qualify_cond.is_none()
            && b.windows.is_empty()
            && !b.leaf_tables.is_empty()
            && !outer.leaf_tables.is_empty()
            && outer.and_top_subqueries.contains(&item)
            && self.has_subquery_transforms()
            && (b.active_options | outer.active_options) & SELECT_STRAIGHT_JOIN == 0
            && outer.active_options & SELECT_NO_SEMI_JOIN == 0
            && keeps_first_row;
        if !suits {
            return false;
        }
        let left = left.map(|l| &self.items[l]);
        // `allow_table_subquery_transform`: a NULL is not to be told from false.
        let nullable = |i: ItemId| self.items[i].base.nullable;
        let fits = match s.value_transform {
            _ if left.is_none() => true,
            BoolTest::IsTrue | BoolTest::NotTrue => true,
            _ => {
                let fields = self.lex.visible_fields(self.items, e.query_blocks[0]);
                !left.is_some_and(|l| l.base.nullable) && !fields.into_iter().any(nullable)
            }
        };
        let left_is_const = left.is_none_or(|l| l.base.const_item());
        let dependent = e.uncacheable & UNCACHEABLE_DEPENDENT != 0;
        left.is_none_or(|l| l.base.used_tables & RAND_TABLE_BIT == 0)
            && fits
            && !(Self::is_anti(s) && left_is_const && !dependent)
    }

    /// `use_anti_join_transform`
    fn is_anti(s: &ItemSubselect) -> bool {
        matches!(
            s.value_transform,
            BoolTest::IsFalse | BoolTest::NotTrue | BoolTest::Negated
        )
    }

    /// `has_subquery_transforms`: not in a statement that changes one table by itself.
    fn has_subquery_transforms(&self) -> bool {
        matches!(
            self.lex.sql_command,
            Sqlcom::Select
                | Sqlcom::InsertSelect
                | Sqlcom::ReplaceSelect
                | Sqlcom::SetOption
                | Sqlcom::Do
                | Sqlcom::CreateTable
                | Sqlcom::UpdateMulti
                | Sqlcom::DeleteMulti
                | Sqlcom::Update
                | Sqlcom::Delete
        )
    }

    /// A nest that stands where `place` says, with the tables given.
    fn add_nest(
        &mut self,
        block: QueryBlockId,
        name: &str,
        place: (Option<TableId>, JoinList),
        tables: Vec<TableId>,
    ) -> TableId {
        let nest = self.lex.new_nested_join(block, name);
        for &t in &tables {
            self.lex[t].embedding = Some(nest);
            self.lex[t].join_list = JoinList::Nest(nest);
        }
        let n = &mut self.lex[nest];
        (n.embedding, n.join_list) = place;
        let join = n.nested_join.as_mut().expect("it is a nest");
        join.tables = tables;
        join.query_block = Some(block);
        nest
    }

    fn list_of(&mut self, list: JoinList) -> &mut Vec<TableId> {
        match list {
            JoinList::Block(block) => &mut self.lex[block].table_nest,
            JoinList::Nest(nest) => &mut self.lex[nest].nested_join.as_mut().expect("it is a nest").tables,
        }
    }

    /// `Query_block::convert_subquery_to_semijoin`. Gives the nest that stands for the table whose ON condition it was, if one was made.
    fn convert_subquery_to_semijoin(
        &mut self,
        block: QueryBlockId,
        c: &Candidate,
    ) -> Result<Option<TableId>, Reported> {
        let inner = self.lex[c.query].query_blocks[0];
        let outer_tables = self.lex[block].all_tables_map();
        let mut outer_join = false;
        let mut place = (None, JoinList::Block(block));
        let mut wrapped = None;
        if let Some(nest) = c.nest {
            outer_join = self.lex.is_inner_table_of_outer_join(nest);
            if self.lex[nest].nested_join.is_some() {
                place = (Some(nest), JoinList::Nest(nest));
            } else if !self.lex[nest].outer_join {
                place.0 = self.lex[nest].embedding;
                if let Some(e) = place.0 {
                    place.1 = JoinList::Nest(e);
                }
            } else {
                // The inner table of an outer join: a nest takes its place, with its condition.
                let (embedding, list) = (self.lex[nest].embedding, self.lex[nest].join_list);
                let wrap = self.add_nest(block, "(sj-wrap)", (embedding, list), vec![nest]);
                self.lex[wrap].outer_join = std::mem::take(&mut self.lex[nest].outer_join);
                self.lex[wrap].join_cond = self.lex[nest].join_cond.take();
                let tables = self.list_of(list);
                let at = tables.iter().position(|&t| t == nest).expect("it is in its list");
                tables[at] = wrap;
                place = (Some(wrap), JoinList::Nest(wrap));
                wrapped = Some(wrap);
            }
        }
        if c.is_anti {
            let tables = std::mem::take(self.list_of(place.1));
            let left = self.add_nest(block, "(aj-left-nest)", place, tables);
            self.list_of(place.1).push(left);
            outer_join = true;
        }
        // `merge_underlying_tables`
        let tables = std::mem::take(&mut self.lex[inner].table_nest);
        let name = if c.is_anti { "(aj-nest)" } else { "(sj-nest)" };
        let nest = self.add_nest(block, name, place, tables.clone());
        self.list_of(place.1).insert(0, nest);
        let select_number = self.lex[inner].select_number;
        let join = self.lex[nest].nested_join.as_mut().expect("it is a nest");
        (join.natural_join_processed, join.query_block_number) = (true, select_number);
        let count = self.lex[block].leaf_tables.len() as u32;
        let leaves = std::mem::take(&mut self.lex[inner].leaf_tables);
        for (i, &leaf) in leaves.iter().enumerate() {
            self.lex[leaf].dep_tables <<= count;
            self.lex[leaf].set_tableno(count + i as u32);
        }
        self.lex[block].leaf_tables.extend(leaves);
        let list = std::mem::take(&mut self.lex[inner].table_list);
        self.lex[block].table_list.extend(list);
        let (from, to) = {
            let i = &self.lex[inner];
            let counts = [
                i.derived_table_count,
                i.materialized_derived_table_count,
                i.table_func_count,
                i.partitioned_table_count,
                i.cond_count,
                i.between_count,
            ];
            (counts, &mut self.lex[block])
        };
        to.derived_table_count += from[0];
        to.materialized_derived_table_count += from[1];
        to.table_func_count += from[2];
        to.partitioned_table_count += from[3];
        to.cond_count += from[4];
        to.between_count += from[5];
        if outer_join {
            self.propagate_nullability(&tables, true);
        }
        // `build_sj_exprs`, then the equalities of the subquery with the outside.
        let (mut outers, mut inners) = (Vec::new(), Vec::new());
        if let ItemKind::Subselect(ItemSubselect {
            kind: SubselectKind::In { left },
            ..
        }) = self.items[c.item].kind
        {
            for (i, column) in self.lex.visible_fields(self.items, inner).into_iter().enumerate() {
                outers.push(self.items.element_index(left, i));
                inners.push(column);
            }
        }
        if let Some(cond) = self.lex[inner].where_cond {
            let rest = self.decorrelate(cond, &mut outers, &mut inners);
            self.lex[inner].where_cond = rest;
        }
        let mut nests = tables.clone();
        while let Some(t) = nests.pop() {
            if let Some(nest) = &self.lex[t].nested_join {
                nests.extend(&nest.tables);
            }
            let cond = self.lex[t]
                .join_cond
                .filter(|_| !self.lex.is_inner_table_of_outer_join(t));
            if let Some(cond) = cond {
                let rest = self.decorrelate(cond, &mut outers, &mut inners);
                self.lex[t].join_cond = Some(rest.unwrap_or_else(|| self.items.add(Item::bool(true))));
            }
        }
        self.exclude_level(block, c.query);
        let mut contexts = std::mem::take(&mut self.lex[inner].first_context);
        let own = self.lex[inner].context.expect("every block has one");
        if !contexts.contains(&own) {
            contexts.push(own);
        }
        for &c in &contexts {
            self.lex[c].query_block = Some(block);
        }
        self.lex[block].first_context.splice(0..0, contexts);
        self.repoint_join_nests(block, &tables);
        self.shift_nests(&tables, count, 0);
        let mut cond = self.lex[inner].where_cond.take();
        if let Some(cond) = cond {
            self.lex[nest].join_cond = Some(cond);
        }
        self.fix_after_pullout(block, inner);
        self.lex[nest].join_cond = None;
        let used = |r: &Self, i: ItemId| r.items[i].base.used_tables;
        let mut corr_tables = cond.map_or(0, |c| used(self, c));
        let mut nests = tables;
        while let Some(t) = nests.pop() {
            if let Some(nest) = &self.lex[t].nested_join {
                nests.extend(&nest.tables);
            }
            corr_tables |= self.lex[t].join_cond.map_or(0, |c| used(self, c));
            if let Some(query) = self.lex[t].derived.filter(|_| self.lex[t].uses_materialization()) {
                corr_tables |= self.lex[query].m_lateral_deps;
            }
            // MySQL does not see this and may materialize the rows of one document for all.
            if self.lex[t].table_function.is_some() {
                corr_tables |= self.lex[t].dep_tables;
            }
        }
        // `build_sj_cond`
        let (mut kept_outers, mut kept_inners, mut is_false) = (Vec::new(), Vec::new(), false);
        for (outer, inner) in outers.into_iter().zip(inners) {
            self.items.update_used_tables(outer);
            self.items.update_used_tables(inner);
            let mut equality = self.items.new_comparison(self.thd, Functype::Eq, outer, inner)?;
            self.fix_fields(&mut equality)?;
            corr_tables |= used(self, inner);
            if self.may_simplify(equality) {
                match self.eval_const_cond(equality)? {
                    true => continue,
                    false => is_false = true,
                }
            }
            kept_outers.push(outer);
            kept_inners.push(inner);
            cond = Some(match cond {
                Some(cond) => self.and_conds(cond, equality),
                None => equality,
            });
        }
        if is_false {
            (kept_outers, kept_inners) = (Vec::new(), Vec::new());
            cond = Some(self.items.add(Item::bool(false)));
        } else if kept_inners.is_empty() {
            let one = self.items.add(Item::int(1, false, 1));
            (kept_outers, kept_inners) = (vec![one], vec![one]);
        }
        let cond = match cond {
            Some(mut cond) => {
                self.items.apply_is_true(cond);
                self.fix_fields(&mut cond)?;
                cond
            }
            None => self.items.add(Item::bool(true)),
        };
        let join = self.lex[nest].nested_join.as_mut().expect("it is a nest");
        (join.sj_outer_exprs, join.sj_inner_exprs) = (kept_outers, kept_inners);
        join.sj_corr_tables = corr_tables & outer_tables;
        join.sj_depends_on = (corr_tables | self.items[cond].base.used_tables) & outer_tables;
        self.lex[nest].is_sj_or_aj_nest = true;
        if c.is_anti {
            self.lex[nest].outer_join = true;
            self.lex[nest].join_cond = Some(cond);
            if place.0.is_none() {
                let tables = std::mem::take(&mut self.lex[block].table_nest);
                let all = self.add_nest(block, "(nest_last_join)", place, tables);
                self.lex[block].table_nest = vec![all];
            }
            return Ok(wrapped);
        }
        let own = match place.0 {
            Some(e) => self.lex[e].join_cond,
            None => self.lex[block].where_cond,
        };
        let both = match own {
            Some(own) => {
                let mut both = self.and_conds(own, cond);
                self.items.apply_is_true(both);
                self.fix_fields(&mut both)?;
                both
            }
            None => cond,
        };
        match place.0 {
            Some(e) => self.lex[e].join_cond = Some(both),
            None => self.lex[block].where_cond = Some(both),
        }
        Ok(wrapped)
    }

    /// `decorrelate_condition`, `decorrelate_equality`: takes the equalities of an inner and an outer expression out of an AND.
    fn decorrelate(&mut self, cond: ItemId, outers: &mut Vec<ItemId>, inners: &mut Vec<ItemId>) -> Option<ItemId> {
        let parts = match &self.items[cond].kind {
            ItemKind::Cond(c) if c.is_and => c.list.clone(),
            _ => vec![cond],
        };
        let mut rest = Some(cond);
        for part in parts {
            let ItemKind::Func(f) = &self.items[part].kind else {
                continue;
            };
            if f.imp.functype() != Functype::Eq {
                continue;
            }
            let used = |i: usize| self.items[f.args[i]].base.used_tables & !INNER_TABLE_BIT;
            let is_outer = |i: usize| used(i) == OUTER_REF_TABLE_BIT;
            let is_inner = |i: usize| used(i) & (OUTER_REF_TABLE_BIT | RAND_TABLE_BIT) == 0;
            let outer = match () {
                () if is_outer(0) && is_inner(1) => 0,
                () if is_outer(1) && is_inner(0) => 1,
                () => continue,
            };
            if matches!(self.items[f.args[outer]].kind, ItemKind::Row(_)) {
                continue;
            }
            outers.push(f.args[outer]);
            inners.push(f.args[1 - outer]);
            rest = rest.and_then(|r| self.without_conjunct(r, part));
        }
        rest
    }
}
