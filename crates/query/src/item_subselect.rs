// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_subselect.cc (the transformers, subselect_hash_sj_engine::setup), sql/sql_resolver.cc
// (subquery_allows_materialization), sql/sql_lex.cc (subquery_strategy), sql/sql_optimizer.cc (decide_subquery_strategy and what it calls).

//! IN, ALL, ANY and EXISTS that are no join: the comparison goes into the subquery, which then only has to have a row, or its rows go into a
//! table in which the left operand is looked up; `< ALL` and the like compare with the smallest or largest row.

use crate::optimizer_switch::*;
use crate::sql_lex::*;
use crate::sql_opt_exec_shared::*;
use crate::sql_optimizer::Conditions;
use crate::sql_optimizer::{HA_POS_ERROR, Optimizer};
use crate::sql_planner::TableOrder;
use crate::sql_tmp_table::{TempTableParam, TmpTableRequest};
use crate::{AccessPath, Resolver};
use errors::{ER_NOT_SUPPORTED_YET, ER_OPERAND_COLUMNS, ER_SELECT_REDUCED};
use handler::{BLOB_FLAG, HA_NOSAME, Record};
use item::item_cmpfunc::{ItemFuncIsnull, ItemFuncNotAll, ItemFuncTrigCond, ItemIsNotNullTest, TrigType};
use item::*;
use session::{Reported, Severity};
use std::cell::Cell;
use std::sync::Arc;

/// `in_left_expr_name`
pub(crate) const IN_LEFT_EXPR_NAME: &[u8] = b"<left expr>";

/// `subselect_indexsubquery_engine`, `subselect_hash_sj_engine`: how the one row that IN looks for is found.
#[derive(Clone, Debug)]
pub struct SubqueryEngine {
    /// The rows were put into a table of their own.
    pub is_hash: bool,
    pub join_type: JoinType,
    pub table: TableId,
    pub lookup: IndexLookup,
    pub table_name: Arc<[u8]>,
    pub key_name: Box<str>,
    pub cond: Option<ItemId>,
    pub having: Option<ItemId>,
}

impl Resolver<'_> {
    fn subselect(&self, id: ItemId) -> &ItemSubselect {
        match &self.items[id].kind {
            ItemKind::Subselect(s) => s,
            _ => unreachable!("the caller has a subquery"),
        }
    }

    fn subselect_mut(&mut self, id: ItemId) -> &mut ItemSubselect {
        match &mut self.items[id].kind {
            ItemKind::Subselect(s) => s,
            _ => unreachable!("the caller has a subquery"),
        }
    }

    /// `Item_exists_subselect::transformer`, `Item_in_subselect::transformer`, `Item_allany_subselect::transformer`
    pub(crate) fn transform_subselect(&mut self, item: &mut ItemId) -> Result<(), Reported> {
        let id = *item;
        let s = self.subselect(id);
        match s.kind {
            SubselectKind::SingleRow => Ok(()),
            SubselectKind::Exists => {
                let query = s.query;
                self.subselect_mut(id).strategy = SubqueryStrategy::Exists;
                let global = self.lex.global_parameters(query);
                let limit = self.lex[global].select_limit;
                let needs_one = match limit {
                    None => true,
                    Some(limit) => {
                        self.items[limit].base.const_item() && self.items_context().eval().val_int(limit)? != Some(0)
                    }
                };
                if needs_one {
                    self.limit_to_one(query);
                }
                Ok(())
            }
            SubselectKind::In { .. } => self.transform_quantified(item, Functype::Eq, None),
            SubselectKind::AllAny { op, all, .. } => {
                let mut imp = ItemFuncNotAll::new(!all);
                if s.ignore_unknown() {
                    imp.apply_is_true();
                }
                let outer = self.items.add(Item::func(Box::new(imp), [id]));
                self.fix_fields(&mut { outer })?;
                let mut inner = id;
                self.transform_quantified(&mut inner, op, Some(outer))?;
                self.fix_fields(&mut inner)?;
                self.items.set_child(outer, 0, inner);
                self.items.update_used_tables(outer);
                *item = outer;
                Ok(())
            }
        }
    }

    fn limit_to_one(&mut self, query: QueryExpressionId) {
        let one = self.items.add(Item::int(1, false, 1));
        let global = self.lex.global_parameters(query);
        self.lex[global].select_limit = Some(one);
        self.lex[global].m_internal_limit = true;
    }

    /// `new_comparison_func`
    fn quantified_comparison(
        &mut self,
        op: Functype,
        left: ItemId,
        right: ItemId,
        negate: bool,
    ) -> Result<ItemId, Reported> {
        let op = if negate { inverse(op) } else { op };
        self.items.new_comparison(self.thd, op, left, right)
    }

    /// `quantified_comp_transformer`; `upper`: the `<not>` or `<nop>` around ALL and ANY.
    fn transform_quantified(&mut self, item: &mut ItemId, op: Functype, upper: Option<ItemId>) -> Result<(), Reported> {
        let id = *item;
        let s = self.subselect(id);
        let (query, all) = (s.query, matches!(s.kind, SubselectKind::AllAny { all: true, .. }));
        let left = self.items.children(id)[0];
        let inner = self.lex[query].query_blocks[0];
        let b = &self.lex[inner];
        let is_eqne = matches!(op, Functype::Eq | Functype::Ne);
        let cols = self.items.cols(left);
        if self.lex.is_simple(query)
            && b.source_table_is_one_row()
            && is_eqne
            && !b.is_grouped()
            && b.where_cond.is_none()
            && b.having_cond.is_none()
            && b.qualify_cond.is_none()
            && b.windows.is_empty()
            && cols == 1
        {
            let outer = self.lex[query].outer_query_block.expect("it is a subquery");
            let number = b.select_number;
            let selected = self.lex.visible_fields(self.items, inner)[0];
            self.merge_contexts(outer, inner);
            let new = self.quantified_comparison(op, left, selected, all)?;
            if self.lex.is_explain {
                self.thd
                    .push_warning(Severity::Note, ER_SELECT_REDUCED, &[number.into()]);
            }
            self.exclude_level(outer, query);
            self.fix_after_pullout(outer, inner);
            *item = new;
            return Ok(());
        }
        let saved = std::mem::replace(&mut self.lex.where_, "IN/ALL/ANY subquery");
        self.subselect_mut(id).strategy = SubqueryStrategy::In2ExistsOrMat;
        if cols == 1 {
            self.transform_single_value(item, op, upper)?;
        } else {
            if op != Functype::Eq {
                return Err(self.thd.my_error(ER_OPERAND_COLUMNS, &[1u32.into()]));
            }
            self.fix_left(id)?;
            self.for_each_block(query, |r, block| r.row_in_to_exists(id, block))?;
        }
        self.lex.where_ = saved;
        Ok(())
    }

    fn for_each_block(
        &mut self,
        query: QueryExpressionId,
        mut f: impl FnMut(&mut Self, QueryBlockId) -> Result<(), Reported>,
    ) -> Result<(), Reported> {
        let saved = self.lex.current_query_block;
        let result = self.lex[query].query_blocks.clone().into_iter().try_for_each(|block| {
            self.lex.current_query_block = Some(block);
            f(self, block)
        });
        self.lex.current_query_block = saved;
        result
    }

    /// `single_value_transformer`
    fn transform_single_value(
        &mut self,
        item: &mut ItemId,
        op: Functype,
        upper: Option<ItemId>,
    ) -> Result<(), Reported> {
        let id = *item;
        let s = self.subselect(id);
        let (query, all) = (s.query, matches!(s.kind, SubselectKind::AllAny { all: true, .. }));
        let ignores_unknown = s.ignore_unknown();
        let left = self.items.children(id)[0];
        let blocks = self.lex[query].query_blocks.clone();
        let first_nullable = |&b: &QueryBlockId| {
            let fields = self.lex.visible_fields(self.items, b);
            self.items[fields[0]].base.nullable
        };
        let is_nullable = blocks.iter().any(first_nullable);
        let is_eqne = matches!(op, Functype::Eq | Functype::Ne);
        if let Some(upper) = upper.filter(|_| {
            !is_eqne
                && self.lex[query].uncacheable == 0
                && (ignores_unknown || !self.items[left].base.nullable && !is_nullable)
        }) {
            let scalar = self.min_max_subquery(query, op, all, is_nullable)?;
            if let ItemKind::Func(f) = &mut self.items[upper].kind {
                f.imp = Box::new(ItemFuncNotAll {
                    is_nop: !all,
                    scalar: Some(scalar.0),
                    of_aggregate: scalar.1,
                });
            }
            *item = self.quantified_comparison(op, left, scalar.0, all)?;
            return Ok(());
        }
        self.fix_left(id)?;
        self.for_each_block(query, |r, block| r.single_value_in_to_exists(id, op, block))
    }

    /// The query as one that gives its smallest or largest value, and whether that is done by MIN or MAX.
    fn min_max_subquery(
        &mut self,
        query: QueryExpressionId,
        op: Functype,
        all: bool,
        is_nullable: bool,
    ) -> Result<(ItemId, bool), Reported> {
        let block = self.lex[query].query_blocks[0];
        let b = &self.lex[block];
        let is_max = matches!(op, Functype::Lt | Functype::Le) != all;
        let by_aggregate = self.lex.is_simple(query)
            && !b.is_explicitly_grouped()
            && b.having_cond.is_none()
            && !b.with_sum_func
            && !b.m_agg_func_used
            && b.windows.is_empty()
            && b.has_tables()
            && !(all && is_nullable);
        if by_aggregate {
            let saved = self.lex.current_query_block.replace(block);
            let slot = self.lex[block].base_ref_items[0];
            let arg = self.items.slot(slot);
            let mut sum = self
                .items
                .add(Item::sum(Box::new(ItemSumHybrid::new(!is_max)), vec![arg], false, None));
            self.items.set_slot(slot, sum);
            let first = self.lex[block].fields.iter().position(|&f| !self.items[f].base.hidden);
            self.lex[block].fields[first.expect("it has a column")] = sum;
            let saved_allow = self.lex.allow_sum_func;
            self.lex.allow_sum_func |= 1 << self.lex[block].nest_level;
            self.fix_fields(&mut sum)?;
            self.lex.allow_sum_func = saved_allow;
            self.lex.current_query_block = saved;
        }
        let mut scalar = self.new_subselect(query, SubselectKind::SingleRow);
        if !by_aggregate {
            self.subselect_mut(scalar).max_min = Some(MaxMin {
                is_max,
                ignore_nulls: !all,
            });
        }
        self.fix_fields(&mut scalar)?;
        self.items[scalar].base.nullable = true;
        Ok((scalar, by_aggregate))
    }

    /// `Item_in_optimizer::fix_left`, and what both transformers note before they begin.
    fn fix_left(&mut self, id: ItemId) -> Result<(), Reported> {
        let left = self.items.children(id)[0];
        self.items_context()
            .propagate_default_type(left, handler::FieldType::Varchar)?;
        let cols = self.items.cols(left) as usize;
        let mut caches = Vec::with_capacity(cols);
        for i in 0..cols {
            let element = self.items.element_index(left, i);
            let cache = self.items.new_cache(element);
            caches.push(self.items.add_slot(cache));
        }
        let query = self.subselect(id).query;
        let dependent_before = self.lex[query].uncacheable & UNCACHEABLE_DEPENDENT != 0;
        if !self.items[left].base.const_item() {
            self.lex[query].uncacheable |= UNCACHEABLE_DEPENDENT;
        }
        let s = self.subselect_mut(id);
        s.dependent_before = dependent_before;
        s.guards = vec![Cell::new(true); cols];
        s.left_caches = caches;
        Ok(())
    }

    /// `mark_as_outer`
    fn mark_as_outer(&self, id: ItemId, col: usize) -> bool {
        let left = self.items.children(id)[0];
        let column = &self.items[self.items.element_index(left, col)];
        let is_subquery = matches!(self.items[left].kind, ItemKind::Subselect(_));
        !column.base.const_item()
            || self.subselect(id).process_nulls() && column.base.nullable
            || is_subquery
                && (!column.basic_const_item() || self.items[left].base.used_tables & OUTER_REF_TABLE_BIT != 0)
    }

    /// `m_injected_left_expr`: a column of the left operand, as the subquery sees it.
    fn injected_left(&mut self, id: ItemId, col: usize, block: QueryBlockId) -> ItemId {
        let query = self.subselect(id).query;
        let outer = self.lex[query].outer_query_block;
        let ident = ItemIdent {
            context: self.lex[block].context.expect("every block has one").0,
            field_name: IN_LEFT_EXPR_NAME.into(),
            depended_from: outer.filter(|_| self.mark_as_outer(id, col)),
            ..Default::default()
        };
        let slot = self.subselect(id).left_caches[col];
        let left = self.items.new_ref(slot, RefKind::Direct, ident);
        self.items[left].base.item_name.set(IN_LEFT_EXPR_NAME);
        left
    }

    /// A reference to column `col` of the subquery.
    fn selected_ref(&mut self, block: QueryBlockId, col: usize, kind: RefKind) -> ItemId {
        let slot = self.lex[block].base_ref_items[col];
        let ident = ItemIdent {
            context: self.lex[block].context.expect("every block has one").0,
            field_name: b"<list ref>"[..].into(),
            ..Default::default()
        };
        self.items.new_ref(slot, kind, ident)
    }

    fn mark_in2exists(&mut self, id: ItemId) -> ItemId {
        self.items[id].base.created_by_in2exists = true;
        id
    }

    fn in2exists_func(&mut self, imp: Box<dyn FuncImpl>, arg: ItemId) -> ItemId {
        let id = self.items.add(Item::func(imp, [arg]));
        self.mark_in2exists(id)
    }

    fn in2exists_cond(&mut self, is_and: bool, a: Option<ItemId>, b: ItemId) -> ItemId {
        match a {
            None => b,
            Some(a) => {
                let both = self.items.new_cond(is_and, vec![a, b]);
                self.mark_in2exists(both)
            }
        }
    }

    /// The condition counts only while the column of the left operand is not NULL.
    fn guarded(&mut self, cond: ItemId, id: ItemId, col: usize) -> ItemId {
        let left = self.items.children(id)[0];
        let element = self.items.element_index(left, col);
        if !self.subselect(id).process_nulls() || !self.items[element].base.nullable {
            return cond;
        }
        let imp = ItemFuncTrigCond {
            active: true.into(),
            trig_type: TrigType::OuterFieldIsNotNull,
            idx: usize::MAX,
            tables: OUTER_REF_TABLE_BIT,
            guard: Some((id, col)),
            note: "outer_field_is_not_null".to_owned(),
        };
        self.in2exists_func(Box::new(imp), cond)
    }

    fn add_to_having(&mut self, block: QueryBlockId, cond: ItemId) -> Result<(), Reported> {
        let mut having = match self.lex[block].having_cond {
            Some(own) => self.and_conds(own, cond),
            None => cond,
        };
        self.items.apply_is_true(having);
        self.lex[block].having_fix_field = true;
        let result = self.fix_fields(&mut having);
        self.lex[block].having_fix_field = false;
        self.lex[block].having_cond = Some(having);
        result
    }

    fn add_to_where(&mut self, block: QueryBlockId, cond: ItemId) -> Result<(), Reported> {
        let mut both = match self.lex[block].where_cond {
            Some(own) => self.and_conds(own, cond),
            None => cond,
        };
        self.items.apply_is_true(both);
        let result = self.fix_fields(&mut both);
        self.lex[block].where_cond = Some(both);
        result
    }

    fn becomes_dependent(&mut self, id: ItemId, block: QueryBlockId) {
        let left = self.items.children(id)[0];
        if !self.items[left].base.const_item() {
            self.lex[block].uncacheable |= UNCACHEABLE_DEPENDENT;
        }
        self.subselect_mut(id).added_to_where = false;
    }

    /// `single_value_in_to_exists_transformer`
    fn single_value_in_to_exists(&mut self, id: ItemId, op: Functype, block: QueryBlockId) -> Result<(), Reported> {
        let all = matches!(self.subselect(id).kind, SubselectKind::AllAny { all: true, .. });
        self.becomes_dependent(id, block);
        let left = self.injected_left(id, 0, block);
        let b = &self.lex[block];
        let has_groups = b.having_cond.is_some()
            || b.is_explicitly_grouped()
            || b.with_sum_func
            || b.m_agg_func_used
            || !b.windows.is_empty();
        if has_groups || b.source_table_is_one_row() && b.where_cond.is_none() {
            let selected = self.selected_ref(block, 0, RefKind::NullHelper(id));
            let cond = self.quantified_comparison(op, left, selected, all)?;
            self.mark_in2exists(cond);
            let cond = self.guarded(cond, id, 0);
            return self.add_to_having(block, cond);
        }
        let selected = self.lex.visible_fields(self.items, block)[0];
        let mut cond = self.quantified_comparison(op, left, selected, all)?;
        self.mark_in2exists(cond);
        if self.subselect(id).process_nulls() && self.items[selected].base.nullable {
            let having = self.in2exists_func(Box::new(ItemIsNotNullTest(id)), selected);
            let having = self.guarded(having, id, 0);
            self.add_to_having(block, having)?;
            let is_null = self
                .items
                .add(Item::func(Box::new(ItemFuncIsnull::new(false)), [selected]));
            cond = self.in2exists_cond(false, Some(cond), is_null);
        }
        let cond = self.guarded(cond, id, 0);
        self.subselect_mut(id).added_to_where = true;
        self.add_to_where(block, cond)
    }

    /// `row_value_in_to_exists_transformer`
    fn row_in_to_exists(&mut self, id: ItemId, block: QueryBlockId) -> Result<(), Reported> {
        self.becomes_dependent(id, block);
        let b = &self.lex[block];
        let uses_having = b.having_cond.is_some()
            || b.is_explicitly_grouped()
            || b.with_sum_func
            || b.m_agg_func_used
            || !b.has_tables()
            || !b.windows.is_empty();
        let process_nulls = self.subselect(id).process_nulls();
        let (mut matches, mut not_null) = (None, None);
        for col in 0..self.subselect(id).left_caches.len() {
            let slot = self.lex[block].base_ref_items[col];
            self.check_cols(self.items.slot(slot), 1)?;
            let left = self.injected_left(id, col, block);
            let selected = self.selected_ref(block, col, RefKind::Direct);
            let mut cond = self.items.new_eq(left, selected);
            self.mark_in2exists(cond);
            if uses_having || process_nulls {
                let selected = self.selected_ref(block, col, RefKind::Direct);
                let is_null = self.in2exists_func(Box::new(ItemFuncIsnull::new(false)), selected);
                cond = self.in2exists_cond(false, Some(cond), is_null);
                let selected = self.selected_ref(block, col, RefKind::Direct);
                let test = self.in2exists_func(Box::new(ItemIsNotNullTest(id)), selected);
                let test = self.guarded(test, id, col);
                not_null = Some(self.in2exists_cond(true, not_null, test));
            }
            cond = self.guarded(cond, id, col);
            matches = Some(self.in2exists_cond(true, matches, cond));
        }
        let matches = matches.expect("there is a column");
        if uses_having {
            let all = self.in2exists_cond(true, Some(matches), not_null.expect("made for each column"));
            return self.add_to_having(block, all);
        }
        self.subselect_mut(id).added_to_where = true;
        self.add_to_where(block, matches)?;
        match not_null {
            Some(cond) => self.add_to_having(block, cond),
            None => Ok(()),
        }
    }

    /// `Query_block::subquery_strategy`
    pub(crate) fn subquery_strategy(&self, block: QueryBlockId) -> SubqueryStrategy {
        if !self.lex[block].windows.is_empty() {
            return SubqueryStrategy::Materialization;
        }
        if let Some(strategy) = self.hinted_subquery_strategy(block) {
            return strategy;
        }
        let switched = |flag| self.thd.variables.optimizer_switch & flag != 0;
        match switched(OPTIMIZER_SWITCH_MATERIALIZATION) {
            true if switched(OPTIMIZER_SWITCH_SUBQ_MAT_COST_BASED) => SubqueryStrategy::In2ExistsOrMat,
            true => SubqueryStrategy::Materialization,
            false => SubqueryStrategy::Exists,
        }
    }

    /// `calculate_subquery_executions`
    pub(crate) fn subquery_executions(&self, mut subquery: ItemId) -> f64 {
        let mut executions = 1.0;
        loop {
            let query = self.subselect(subquery).query;
            let parent = self.lex[query].outer_query_block.expect("it is a subquery");
            let Some(join) = &self.lex[parent].join else {
                break;
            };
            if !join.plan_is_const() && !join.best_ref.is_empty() {
                // `inform_item_in_cond_of_tab`
                let tab = |i: &usize| &join.tabs[join.best_ref[*i]];
                let has = |i: &usize| {
                    tab(i).position.is_some()
                        && (tab(i).condition)
                            .is_some_and(|c| self.items.walk(c, Walk::Prefix, &mut |_, item| item == subquery))
                };
                executions *= match (join.const_tables..join.tables).rfind(has) {
                    Some(i) => {
                        let position = tab(&i).pos();
                        let before = match i > join.const_tables && !position.sj_strategy.is_materialize() {
                            true => tab(&(i - 1)).pos().prefix_rowcount,
                            false => 1.0,
                        };
                        position.rows_fetched * before
                    }
                    None => join.best_rowcount as f64,
                };
            }
            if self.lex[parent].uncacheable == 0 {
                break;
            }
            let expression = self.lex[parent].master.expect("it is part of a query");
            match self.lex[expression].item {
                Some(item) => subquery = item,
                None => break,
            }
        }
        executions
    }

    /// `subselect_hash_sj_engine::setup`
    fn setup_hash_engine(&mut self, id: ItemId, block: QueryBlockId) -> Result<(), Reported> {
        let query = self.subselect(id).query;
        let fields = self.lex.visible_fields(self.items, block);
        let name = b"<materialized_subquery>";
        let table = self.lex.add_table_ref(TableRef {
            query_block: Some(block),
            internal_tmp_table: true,
            alias: name[..].into(),
            table_name: name[..].into(),
            derived: Some(query),
            // Without a bit its columns would be constants.
            map: 1,
            ..Default::default()
        });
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
            rows_limit: HA_POS_ERROR,
            alias: "",
            ..Default::default()
        };
        self.create_tmp_table_as(table, block, &mut param, request, &mut Default::default())?;
        self.tables[table].use_all_columns();
        let share = self.tables[table].share.clone();
        let (hidden, hash_field) = (self.tables[table].hidden_field_count, self.tables[table].hash_field);
        let key = &share.keys[0];
        let left = self.items.children(id)[0];
        let context = self.lex[block].context.expect("every block has one");
        let mut lookup = IndexLookup {
            key: Some(0),
            key_parts: if hash_field.is_some() { 1 } else { fields.len() as u32 },
            key_length: key.key_length,
            key_buff: Record::new(key.key_length as usize, 0),
            hash_table: hash_field.map(|_| table),
            ..Default::default()
        };
        let (mut equalities, mut offset) = (Vec::new(), 0);
        for i in 0..fields.len() {
            let column = self.new_field_item(context, table, hidden + i as u16);
            let element = self.items.element_index(left, i);
            lookup.items.push(element);
            equalities.push(self.items.new_eq(element, column));
            if hash_field.is_none() {
                let part = &key.key_part[i];
                let store = StoreKey::new(part, &share.fields, offset, element, false);
                lookup.key_copy.push(Some(store));
                if part.null_bit != 0 && self.subselect(id).process_nulls() {
                    lookup.null_ref_key = Some(offset);
                }
                offset += u32::from(part.store_length);
            }
        }
        let mut cond = self.items.new_cond(true, equalities);
        self.fix_fields(&mut cond)?;
        self.lex[query].engine = Some(Box::new(SubqueryEngine {
            is_hash: true,
            join_type: if key.flags & HA_NOSAME != 0 {
                JoinType::EqRef
            } else {
                JoinType::Ref
            },
            table,
            lookup,
            table_name: b"<temporary table>"[..].into(),
            key_name: key.name.as_str().into(),
            cond: Some(cond),
            having: None,
        }));
        Ok(())
    }

    /// `subselect_hash_sj_engine::create_iterators`: the path that fills the table and looks the left operand up.
    pub(crate) fn create_hash_engine_path(&mut self, query: QueryExpressionId) {
        let Some(engine) = self.lex[query].engine.clone().filter(|e| e.is_hash) else {
            return;
        };
        let mut lookup = engine.lookup.clone();
        lookup.null_ref_key = None;
        let mut path = AccessPath::index_lookup(engine.table, lookup, JoinType::Ref, false, false);
        if engine.join_type == JoinType::EqRef {
            path = path.limit_offset(1, 0, false, false);
        }
        if let Some(cond) = engine.cond {
            path = path.filter(cond);
        }
        let path = self.access_path_for_derived_table(engine.table, Vec::new(), path);
        self.lex[query].materialized_path = Some(Box::new(path));
        self.lex[query].root_access_path = None;
    }
}

/// The comparison that says the opposite.
fn inverse(op: Functype) -> Functype {
    match op {
        Functype::Eq => Functype::Ne,
        Functype::Ne => Functype::Eq,
        Functype::Lt => Functype::Ge,
        Functype::Ge => Functype::Lt,
        Functype::Gt => Functype::Le,
        Functype::Le => Functype::Gt,
        other => other,
    }
}

impl Optimizer<'_, '_> {
    /// `decide_subquery_strategy`
    pub(crate) fn decide_subquery_strategy(&mut self) -> Result<(), Reported> {
        let Some(id) = self.r.lex[self.expression].item else {
            return Ok(());
        };
        let s = self.r.subselect(id);
        if !matches!(s.kind, SubselectKind::In { .. } | SubselectKind::AllAny { .. }) {
            return Ok(());
        }
        if s.strategy == SubqueryStrategy::In2ExistsOrMat && self.materialization_is_cheaper(id)? {
            return self.finalize_materialization(id);
        }
        if !self.r.lex[self.block].windows.is_empty() {
            let what = "the combination of this ALL/ANY/SOME/IN subquery with this comparison operator and with contained window functions";
            return Err(self.r.thd.my_error(ER_NOT_SUPPORTED_YET, &[what.into()]));
        }
        // `finalize_exists_transform`
        self.r.limit_to_one(self.expression);
        let global = self.r.lex.global_parameters(self.expression);
        self.r.set_limit(self.expression, global)?;
        self.r.subselect_mut(id).strategy = SubqueryStrategy::Exists;
        Ok(())
    }

    /// `subquery_allows_materialization`
    fn allows_materialization(&self, id: ItemId, outer: QueryBlockId) -> bool {
        let s = self.r.subselect(id);
        let lex = &self.r.lex;
        let inner = lex[s.query].query_blocks[0];
        if !matches!(s.kind, SubselectKind::In { .. })
            || lex[s.query].uncacheable & UNCACHEABLE_RAND != 0
            || !lex.is_simple(s.query)
            || lex[inner].leaf_tables.is_empty()
            || lex[outer].leaf_tables.is_empty()
            || s.dependent_before
        {
            return false;
        }
        let left = self.r.items.children(id)[0];
        let fields = lex.visible_fields(self.r.items, inner);
        let mut has_nullables = self.r.items[left].base.nullable;
        for (i, &field) in fields.iter().enumerate() {
            let element = self.r.items.element_index(left, i);
            has_nullables |= self.r.items[element].base.nullable | self.r.items[field].base.nullable;
            // `is_blob_field`
            let is_blob = match self.r.items.field_of(field) {
                Some(f) => f.flags & BLOB_FLAG != 0,
                None => self.r.items[field].base.data_type.is_blob(),
            };
            if !self.types_allow_materialization(element, field) || is_blob {
                return false;
            }
        }
        !(s.process_nulls() && has_nullables && fields.len() > 1)
    }

    /// `compare_costs_of_subquery_strategies`
    fn materialization_is_cheaper(&mut self, id: ItemId) -> Result<bool, Reported> {
        let mut allowed = self.r.subquery_strategy(self.block);
        if allowed == SubqueryStrategy::In2ExistsOrMat
            && self.r.lex[self.expression].uncacheable & UNCACHEABLE_RAND != 0
        {
            allowed = SubqueryStrategy::Exists;
        }
        let outer = self.r.lex[self.expression].outer_query_block.expect("it is a subquery");
        // `child_subquery_can_materialize`: the block around it is planned.
        if allowed == SubqueryStrategy::Exists
            || self.r.lex[outer].join.is_none()
            || !self.allows_materialization(id, outer)
        {
            return Ok(false);
        }
        let saved = (self.j.best_read, self.j.best_rowcount, self.j.best_positions.clone());
        if self.r.subselect(id).added_to_where {
            self.j.allow_outer_refs = false;
            if !self.r.lex[self.block].sj_nests.is_empty() {
                self.prepare_semijoins()?;
            }
            TableOrder::new(self, None).choose_table_order()?;
        }
        let fields = self.r.lex.visible_fields(self.r.items, self.block);
        let costs = self.calculate_materialization_costs(self.j.best_read, self.j.best_rowcount as f64, &fields);
        let executions = self.r.subquery_executions(id);
        let (cost_exists, cost_mat) = (
            executions * saved.0,
            costs.materialization_cost + executions * costs.lookup_cost,
        );
        let chosen = allowed == SubqueryStrategy::Materialization || cost_mat < cost_exists;
        if !chosen {
            (self.j.best_read, self.j.best_rowcount, self.j.best_positions) = saved;
            self.j.allow_outer_refs = true;
        }
        Ok(chosen)
    }

    /// `remove_in2exists_conds`
    fn without_in2exists(&mut self, cond: ItemId) -> Option<ItemId> {
        let mut rest = Vec::new();
        self.conjunction(cond, &mut rest);
        let all = rest.len();
        rest.retain(|&c| !self.r.items.created_by_in2exists(c));
        match rest[..] {
            _ if rest.len() == all => Some(cond),
            [] => None,
            [one] => Some(one),
            _ => Some(self.quick_cond(true, rest)),
        }
    }

    fn conjunction(&self, cond: ItemId, out: &mut Vec<ItemId>) {
        match self.kind(cond) {
            ItemKind::Cond(c) if c.is_and => c.list.iter().for_each(|&c| self.conjunction(c, out)),
            _ => out.push(cond),
        }
    }

    /// `finalize_materialization_transform`
    fn finalize_materialization(&mut self, id: ItemId) -> Result<(), Reported> {
        self.r.subselect_mut(id).strategy = SubqueryStrategy::Materialization;
        self.j.where_cond = self.j.where_cond.and_then(|c| self.without_in2exists(c));
        self.j.having_cond = self.j.having_cond.and_then(|c| self.without_in2exists(c));
        self.r.lex[self.block].uncacheable &= !UNCACHEABLE_DEPENDENT;
        self.r.lex[self.expression].uncacheable &= !UNCACHEABLE_DEPENDENT;
        self.j.allow_outer_refs = false;
        self.r.setup_hash_engine(id, self.block)
    }

    /// `replace_index_subquery`: the one row that IN looks for is found by a key.
    pub(crate) fn replace_index_subquery(&mut self) -> Result<bool, Reported> {
        let Some(id) = self.r.lex[self.expression].item else {
            return Ok(false);
        };
        let s = self.r.subselect(id);
        if !matches!(s.kind, SubselectKind::In { .. })
            || s.strategy == SubqueryStrategy::Materialization
            || !self.j.group_list.is_empty()
            || self.j.primary_tables != 1
            || self.j.where_cond.is_none()
            || !self.r.lex.is_simple(self.expression)
        {
            return Ok(false);
        }
        let tab = self.j.best_ref[0];
        let t = &self.j.tabs[tab];
        let table = t.table();
        let is_recursive = self.r.lex[table]
            .derived
            .is_some_and(|q| self.r.lex[q].first_recursive.is_some());
        let by_left = (t.lookup.items.first()).is_some_and(|&i| self.r.items[i].base.item_name.is("<left expr>"));
        let suits = match self.j.having_cond {
            None => matches!(t.join_type, JoinType::EqRef | JoinType::Ref),
            Some(having) => t.join_type == JoinType::RefOrNull && self.r.items.created_by_in2exists(having),
        };
        if is_recursive || !by_left || !suits {
            return Ok(false);
        }
        self.finalize_table_conditions()?;
        let t = &self.j.tabs[tab];
        let (key, lookup, join_type) = (t.lookup.key.expect("it has parts"), t.lookup.clone(), t.join_type);
        if self.r.lex[table].covering_keys >> key & 1 != 0 {
            self.r.tables[table].set_keyread(true);
        }
        let share = &self.r.tables[table].share;
        let own = &self.r.lex[table];
        let table_name = match own.uses_materialization() {
            true => own.alias.clone(),
            false => share.table_name.as_bytes().into(),
        };
        let engine = SubqueryEngine {
            is_hash: false,
            join_type,
            table,
            lookup,
            table_name,
            key_name: share.keys[key as usize].name.as_str().into(),
            cond: self.j.tabs[tab].condition,
            having: self.j.having_cond,
        };
        self.r.lex[self.expression].engine = Some(Box::new(engine));
        Ok(true)
    }
}
