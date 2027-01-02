// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_derived.cc, sql/sql_resolver.cc (resolve_placeholder_tables, merge_derived, fix_tables_after_pullout),
// sql/table.cc (Table_ref: field translation, keys of derived tables).

//! Queries in FROM: derived tables, views and common table expressions. One without groups, limits and the like becomes part of the query
//! around it (`merge_derived`); the rows of any other fill a table before they are read.

use crate::optimizer_switch::*;
use crate::sql_lex::*;
use crate::{Order, Resolver};
use errors::*;
use item::MarkColumns;
use item::*;
use parser::{OptHints, ViewCheck};
use session::query_options::*;
use session::{Reported, Sqlcom};
use std::sync::Arc;

/// `PLACEHOLDER_TABLE_ROW_ESTIMATE`
pub const PLACEHOLDER_TABLE_ROW_ESTIMATE: u64 = 2;

impl Resolver<'_> {
    /// `Query_block::resolve_placeholder_tables`
    pub(crate) fn resolve_placeholder_tables(
        &mut self,
        block: QueryBlockId,
        apply_semijoin: bool,
    ) -> Result<(), Reported> {
        for table in self.lex[block].table_list.clone() {
            if self.lex[table].table_function.is_some() {
                self.setup_table_function(table)?;
                continue;
            }
            let t = &self.lex[table];
            if !t.is_view_or_derived() || t.is_merged() || t.uses_materialization() {
                continue;
            }
            self.resolve_derived(block, table, apply_semijoin)?;
            self.lex.current_query_block = Some(block);
            if !self.lex.is_view_context_analysis() && self.is_mergeable(table) && self.merge_derived(block, table)? {
                continue;
            }
            if !self.has_table(table) {
                self.setup_materialized_derived_tmp_table(table)?;
            }
            self.check_materialized_derived_query_blocks(table);
            self.lex[block].materialized_derived_table_count += 1;
        }
        Ok(())
    }

    /// The view that INSERT names: its query is resolved and, if that can be, merged. Else the view is not insertable.
    pub fn resolve_view_for_insert(&mut self, block: QueryBlockId, table: TableId) -> Result<(), Reported> {
        self.resolve_derived(block, table, true)?;
        self.lex.current_query_block = Some(block);
        let is_merged = self.is_mergeable(table) && self.merge_derived(block, table)?;
        self.lex[table].insertable &= is_merged;
        Ok(())
    }

    /// `is_multiple_tables`
    pub fn is_multiple_tables(&self, table: TableId) -> bool {
        let below = &self.lex[table].merge_underlying_list;
        match below[..] {
            [] => false,
            [one] => self.is_multiple_tables(one),
            _ => true,
        }
    }

    /// `check_single_table`: the table below a merged view that has all of these columns; `None` if there are several.
    pub fn single_table_below(&self, table: TableId, map: u64, found: &mut Option<TableId>) -> bool {
        for &below in &self.lex[table].merge_underlying_list {
            let t = &self.lex[below];
            if t.is_view_or_derived() && t.is_merged() {
                if !self.single_table_below(below, map, found) {
                    return false;
                }
            } else if t.map & map != 0 && found.replace(below).is_some() {
                return false;
            }
        }
        true
    }

    /// `check_key_in_view`: the columns of the view have a unique key of the table, or all of its columns. Without that LIMIT may pick other
    /// rows than the ones meant (`updatable_views_with_limit`).
    pub fn has_key_in_view(&self, view: TableId, table: TableId) -> bool {
        let view = self.lex.top_table(view);
        let columns: Vec<(TableId, u16)> = (self.lex[view].field_translation.iter().flatten())
            .filter_map(|f| crate::field_for_view_update(self.items, self.items.slot(f.slot)))
            .collect();
        let has = |field: u16| columns.contains(&(table, field));
        let share = &self.tables[table].share;
        let is_usable = |key: &handler::Key| {
            key.flags & (handler::HA_NOSAME | handler::HA_NULL_PART_KEY) == handler::HA_NOSAME
                && key.user_parts().iter().all(|p| has(p.field_index))
        };
        share.keys.iter().any(is_usable) || (0..share.fields.len() as u16).all(has)
    }

    /// `Table_ref::resolve_derived`
    fn resolve_derived(&mut self, block: QueryBlockId, table: TableId, apply_semijoin: bool) -> Result<(), Reported> {
        let expression = self.lex[table].derived.expect("the caller looked");
        let is_lateral = self.lex[table].is_derived() && self.lex[expression].m_lateral_deps != 0;
        if is_lateral {
            self.lex[block].end_lateral_table = Some(table);
        }
        let saved = (self.lex.deny_window_func, self.lex.derived_tables_processing);
        (self.lex.deny_window_func, self.lex.derived_tables_processing) = (0, true);
        let result = self.resolve_derived_query(table, expression, apply_semijoin);
        (self.lex.deny_window_func, self.lex.derived_tables_processing) = saved;
        result?;
        if is_lateral {
            self.lex[block].end_lateral_table = None;
            self.lex[expression].m_lateral_deps &= !(INNER_TABLE_BIT | OUTER_REF_TABLE_BIT | RAND_TABLE_BIT);
        }
        Ok(())
    }

    fn resolve_derived_query(
        &mut self,
        table: TableId,
        expression: QueryExpressionId,
        apply_semijoin: bool,
    ) -> Result<(), Reported> {
        if let Some((clause, element)) = self.lex[table].common_table_expr
            && self.lex.with_clauses[clause as usize].list[element as usize].recursive
            && self.lex[expression].first_recursive.is_none()
        {
            self.check_recursive_query(table, expression)?;
        }
        self.lex[expression].derived_table = Some(table);
        if !self.lex[expression].prepared {
            let added = if apply_semijoin { 0 } else { SELECT_NO_SEMI_JOIN };
            self.prepare_expression(expression, added, 0)?;
        }
        let types = self.unit_column_types(expression);
        let names: Vec<Box<[u8]>> = match &self.lex[table].derived_column_names {
            Some(names) if names.len() != types.len() => {
                return Err(self.thd.my_error(ER_VIEW_WRONG_LIST, &[]));
            }
            Some(names) => names.clone(),
            None => (types.iter())
                .map(|&i| self.items[i].base.item_name.as_bytes().into())
                .collect(),
        };
        for (i, name) in names.iter().enumerate() {
            if names[..i].iter().any(|n| crate::same_name(n, name)) {
                return Err(self.thd.my_error(ER_DUP_FIELDNAME, &[(&**name).into()]));
            }
        }
        if self.lex[table].is_derived() {
            self.set_tables_readonly(expression);
        }
        Ok(())
    }

    fn unit_column_types(&self, expression: QueryExpressionId) -> Vec<ItemId> {
        let term = self.lex[expression]
            .query_term
            .expect("the query expression is complete");
        self.lex.column_types(self.items, term)
    }

    /// The rules for the form of a recursive query, and which of its blocks is the first recursive one.
    fn check_recursive_query(&mut self, table: TableId, expression: QueryExpressionId) -> Result<(), Reported> {
        let alias = self.lex[table].alias.clone();
        let top = self.lex[expression]
            .query_term
            .expect("the query expression is complete");
        let unsupported = |r: &mut Self, what: &str| Err(r.not_supported(what));
        if self.lex[top].term_type != QueryTermType::Union && !self.lex.is_simple(expression)
            || self.lex.is_simple(expression)
        {
            return Err(self
                .thd
                .my_error(ER_CTE_RECURSIVE_REQUIRES_UNION, &[(&alias[..]).into()]));
        }
        if self.lex[self.lex.global_parameters(expression)].is_ordered() {
            return unsupported(self, "ORDER BY over UNION in recursive Common Table Expression");
        }
        let blocks = self.lex[expression].query_blocks.clone();
        let (mut previous, mut last_non_recursive) = (false, None);
        for (i, &block) in blocks.iter().enumerate() {
            let is_recursive = self.lex[block].recursive_reference.is_some();
            if is_recursive {
                let is_child = |t: &QueryTerm| t.children.iter().any(|&c| self.lex[c].query_block == block);
                let parent = self
                    .lex
                    .query_terms
                    .iter()
                    .position(is_child)
                    .expect("it is an operand");
                let parent = &self.lex.query_terms[parent];
                let last_distinct = self.lex[top].last_distinct;
                if parent.term_type != QueryTermType::Union {
                    return Err(self.thd.my_error(ER_CTE_RECURSIVE_NOT_UNION, &[]));
                }
                if parent.parent.is_some() {
                    return unsupported(self, "right nested recursive query blocks, in Common Table Expression");
                }
                let b = &self.lex[block];
                if b.is_ordered() || b.has_limit() || b.is_distinct() {
                    let what = "ORDER BY / LIMIT / SELECT DISTINCT in recursive query block of Common Table Expression";
                    return unsupported(self, what);
                }
                if last_distinct == i && last_distinct > 0 && i + 1 < blocks.len() {
                    let what = "recursive query blocks with UNION DISTINCT then UNION ALL, in recursive Common Table Expression";
                    return unsupported(self, what);
                }
            } else {
                if previous {
                    let code = ER_CTE_RECURSIVE_REQUIRES_NONRECURSIVE_FIRST;
                    return Err(self.thd.my_error(code, &[(&alias[..]).into()]));
                }
                last_non_recursive = Some(i);
            }
            previous = is_recursive;
        }
        let Some(last) = last_non_recursive else {
            let code = ER_CTE_RECURSIVE_REQUIRES_NONRECURSIVE_FIRST;
            return Err(self.thd.my_error(code, &[(&alias[..]).into()]));
        };
        self.lex[expression].first_recursive = blocks.get(last + 1).copied();
        Ok(())
    }

    fn set_tables_readonly(&mut self, expression: QueryExpressionId) {
        for block in self.lex[expression].query_blocks.clone() {
            for t in self.lex[block].leaf_tables.clone() {
                (self.lex[t].updatable, self.lex[t].insertable) = (false, false);
            }
        }
    }

    /// `setup_materialized_derived_tmp_table`: the table for the rows, or, for a common table expression that has one, another view of it.
    pub(crate) fn setup_materialized_derived_tmp_table(&mut self, table: TableId) -> Result<(), Reported> {
        let expression = self.lex[table].derived.expect("the caller looked");
        self.lex[table].effective_algorithm = ViewAlgorithm::Temptable;
        (self.lex[table].updatable, self.lex[table].insertable) = (false, false);
        let cte = self.lex[table].common_table_expr;
        let known = cte.is_some_and(|(c, e)| !self.lex.with_clauses[c as usize].list[e as usize].tmp_tables.is_empty());
        if known {
            self.clone_tmp_table(table);
        } else {
            let types = self.unit_column_types(expression);
            let mut saved = Vec::new();
            if let Some(names) = self.lex[table].derived_column_names.clone() {
                for (&t, name) in types.iter().zip(&names) {
                    saved.push((t, self.items[t].base.item_name.clone()));
                    self.items[t].base.item_name.set(name);
                }
            }
            let term = self.lex[expression]
                .query_term
                .expect("the query expression is complete");
            let directly = self.lex.can_materialize_directly_into_result(expression);
            let distinct = directly && self.lex[term].last_distinct > 0;
            let first = self.lex[expression].query_blocks[0];
            let alias = String::from_utf8_lossy(&self.lex[table].alias).into_owned();
            let is_recursive = self.lex[expression].first_recursive.is_some();
            let operation = directly.then_some(term);
            let made = self.create_result_table(table, first, &types, distinct, operation, &alias, is_recursive);
            for (t, name) in saved {
                self.items[t].base.item_name = name;
            }
            made?;
            if let Some((c, e)) = cte {
                self.lex.with_clauses[c as usize].list[e as usize]
                    .tmp_tables
                    .push(table);
            }
        }
        let is_inner = self.lex.is_inner_table_of_outer_join(table);
        if is_inner && self.lex[table].nullable {
            self.tables[table].nullable = true;
        }
        let deps = self.lex[expression].m_lateral_deps;
        self.lex[table].dep_tables |= deps;
        let keys = self.tables[table].share.keys.len();
        let visible = if keys >= 64 { !0 } else { (1 << keys) - 1 };
        self.lex[table].keys_in_use_for_query = visible;
        self.lex[table].keys_in_use_for_group_by = visible;
        self.lex[table].keys_in_use_for_order_by = visible;
        Ok(())
    }

    /// `Common_table_expr::clone_tmp_table`: a table on the same rows as those of the other references.
    fn clone_tmp_table(&mut self, table: TableId) {
        let (c, e) = self.lex[table].common_table_expr.expect("the caller looked");
        let cte = &mut self.lex.with_clauses[c as usize].list[e as usize];
        let first = cte.tmp_tables[0];
        cte.tmp_tables.push(table);
        let first = &self.tables[first];
        let mut clone = handler::Table::new(first.share.clone());
        clone.use_all_columns();
        clone.restore_default_values();
        clone.hash_field = first.hash_field;
        clone.hidden_field_count = first.hidden_field_count;
        clone.set_not_started();
        let place = table.0 as usize;
        if self.tables.tables.len() <= place {
            self.tables.tables.resize_with(place + 1, || None);
        }
        self.tables.tables[place] = Some(Box::new(clone));
    }

    /// `substitute_recursive_reference`: it reads the rows made so far, and is no derived table any more.
    pub(crate) fn substitute_recursive_reference(&mut self, table: TableId) -> Result<(), Reported> {
        self.clone_tmp_table(table);
        if let Some(expression) = self.lex[table].derived.take()
            && let Some(block) = self.lex[expression].outer_query_block
        {
            self.lex[block].inner_query_expressions.retain(|&e| e != expression);
        }
        Ok(())
    }

    /// `check_materialized_derived_query_blocks`: every column that it selects is read.
    fn check_materialized_derived_query_blocks(&mut self, table: TableId) {
        let expression = self.lex[table].derived.expect("the caller looked");
        self.set_tables_readonly(expression);
        for block in self.lex[expression].query_blocks.clone() {
            for item in self.lex[block].fields.clone() {
                self.mark_fields_of(item, MarkColumns::Read);
            }
        }
    }

    // Merging.

    /// `Table_ref::is_mergeable`
    fn is_mergeable(&self, table: TableId) -> bool {
        let t = &self.lex[table];
        let expression = t.derived.expect("the caller looked");
        if t.algorithm() == ViewAlgorithm::Temptable {
            return false;
        }
        if let Some((c, e)) = t.common_table_expr {
            let count = self.lex.with_clauses[c as usize].list[e as usize].references.len();
            if count >= 2 && self.lex[expression].uncacheable & UNCACHEABLE_RAND != 0 {
                return false;
            }
        }
        let first = self.lex[expression].query_blocks[0];
        self.lex.is_mergeable(expression) && self.lex[first].qualify_cond.is_none()
    }

    /// `merge_heuristic`: a subquery that would run for each row, or an assignment to a variable, speaks against merging.
    fn merge_heuristic(&self, expression: QueryExpressionId) -> bool {
        let depends = |&&i: &&ItemId| {
            let base = &self.items[i].base;
            base.has(PROP_SUBQUERY) && !base.const_for_execution()
        };
        let block = self.lex[expression].query_blocks[0];
        self.lex.set_var_list.is_empty() && !self.lex.visible_fields(self.items, block).iter().any(|i| depends(&i))
    }

    /// `Query_block::merge_derived`; `false`: it is not to be merged.
    fn merge_derived(&mut self, block: QueryBlockId, table: TableId) -> Result<bool, Reported> {
        let expression = self.lex[table].derived.expect("the caller looked");
        let inner = self.lex[expression].query_blocks[0];
        if self.lex[table].algorithm() == ViewAlgorithm::Undefined {
            let may = self.lex[table].is_view || self.lex[block].allow_merge_derived;
            let wanted = may && self.merge_heuristic(expression);
            let switch = if wanted { OPTIMIZER_SWITCH_DERIVED_MERGE } else { 0 };
            if !self
                .lex
                .hint_table_state(self.thd, table, OptHints::DerivedMerge, switch)
            {
                return Ok(false);
            }
        }
        let straight = self.lex[block].active_options & SELECT_STRAIGHT_JOIN != 0;
        if straight && self.has_semijoin_nests(&self.lex[inner].table_nest) {
            return Ok(false);
        }
        let (own, more) = (self.lex[block].leaf_tables.len(), self.lex[inner].leaf_tables.len());
        if (own + more) as u32 > MAX_TABLES + 1 {
            return Ok(false);
        }
        self.lex[table].effective_algorithm = ViewAlgorithm::Merge;
        let table_adjust = self.lex[table].tableno;
        let underlying = std::mem::take(&mut self.lex[inner].table_list);
        if self.lex[table].is_view {
            let outer_joined = underlying.iter().any(|&t| self.lex.is_inner_table_of_outer_join(t));
            let updatable = underlying.iter().any(|&t| self.lex[t].updatable) && !outer_joined;
            let insertable = underlying.iter().all(|&t| self.lex[t].insertable) && !outer_joined;
            self.lex[table].updatable |= updatable;
            self.lex[table].insertable |= insertable;
        }
        self.lex[table].merge_underlying_list = underlying;
        // `merge_underlying_tables`
        let nest = std::mem::take(&mut self.lex[inner].table_nest);
        for &t in &nest {
            self.lex[t].embedding = Some(table);
            self.lex[t].join_list = JoinList::Nest(table);
        }
        self.lex[table].nested_join = Some(NestedJoin {
            tables: nest.clone(),
            ..Default::default()
        });
        let leaves = std::mem::take(&mut self.lex[inner].leaf_tables);
        for &leaf in &leaves {
            self.lex[leaf].dep_tables <<= table_adjust;
        }
        let place = self.lex[block].leaf_tables.iter().position(|&t| t == table);
        let place = place.expect("it is a table of the query");
        self.lex[block].leaf_tables.splice(place..=place, leaves);
        let counts = {
            let b = &self.lex[inner];
            (
                b.derived_table_count,
                b.table_func_count,
                b.materialized_derived_table_count,
                b.cond_count,
                b.between_count,
            )
        };
        let having_items = self.lex[inner].select_n_having_items;
        let b = &mut self.lex[block];
        b.derived_table_count += counts.0;
        b.table_func_count += counts.1;
        b.materialized_derived_table_count += counts.2;
        b.cond_count += counts.3;
        b.between_count += counts.4;
        b.select_n_having_items += having_items;
        if self.lex.is_inner_table_of_outer_join(table) && self.lex[table].nullable {
            self.propagate_nullability(&nest, true);
        }
        // `merge_where`
        if let Some(cond) = self.lex[inner].where_cond {
            self.lex[table].derived_where_cond = Some(cond);
            let both = match self.lex[table].join_cond {
                Some(own) => self.and_conds(own, cond),
                None => cond,
            };
            self.lex[table].join_cond = Some(both);
        }
        self.create_field_translation(table, inner);
        self.exclude_level(block, expression);
        self.lex[table].derived = None;
        self.lex[table].was_derived = true;
        self.merge_contexts(block, inner);
        self.repoint_join_nests(block, &nest);
        self.remap_tables(block);
        self.shift_nests(&[table], table_adjust, self.lex[expression].m_lateral_deps);
        self.fix_after_pullout(block, inner);
        if self.lex[inner].is_ordered() {
            let is_dml = matches!(self.lex.sql_command, Sqlcom::Select | Sqlcom::Update | Sqlcom::Delete);
            let own = self.lex[block].master.expect("it is part of a query");
            let b = &self.lex[block];
            let keeps_order = is_dml
                && self.lex.is_simple(own)
                && !b.is_grouped()
                && !b.is_distinct()
                && !b.is_ordered()
                && b.table_list.len() == 1;
            let order = std::mem::take(&mut self.lex[inner].order_list);
            if keeps_order {
                if !self.lex.derived_tables_processing {
                    for item in order.iter().map(|o| self.items.slot(o.item)).collect::<Vec<_>>() {
                        self.mark_fields_of(item, self.lex.mark_used_columns);
                    }
                }
                self.lex[block].order_list = order.into_iter().map(|o| self.own_slot(o)).collect();
            }
        }
        let fulltext = std::mem::take(&mut self.lex[inner].ftfunc_list);
        self.lex[block].ftfunc_list.extend(fulltext);
        self.lex[expression].m_lateral_deps = 0;
        Ok(true)
    }

    /// An order of another query block, with a place of its own instead of that in the select list there.
    fn own_slot(&mut self, mut order: Order) -> Order {
        let item = self.items.slot(order.item);
        self.items[item].base.hidden = false;
        order.item = self.items.add_slot(item);
        order.in_field_list = false;
        order
    }

    fn has_semijoin_nests(&self, nest: &[TableId]) -> bool {
        nest.iter().any(|&t| {
            let inner = self.lex[t].nested_join.as_ref();
            self.lex[t].is_sj_or_aj_nest || inner.is_some_and(|n| self.has_semijoin_nests(&n.tables))
        })
    }

    /// `create_field_translation`
    fn create_field_translation(&mut self, table: TableId, inner: QueryBlockId) {
        let names = self.lex[table].derived_column_names.clone();
        let fields = self.lex.visible_fields(self.items, inner);
        let mut translation = Vec::with_capacity(fields.len());
        for (i, item) in fields.into_iter().enumerate() {
            let name = match &names {
                Some(names) => names[i][..].into(),
                None => self.items[item].base.item_name.as_bytes().into(),
            };
            let slot = self.items.add_slot(item);
            translation.push(FieldTranslator { slot, name });
        }
        self.lex[table].field_translation = Some(translation);
    }

    /// `merge_contexts`: names in `inner` belong to `outer` from now on.
    pub(crate) fn merge_contexts(&mut self, outer: QueryBlockId, inner: QueryBlockId) {
        let mut contexts = std::mem::take(&mut self.lex[inner].first_context);
        let own = self.lex[inner].context.expect("every block has one");
        if !contexts.contains(&own) {
            contexts.push(own);
        }
        for &c in &contexts {
            self.lex[c].query_block = Some(outer);
        }
        self.lex[outer].first_context.splice(0..0, contexts);
    }

    /// `Query_expression::exclude_level`: the queries in it belong to the block around it now.
    pub(crate) fn exclude_level(&mut self, outer: QueryBlockId, expression: QueryExpressionId) {
        let mut moved = Vec::new();
        for block in self.lex[expression].query_blocks.clone() {
            let context = self.lex[block].context;
            for inner in std::mem::take(&mut self.lex[block].inner_query_expressions) {
                self.lex[inner].outer_query_block = Some(outer);
                let global = self.lex.global_parameters(inner);
                for b in self.lex[inner].query_blocks.clone().into_iter().chain([global]) {
                    let c = self.lex[b].context.expect("every block has one");
                    if self.lex[c].outer_context == context {
                        self.lex[c].outer_context = self.lex[outer].context;
                    }
                }
                moved.push(inner);
            }
        }
        let list = &mut self.lex[outer].inner_query_expressions;
        match list.iter().position(|&e| e == expression) {
            Some(place) => {
                list.splice(place..=place, moved);
            }
            None => list.extend(moved),
        }
    }

    pub(crate) fn repoint_join_nests(&mut self, block: QueryBlockId, nest: &[TableId]) {
        for &t in nest {
            self.lex[t].query_block = Some(block);
            if let Some(inner) = &self.lex[t].nested_join {
                let tables = inner.tables.clone();
                self.repoint_join_nests(block, &tables);
            }
        }
    }

    /// `Query_block::remap_tables`
    pub(crate) fn remap_tables(&mut self, block: QueryBlockId) {
        let mut tableno = 0;
        let leaves = self.lex[block].leaf_tables.clone();
        // The table that INSERT ... SELECT writes is numbered apart from those it reads.
        let insert_leaf = self.lex.insert_table_leaf.filter(|t| leaves.first() == Some(t));
        for (i, &t) in leaves.iter().enumerate() {
            if insert_leaf.is_some() && i == 1 && self.lex.insert_table.is_some() {
                tableno = 0;
            }
            self.lex[t].set_tableno(tableno);
            tableno += 1;
        }
    }

    /// The part of `fix_tables_after_pullout` that is about the numbers of tables in nests.
    pub(crate) fn shift_nests(&mut self, tables: &[TableId], table_adjust: u32, lateral_deps: TableMap) {
        for &t in tables {
            if let Some(nest) = &mut self.lex[t].nested_join {
                nest.sj_corr_tables = nest.sj_corr_tables << table_adjust | lateral_deps;
                nest.sj_depends_on = nest.sj_depends_on << table_adjust | lateral_deps;
                let inner = nest.tables.clone();
                self.shift_nests(&inner, table_adjust, lateral_deps);
            }
        }
    }

    /// `fix_after_pullout` of everything in `parent`: what named `removed` names `parent` now, and the tables used are gathered again by their new
    /// numbers.
    pub(crate) fn fix_after_pullout(&mut self, parent: QueryBlockId, removed: QueryBlockId) {
        for i in 0..self.items.len() {
            let id = ItemId(i);
            let ident = match &mut self.items[id].kind {
                ItemKind::Field(f) => &mut f.ident,
                ItemKind::Ref(r) => &mut r.ident,
                _ => continue,
            };
            if let Some(from) = ident.depended_from.filter(|&from| from == removed || from == parent) {
                let of_context = self
                    .lex
                    .contexts
                    .get(ident.context as usize)
                    .and_then(|c| c.query_block);
                let own = of_context == Some(parent) || of_context == Some(removed);
                ident.depended_from = if own {
                    None
                } else {
                    Some(if from == removed { parent } else { from })
                };
            }
        }
        self.refresh_used_tables(parent);
        // `Table_function::fix_after_pullout`
        for table in self.lex[parent].leaf_tables.clone() {
            if let Some(function) = &self.lex[table].table_function {
                let source = function.source;
                self.items.update_used_tables(source);
                self.lex[table].dep_tables = self.items[source].base.used_tables;
            }
        }
    }

    /// The tables used by all expressions of a block, those of the queries in it first.
    pub(crate) fn refresh_used_tables(&mut self, block: QueryBlockId) {
        let leaves = self.lex[block].leaf_tables.clone();
        for i in 0..self.items.len() {
            let id = ItemId(i);
            if let ItemKind::Field(f) = &self.items[id].kind
                && let Some(t) = f.table
                && leaves.contains(&t)
            {
                let map = match f.ident.depended_from {
                    Some(_) => OUTER_REF_TABLE_BIT,
                    None => self.lex[t].map,
                };
                let base = &mut self.items[id].base;
                (base.used_tables, base.not_null_tables) = (map, map);
                base.nullable |= self.lex[t].nullable;
            }
        }
        for expression in self.lex[block].inner_query_expressions.clone() {
            self.refresh_subquery(block, expression);
        }
        let mut roots = self.lex.expressions_of(self.items, block);
        let mut nests = self.lex[block].table_nest.clone();
        while let Some(t) = nests.pop() {
            roots.extend(self.lex[t].derived_where_cond);
            roots.extend(self.lex[t].join_cond);
            let translation = self.lex[t].field_translation.iter().flatten();
            roots.extend(translation.map(|f| self.items.slot(f.slot)));
            if let Some(nest) = &self.lex[t].nested_join {
                nests.extend(&nest.tables);
                roots.extend(nest.sj_outer_exprs.iter().chain(&nest.sj_inner_exprs));
            }
        }
        for t in self.lex[block].table_list.clone() {
            let translation = self.lex[t].field_translation.iter().flatten();
            roots.extend(translation.map(|f| self.items.slot(f.slot)));
            roots.extend(self.lex[t].join_cond);
        }
        for root in roots {
            self.items.update_used_tables(root);
        }
    }

    /// Which tables of `block`, and whether any further out, the query inside it depends on.
    fn refresh_subquery(&mut self, block: QueryBlockId, expression: QueryExpressionId) {
        let level = self.lex[block].nest_level;
        let mut used = 0;
        let lex = &*self.lex;
        lex.walk_expression(self.items, expression, &mut |items, id| {
            let (from, table) = match &items[id].kind {
                ItemKind::Field(f) => (f.ident.depended_from, f.table),
                ItemKind::Ref(r) => (r.ident.depended_from, None),
                _ => (None, None),
            };
            match from {
                Some(from) if from == block => {
                    used |= match table {
                        Some(t) => lex[t].map,
                        None => {
                            let ItemKind::Ref(r) = &items[id].kind else {
                                return false;
                            };
                            items[items.ref_item(r)].base.used_tables
                        }
                    }
                }
                Some(from) if lex[from].nest_level < level => used |= OUTER_REF_TABLE_BIT,
                _ => {}
            }
            false
        });
        self.lex[expression].subquery_used_tables = used;
        if let Some(item) = self.lex[expression].item {
            let own = self.items[item].base.used_tables & (INNER_TABLE_BIT | RAND_TABLE_BIT);
            let mut all = own | used;
            // The left operand of IN, ANY and ALL.
            for left in self.items.children(item) {
                self.items.update_used_tables(left);
                all |= self.items[left].base.used_tables;
            }
            self.items[item].base.used_tables = all;
            if let ItemKind::Subselect(s) = &mut self.items[item].kind {
                s.query_tables = own | used;
            }
        }
        if self.lex[expression].derived_table.is_some() && self.lex[expression].m_lateral_deps != 0 {
            let deps = used & !(INNER_TABLE_BIT | OUTER_REF_TABLE_BIT | RAND_TABLE_BIT);
            self.lex[expression].m_lateral_deps = deps;
            let table = self.lex[expression].derived_table.expect("just asked");
            self.lex[table].dep_tables |= deps;
        }
    }

    /// `Table_ref::prepare_check_option`: the condition for rows that are written through a view (`TableRef::check_option`), with those of the
    /// views below it that ask for one, or of all when this one is CASCADED.
    pub fn prepare_check_option(&mut self, table: TableId, is_cascaded: bool) -> Result<(), Reported> {
        let with_check = self.lex[table].view.as_ref().map_or(ViewCheck::None, |v| v.with_check);
        let is_cascaded = is_cascaded || with_check == ViewCheck::Cascaded;
        let underlying = self.lex[table].merge_underlying_list.clone();
        for &t in underlying.iter().filter(|&&t| self.lex[t].is_view).collect::<Vec<_>>() {
            self.prepare_check_option(t, is_cascaded)?;
        }
        if self.lex[table].check_option_processed {
            return Ok(());
        }
        self.lex[table].check_option_processed = true;
        let mut parts = Vec::new();
        if with_check != ViewCheck::None || is_cascaded {
            self.merge_join_conditions(table, &mut parts);
        }
        parts.extend(underlying.iter().filter_map(|&t| self.lex[t].check_option));
        let saved = std::mem::replace(&mut self.lex.where_, "check option");
        let cond = self.and_all(parts);
        self.lex.where_ = saved;
        self.lex[table].check_option = cond?;
        Ok(())
    }

    /// `merge_join_conditions`: the conditions of the view and of the joins in it, but not of the views in it. They are copied, for the optimizer
    /// changes those of the query.
    fn merge_join_conditions(&mut self, table: TableId, out: &mut Vec<ItemId>) {
        if let Some(cond) = self.lex[table].join_cond {
            let copy = self.clone_item(cond);
            out.push(copy);
        }
        let inner = self.lex[table].nested_join.as_ref().map(|n| n.tables.clone());
        for t in inner.unwrap_or_default() {
            if !self.lex[t].is_view {
                self.merge_join_conditions(t, out);
            }
        }
    }

    // Conditions that go into a derived table.

    /// `push_conditions_to_derived_tables`
    pub(crate) fn push_conditions_to_derived_tables(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        if self.lex[block].materialized_derived_table_count > 0 {
            for t in self.lex[block].leaf_tables.clone() {
                if let Some(cond) = self.lex[block].where_cond
                    && self.can_push_condition_to_derived(t)
                {
                    let rest = self.push_condition(cond, t)?;
                    self.lex[block].where_cond = rest;
                }
            }
        }
        for inner in self.lex[block].inner_query_expressions.clone() {
            for b in self.lex[inner].query_blocks.clone() {
                self.push_conditions_to_derived_tables(b)?;
            }
        }
        Ok(())
    }

    /// `can_push_condition_to_derived`
    fn can_push_condition_to_derived(&self, table: TableId) -> bool {
        let t = &self.lex[table];
        let Some(expression) = t.derived.filter(|_| t.uses_materialization()) else {
            return false;
        };
        let e = &self.lex[expression];
        let shared = t.common_table_expr.is_some_and(|(c, i)| {
            let cte = &self.lex.with_clauses[c as usize].list[i as usize];
            cte.references.len() >= 2 || cte.recursive
        });
        let global = self.lex.global_parameters(expression);
        let has_limit = |&b: &QueryBlockId| self.lex[b].select_limit.is_some() || self.lex[b].offset_limit.is_some();
        let switch = OPTIMIZER_SWITCH_DERIVED_CONDITION_PUSHDOWN;
        self.lex
            .hint_table_state(self.thd, table, OptHints::DerivedConditionPushdown, switch)
            && !e.query_blocks.iter().chain([&global]).any(has_limit)
            && !self.lex.is_inner_table_of_outer_join(table)
            && !shared
            && self.lex.set_var_list.is_empty()
            && !e.reject_multiple_rows
    }

    fn and_parts(&self, cond: ItemId, out: &mut Vec<ItemId>) {
        match &self.items[cond].kind {
            ItemKind::Cond(c) if c.is_and => c.list.iter().for_each(|&c| self.and_parts(c, out)),
            _ => out.push(cond),
        }
    }

    fn and_all(&mut self, parts: Vec<ItemId>) -> Result<Option<ItemId>, Reported> {
        Ok(match parts[..] {
            [] => None,
            [one] => Some(one),
            _ => {
                let mut all = self.items.new_cond(true, parts);
                self.items.apply_is_true(all);
                self.fix_fields(&mut all)?;
                Some(all)
            }
        })
    }

    /// `Condition_pushdown::make_cond_for_derived`: gives what stays.
    fn push_condition(&mut self, cond: ItemId, table: TableId) -> Result<Option<ItemId>, Reported> {
        let expression = self.lex[table].derived.expect("the caller looked");
        let mut parts = Vec::new();
        self.and_parts(cond, &mut parts);
        let (pushed, mut rest): (Vec<_>, Vec<_>) =
            parts.into_iter().partition(|&p| self.may_push(p, table, expression));
        if pushed.is_empty() {
            return Ok(Some(cond));
        }
        let blocks = self.lex[expression].query_blocks.clone();
        let is_set_operation = !self.lex.is_simple(expression);
        for block in blocks {
            let (mut to_where, mut to_having) = (Vec::new(), Vec::new());
            for &part in &pushed {
                let columns = self.columns_in(part, table);
                let b = &self.lex[block];
                let exprs: Vec<_> = columns.iter().map(|&c| self.derived_expr(block, table, c)).collect();
                let window_keeps = !b.windows.is_empty() && !self.all_in_partitions(block, &exprs);
                if window_keeps {
                    if !rest.contains(&part) {
                        rest.push(part);
                    }
                    continue;
                }
                let is_grouped = b.is_grouped();
                let by_group = || {
                    let grouped = |&e: &ItemId| {
                        let same = |o: &Order| self.items.eq(self.items.slot(o.item), e);
                        b.group_list.iter().any(same)
                    };
                    b.is_explicitly_grouped() && !b.is_non_primitive_grouped() && exprs.iter().all(grouped)
                };
                let goes_to_where = !is_grouped || by_group();
                let part = if is_set_operation { self.clone_item(part) } else { part };
                if goes_to_where {
                    to_where.push(part);
                } else {
                    to_having.push(part);
                }
            }
            self.attach_pushed(block, table, to_where, false)?;
            self.attach_pushed(block, table, to_having, true)?;
        }
        self.and_all(rest)
    }

    /// `extract_cond_for_table` of the condition for the derived table.
    fn may_push(&self, cond: ItemId, table: TableId, expression: QueryExpressionId) -> bool {
        let base = &self.items[cond].base;
        let pseudo = INNER_TABLE_BIT | OUTER_REF_TABLE_BIT | RAND_TABLE_BIT;
        if base.const_item()
            || base.has(PROP_AGGREGATION)
            || base.used_tables & !pseudo != self.lex[table].map && !base.const_for_execution()
            || base.used_tables & RAND_TABLE_BIT != 0
            // Materialization takes it out again, which it could not in there.
            || self.items.created_by_in2exists(cond)
        {
            return false;
        }
        // `is_valid_for_pushdown`
        let refused = self.walk_all(cond, &mut |items, id| match &items[id].kind {
            ItemKind::Field(f) if f.table == Some(table) => self.lex[expression].query_blocks.iter().any(|&b| {
                let inner = &items[self.derived_expr(b, table, f.field_index)];
                let e = &inner.base;
                items[id].result_type() != inner.result_type()
                    || e.used_tables & RAND_TABLE_BIT != 0
                    || e.has(PROP_SUBQUERY | PROP_STORED_PROGRAM)
            }),
            // The table is filled once, not for each row of a table further out.
            ItemKind::Field(_) => true,
            ItemKind::Subselect(_) | ItemKind::SpLocal { .. } => true,
            ItemKind::Row(_) => !items[id].base.const_item(),
            _ => false,
        });
        !refused
    }

    fn columns_in(&self, cond: ItemId, table: TableId) -> Vec<u16> {
        let mut columns = Vec::new();
        self.items.walk(cond, Walk::Postfix, &mut |items, id| {
            if let ItemKind::Field(f) = &items[id].kind
                && f.table == Some(table)
            {
                columns.push(f.field_index);
            }
            false
        });
        columns
    }

    /// `get_derived_expr`
    fn derived_expr(&self, block: QueryBlockId, table: TableId, field_index: u16) -> ItemId {
        let first = self.tables[table].hidden_field_count;
        self.lex.visible_fields(self.items, block)[(field_index - first) as usize]
    }

    /// `check_column_in_window_functions`: every window has these among what it is partitioned by.
    fn all_in_partitions(&self, block: QueryBlockId, exprs: &[ItemId]) -> bool {
        self.lex[block].windows.iter().all(|&w| {
            let partition = &self.lex.windows[w as usize].partition_by;
            exprs
                .iter()
                .all(|&e| partition.iter().any(|o| self.items.eq(self.items.slot(o.item), e)))
        })
    }

    /// `replace_columns_in_cond`, `attach_cond_to_derived`
    fn attach_pushed(
        &mut self,
        block: QueryBlockId,
        table: TableId,
        parts: Vec<ItemId>,
        having: bool,
    ) -> Result<(), Reported> {
        if parts.is_empty() {
            return Ok(());
        }
        let context = self.lex[block].context.expect("every block has one");
        let mut new = Vec::with_capacity(parts.len());
        for part in parts {
            let mut replaced = Vec::new();
            let mut used = Vec::new();
            self.items.walk(part, Walk::Postfix, &mut |items, id| {
                if let ItemKind::Field(f) = &items[id].kind
                    && f.table == Some(table)
                {
                    used.push((id, f.field_index));
                }
                false
            });
            for (id, column) in used {
                let expr = self.derived_expr(block, table, column);
                let new = if having {
                    let place = self
                        .lex
                        .visible_fields(self.items, block)
                        .iter()
                        .position(|&f| f == expr);
                    let slot = self.lex[block].base_ref_items[place.expect("it is selected")];
                    let ident = ItemIdent {
                        context: context.0,
                        field_name: self.items[expr].base.item_name.as_bytes().into(),
                        ..Default::default()
                    };
                    self.items.new_ref(slot, RefKind::Direct, ident)
                } else {
                    self.clone_item(expr)
                };
                replaced.push((id, new));
            }
            let find = |id: ItemId| replaced.iter().find(|(old, _)| *old == id).map(|(_, new)| *new);
            let item = self.items.transform(part, &mut |_, id| Ok(find(id).unwrap_or(id)))?;
            self.items.update_used_tables(item);
            new.push(item);
        }
        let own = match having {
            true => self.lex[block].having_cond,
            false => self.lex[block].where_cond,
        };
        let mut parts: Vec<_> = own.into_iter().collect();
        parts.extend(new);
        let saved = self.lex.current_query_block.replace(block);
        self.lex[block].having_fix_field = having;
        let all = self.and_all(parts);
        self.lex[block].having_fix_field = false;
        self.lex.current_query_block = saved;
        let all = all?;
        self.lex[block].cond_count += 1;
        match having {
            true => self.lex[block].having_cond = all,
            false => self.lex[block].where_cond = all,
        }
        Ok(())
    }

    /// `Query_block::clone_expression`: a copy of an expression without aggregates and subqueries.
    pub(crate) fn clone_item(&mut self, item: ItemId) -> ItemId {
        let base = self.items[item].base.clone();
        let kind = match &self.items[item].kind {
            ItemKind::Func(f) => ItemKind::Func(ItemFunc {
                args: f.args.clone(),
                imp: f.imp.boxed_clone(),
            }),
            ItemKind::Cond(c) => ItemKind::Cond(c.clone()),
            ItemKind::Row(list) => ItemKind::Row(list.clone()),
            ItemKind::Field(f) => ItemKind::Field(f.clone()),
            ItemKind::Ref(r) => {
                // What it refers to is copied in its place.
                let target = self.items.ref_item(r);
                return self.clone_item(target);
            }
            _ => return item,
        };
        let children = self.items.children(item);
        let new = self.items.add(Item { base, kind });
        if self.items.as_match(new).is_some() {
            // No list has the copy, so it takes its result from what it is copied from.
            self.items.set_match_master(new, item);
        }
        for (i, child) in children.into_iter().enumerate() {
            let copy = self.clone_item(child);
            self.items.set_child(new, i, copy);
        }
        new
    }

    // Keys of derived tables.

    /// `Table_ref::materializable_is_const`: with one row at most it is filled now, and its columns are constants.
    pub(crate) fn materializable_is_const(&self, table: TableId) -> bool {
        let expression = self.lex[table].derived.expect("the caller looked");
        let first = self.lex[expression].query_blocks[0];
        self.lex[expression].estimated_rowcount <= 1
            && self.lex[first].active_options & OPTION_NO_SUBQUERY_DURING_OPTIMIZATION == 0
    }

    /// `Table_ref::optimize_derived`
    pub(crate) fn optimize_derived(&mut self, table: TableId) -> Result<(), Reported> {
        let expression = self.lex[table].derived.expect("the caller looked");
        self.optimize_expression_for(expression, Some(table))?;
        if self.materializable_is_const(table) && !self.tables[table].materialized {
            self.materialize_derived(table)?;
        }
        Ok(())
    }

    /// `create_materialized_table`, `materialize_derived`: fills the table while the query around it is optimized.
    fn materialize_derived(&mut self, table: TableId) -> Result<(), Reported> {
        let scan = crate::AccessPath::table_scan(table);
        let path = self.access_path_for_derived_table(table, Vec::new(), scan);
        let block = self.lex[table].query_block.expect("it stands in a query");
        let mut root = path.create_iterator(self.lex, self.tables, block);
        self.eval(|cx| root.init(cx))
    }

    /// `Query_block::generate_derived_keys`, `Table_ref::generate_keys`: an index for each set of columns that conditions compare. `columns`: a pair of
    /// the other table and the column.
    pub(crate) fn generate_derived_keys(&mut self, table: TableId, wanted: &[(TableMap, u16)]) {
        if self.is_created_on_same_rows(table) {
            return;
        }
        let block = self.lex[table].query_block.expect("it stands in a query").0;
        let share = &self.tables[table].share;
        let owner = share.owner_of_tmp_keys.unwrap_or((block, share.keys.len() as u32));
        if owner.0 != block {
            return;
        }
        let mut keys: Vec<(TableMap, Vec<u16>)> = Vec::new();
        for &(by, column) in wanted {
            let place = match keys
                .iter()
                .position(|(k, _)| if by == 0 { *k == 0 } else { k & by != 0 })
            {
                Some(place) => place,
                None => {
                    keys.push((by, Vec::new()));
                    keys.len() - 1
                }
            };
            let columns = &mut keys[place].1;
            if columns.len() < handler::MAX_REF_PARTS as usize && !columns.contains(&column) {
                columns.push(column);
            }
        }
        // `Derived_key_comp`
        keys.sort_by_key(|(by, _)| *by);
        let count = self.tables[table].share.fields.len() as u32;
        for (_, columns) in keys {
            let mut set = handler::Bitmap::new(count);
            columns.iter().for_each(|&c| set.set(c.into()));
            for t in self.tables_on_same_rows(table) {
                if let Some(key) = self.tables[t].add_tmp_key(&set)
                    && self.lex[t].query_block == self.lex[table].query_block
                {
                    let r = &mut self.lex[t];
                    r.keys_in_use_for_query |= 1 << key;
                    r.keys_in_use_for_group_by |= 1 << key;
                    r.keys_in_use_for_order_by |= 1 << key;
                    if columns.len() as u32 == count {
                        r.covering_keys |= 1 << key;
                    }
                }
            }
        }
        let share = &mut self.tables[table].share;
        if !share.keys.is_empty() {
            Arc::make_mut(share).owner_of_tmp_keys = Some(owner);
        }
        let share = share.clone();
        for t in self.tables_on_same_rows(table) {
            self.tables[t].share = share.clone();
            self.refresh_share(t);
        }
    }

    /// The references to a common table expression that have a table, or just the derived table.
    pub(crate) fn tables_on_same_rows(&self, table: TableId) -> Vec<TableId> {
        match self.lex[table].common_table_expr {
            Some((c, e)) => self.lex.with_clauses[c as usize].list[e as usize].tmp_tables.clone(),
            None => vec![table],
        }
    }

    /// The engine has made the table, for this reference or another one: its keys stay as they are.
    pub(crate) fn is_created_on_same_rows(&self, table: TableId) -> bool {
        let is_created = |&t: &TableId| self.tables[t].created;
        self.tables_on_same_rows(table).iter().any(is_created)
    }

    /// The items of a table see its keys.
    pub(crate) fn refresh_share(&mut self, table: TableId) {
        let share: Arc<_> = self.tables[table].share.clone();
        for i in 0..self.items.len() {
            if let ItemKind::Field(f) = &mut self.items[ItemId(i)].kind
                && f.table == Some(table)
            {
                f.share = Some(share.clone());
            }
        }
    }
}
