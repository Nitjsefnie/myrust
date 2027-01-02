// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_optimizer.cc (JOIN::optimize), sql/sql_optimizer.h, sql/sql_union.cc (Query_expression::optimize).

//! From a resolved query to its plan.

mod conditions;
mod fulltext;
mod join_plan;
mod keyuse;
mod order;
mod semijoin;
mod sql_const_folding;
mod substitute_gc;

pub use conditions::CondResult;
pub(crate) use conditions::Conditions;
pub(crate) use join_plan::find_shortest_key;
pub(crate) use order::Which;

use crate::opt_sum::AggregateEvaluated;
use crate::sql_derived::PLACEHOLDER_TABLE_ROW_ESTIMATE;
use crate::sql_opt_exec_shared::*;
use crate::sql_select::{RefSlices, SortClause, SortProperty};
use crate::sql_tmp_table::ResultFields;
use crate::sql_union::Executor;
use crate::{AccessPath, Order, Resolver, TempTableParam};
use crate::{QueryTermType, UNCACHEABLE_DEPENDENT};
use errors::ER_TOO_BIG_SELECT;
use item::{EvalContext, ItemId, QueryBlockId, QueryExpressionId, TableId, TableMap};
use session::Reported;
use session::query_options::*;
use std::collections::HashMap;
use std::sync::Arc;

/// `HA_POS_ERROR`: no limit.
pub const HA_POS_ERROR: u64 = u64::MAX;

/// `COND_EQUAL`: the multiple equalities of an AND, and the AND further out.
#[derive(Clone, Debug, Default)]
pub struct CondEqual {
    pub current_level: Vec<ItemId>,
    pub upper: Option<usize>,
}

/// `m_ordered_index_usage`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OrderedIndexUsage {
    #[default]
    Void,
    GroupBy,
    OrderBy,
}

/// `SJ_TMP_TABLE` as a stretch of the plan: from its first table up to `end`, which is not one of them, row positions are looked at.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Weedout {
    pub first: usize,
    pub end: usize,
    /// The places of the tables whose row positions tell the rows apart; none (`is_confluent`): one row is enough.
    pub tabs: Vec<usize>,
}

/// `JOIN`: what the optimizer finds out about a query block.
#[derive(Clone, Debug, Default)]
pub struct Join {
    pub where_cond: Option<ItemId>,
    pub having_cond: Option<ItemId>,
    /// `m_select_limit`: up to which row the block has to be read.
    pub select_limit: u64,
    pub calc_found_rows: bool,
    pub zero_result_cause: Option<&'static str>,
    pub best_rowcount: u64,
    pub best_read: f64,
    pub sort_cost: f64,
    pub windowing_cost: f64,
    pub root_access_path: Option<AccessPath>,
    pub grouped: bool,
    /// `rollup_state != NONE`
    pub rollup: bool,
    pub implicit_grouping: bool,
    /// COUNT(*) of whole tables, which the engines count.
    pub select_count: bool,
    pub group_optimized_away: bool,
    pub select_distinct: bool,
    pub order: Vec<Order>,
    pub group_list: Vec<Order>,
    /// GROUP BY was made of DISTINCT (`group_list.src`).
    pub group_is_distinct: bool,
    pub simple_order: bool,
    pub simple_group: bool,
    pub skip_sort_order: bool,
    pub need_tmp_before_win: bool,
    pub ordered_index_usage: OrderedIndexUsage,
    pub tmp_table_param: TempTableParam,
    /// The temporary tables behind those of the plan: `qep_tab[primary_tables..]`.
    pub tmp_tabs: Vec<JoinTab>,
    pub slices: Arc<RefSlices>,
    /// `tmp_fields`: the select list as it is read from each of them.
    pub tmp_fields: Vec<Vec<ItemId>>,
    /// `JOIN::fields` in the end: what is sent.
    pub current_fields: Vec<ItemId>,
    pub streaming_aggregation: bool,
    pub windowing_steps: bool,
    /// `m_windows_sort`
    pub windows_sort: bool,
    /// The first window needs its rows sorted.
    pub windows_sort_first: bool,
    /// `m_short_circuit` of the last window: its rows are sent as they are computed.
    pub window_short_circuit: bool,
    /// ORDER BY was taken from GROUP BY (`order.src`).
    pub order_is_group: bool,
    pub having_for_explain: Option<ItemId>,
    pub explain_flags: Vec<(SortClause, SortProperty)>,
    pub weedouts: Vec<Weedout>,
    /// `filesort_pushed_order` of the first table.
    pub filesort_pushed_order: Vec<Order>,
    /// `sum_funcs`: the aggregates that the rows of this query are added to.
    pub sum_funcs: Vec<ItemId>,
    /// `group_fields`: the expressions a new value of which begins a group.
    pub group_fields: Vec<ItemId>,
    /// `fields`: what is computed for a row of the result.
    pub fields: Vec<ItemId>,

    /// `join_tab`; `best_ref` has their numbers in the order of the plan, `map2table` by `tableno`.
    pub tabs: Vec<JoinTab>,
    pub best_ref: Vec<usize>,
    pub map2table: Vec<usize>,
    pub positions: Vec<Position>,
    pub best_positions: Vec<Position>,
    pub keyuses: Vec<KeyUse>,
    pub tables: usize,
    pub primary_tables: usize,
    pub const_tables: usize,
    pub const_table_map: TableMap,
    pub found_const_table_map: TableMap,
    pub all_table_map: TableMap,
    pub allow_outer_refs: bool,
    /// The only table that the order depends on; a number that no table has: the rows have to be sorted anyway.
    pub sort_by_table: Option<TableId>,
    /// `reginfo.not_exists_optimize`: outer joins of which WHERE wants the rows without a match.
    pub not_exists_optimize: Vec<TableId>,
    /// `antijoin_null_cond`: conditions that an antijoin stands for.
    pub antijoin_conditions: Vec<ItemId>,
    pub cond_equals: Vec<CondEqual>,
    /// The level of WHERE, of each AND, and of each ON condition.
    pub cond_equal: Option<usize>,
    pub and_equals: HashMap<ItemId, usize>,
    pub table_cond_equal: HashMap<TableId, usize>,
}

impl Join {
    pub fn plan_is_const(&self) -> bool {
        self.const_tables == self.primary_tables
    }
    pub fn plan_is_single_table(&self) -> bool {
        self.primary_tables - self.const_tables == 1
    }
}

/// `JOIN` while it is optimized, with what it reaches through `thd`.
pub(crate) struct Optimizer<'r, 'a> {
    pub r: &'r mut Resolver<'a>,
    pub block: QueryBlockId,
    pub expression: QueryExpressionId,
    pub j: Join,
    pub result_fields: ResultFields,
    /// `unhandled_duplicates`: weedouts that end elsewhere than what they stand in.
    pub unhandled_duplicates: Vec<Weedout>,
    /// `pending_invalidators`: a table of the plan and the lateral one to be filled again for its rows, which stands further out
    pub pending_invalidators: Vec<(usize, usize)>,
}

impl Resolver<'_> {
    /// `Query_expression::optimize`
    pub fn optimize_expression(&mut self, expression: QueryExpressionId) -> Result<(), Reported> {
        self.optimize_expression_for(expression, None)
    }

    /// `destination`: the derived table that takes the rows.
    pub(crate) fn optimize_expression_for(
        &mut self,
        expression: QueryExpressionId,
        destination: Option<TableId>,
    ) -> Result<(), Reported> {
        if self.lex[expression].optimized {
            return Ok(());
        }
        let saved = self.lex.current_query_block;
        let result = self.optimize_expression_inner(expression, destination);
        self.lex.current_query_block = saved;
        result
    }

    fn optimize_expression_inner(
        &mut self,
        expression: QueryExpressionId,
        destination: Option<TableId>,
    ) -> Result<(), Reported> {
        let term = self.lex[expression]
            .query_term
            .expect("the query expression is complete");
        let (mut rows, mut cost) = (0u64, 0.0);
        for block in self.lex[expression].query_blocks.clone() {
            self.lex.current_query_block = Some(block);
            self.set_limit(expression, block)?;
            self.optimize_block(expression, block)?;
            let join = self.lex[block].join.as_ref().expect("it was optimized");
            if self.contributes_to_rowcount(expression, block) {
                let one = self.lex[block].is_implicitly_grouped() || join.group_optimized_away;
                rows = rows.saturating_add(if one { 1 } else { join.best_rowcount });
            }
            cost += join.best_read;
            (
                self.lex[expression].estimated_rowcount,
                self.lex[expression].estimated_cost,
            ) = (rows, cost);
        }
        if self.lex[expression].uncacheable & UNCACHEABLE_DEPENDENT != 0 && rows <= 1 {
            rows = PLACEHOLDER_TABLE_ROW_ESTIMATE;
        }
        let is_simple = self.lex.is_simple(expression);
        if !is_simple {
            self.optimize_query_term(expression, term)?;
            let global = self.lex.global_parameters(expression);
            self.set_limit(expression, global)?;
        }
        (
            self.lex[expression].estimated_rowcount,
            self.lex[expression].estimated_cost,
        ) = (rows, cost);
        // `use_iterator`: the counters of INTERSECT and EXCEPT stay in a table of their own.
        let own_table = destination.is_some_and(|t| self.tables[t].set_op.is_none())
            && matches!(
                self.lex[term].term_type,
                QueryTermType::Intersect | QueryTermType::Except
            );
        match destination {
            Some(table) if rows > 1 && !own_table && self.lex.can_materialize_directly_into_result(expression) => {
                let first = self.lex[expression].query_blocks[0];
                let calc_found_rows = self.lex[first].active_options & OPTION_FOUND_ROWS != 0;
                let operands = self.setup_materialize_set_op(term, table, false, calc_found_rows);
                self.lex[expression].operands = operands;
            }
            _ => self.create_access_paths(expression),
        }
        self.create_hash_engine_path(expression);
        self.lex[expression].optimized = true;
        if Some(expression) == self.lex.unit {
            self.accumulate_statement_cost();
            self.check_max_join_size(expression)?;
        }
        Ok(())
    }

    fn check_max_join_size(&mut self, expression: QueryExpressionId) -> Result<(), Reported> {
        if self.thd.variables.option_bits & OPTION_BIG_SELECTS != 0 || self.lex.is_explain {
            return Ok(());
        }
        let Some(path) = &self.lex[expression].root_access_path else {
            return Ok(());
        };
        match self.estimate_row_accesses(path, 1.0, f64::INFINITY) > self.thd.variables.max_join_size as f64 {
            true => Err(self.thd.my_error(ER_TOO_BIG_SELECT, &[])),
            false => Ok(()),
        }
    }

    /// `accumulate_statement_cost`: what `Last_query_cost` shows.
    /// shortcut: a subquery that is executed for each row counts once, port calculate_subquery_executions with the subquery strategies.
    fn accumulate_statement_cost(&mut self) {
        let joins = self.lex.query_blocks.iter().filter_map(|b| b.join.as_ref());
        let cost = joins.map(|j| j.best_read).sum();
        self.thd.shared.status.last_query_cost().set(cost);
    }

    /// `Query_expression::set_limit`: `select_limit_cnt` has the offset in it.
    pub fn set_limit(&mut self, expression: QueryExpressionId, provider: QueryBlockId) -> Result<(), Reported> {
        let (offset, limit) = (self.lex[provider].offset_limit, self.lex[provider].select_limit);
        let default = match self.lex[provider].m_use_select_limit {
            true => self.thd.variables.sql_select_limit,
            false => HA_POS_ERROR,
        };
        let offset = self.limit_or(offset, 0)?;
        let limit = self.limit_or(limit, default)?;
        self.lex[expression].offset_limit_cnt = offset;
        self.lex[expression].select_limit_cnt = limit.checked_add(offset).unwrap_or(HA_POS_ERROR);
        Ok(())
    }

    /// `Query_block::get_limit`, `get_offset`: NULL, as of a user variable, is 0.
    fn limit_or(&mut self, item: Option<ItemId>, default: u64) -> Result<u64, Reported> {
        match item {
            Some(item) => Ok(self.eval_item(item, |cx| cx.val_int(item))??.unwrap_or(0) as u64),
            None => Ok(default),
        }
    }

    /// Evaluates `item`, whose subqueries are optimized first.
    pub fn eval_item<T>(&mut self, item: ItemId, f: impl FnOnce(&mut EvalContext) -> T) -> Result<T, Reported> {
        self.optimize_subqueries(item)?;
        Ok(self.eval(f))
    }

    pub(crate) fn optimize_subqueries(&mut self, item: ItemId) -> Result<(), Reported> {
        if !self.items[item].base.has(item::PROP_SUBQUERY) {
            return Ok(());
        }
        let mut queries = Vec::new();
        self.items.walk(item, item::Walk::Postfix, &mut |items, id| {
            if let item::ItemKind::Subselect(s) = &items[id].kind {
                queries.push(s.query);
            }
            false
        });
        queries
            .into_iter()
            .try_for_each(|query| self.optimize_expression(query))
    }

    /// Evaluates something while the plan is being made. Subqueries in it have to be optimized already.
    pub fn eval<T>(&mut self, f: impl FnOnce(&mut EvalContext) -> T) -> T {
        let executor = Executor::new(self.lex);
        let result = f(&mut EvalContext {
            thd: self.thd,
            items: self.items,
            tables: self.tables,
            services: &executor,
        });
        // A subquery that ran leaves its scans to an executor that is gone.
        for table in self.tables.tables.iter_mut().flatten() {
            let _ = table.ha_index_or_rnd_end();
        }
        result
    }

    /// `Query_block::optimize`
    pub(crate) fn optimize_block(
        &mut self,
        expression: QueryExpressionId,
        block: QueryBlockId,
    ) -> Result<(), Reported> {
        for inner in self.lex[block].inner_query_expressions.clone() {
            let table = self.lex[inner].derived_table;
            if let Some(table) = table.filter(|&t| self.lex[t].uses_materialization()) {
                self.optimize_derived(table)?;
            }
        }
        let b = &self.lex[block];
        let join = Join {
            where_cond: b.where_cond,
            having_cond: b.having_cond,
            grouped: b.is_explicitly_grouped(),
            rollup: b.olap == crate::OlapType::Rollup,
            implicit_grouping: b.is_implicitly_grouped(),
            select_distinct: b.is_distinct(),
            order: b.order_list.clone(),
            group_list: b.group_list.clone(),
            fields: b.fields.clone(),
            const_table_map: item::INNER_TABLE_BIT,
            found_const_table_map: item::INNER_TABLE_BIT,
            ..Default::default()
        };
        let mut optimizer = Optimizer::new(self, block, expression, join);
        let path = optimizer.optimize()?;
        let mut join = optimizer.j;
        join.root_access_path = Some(path);
        let is_empty = join.zero_result_cause.is_some() && !join.implicit_grouping && !join.rollup;
        self.lex[block].join = Some(Box::new(join));
        if is_empty {
            return Ok(());
        }
        for inner in self.lex[block].inner_query_expressions.clone() {
            self.optimize_expression(inner)?;
        }
        Ok(())
    }

    /// `attach_access_paths_for_having_qualify_limit`
    pub(crate) fn attach_having_and_limit(
        &self,
        expression: QueryExpressionId,
        block: QueryBlockId,
        join: &Join,
        mut path: AccessPath,
    ) -> AccessPath {
        if let Some(having) = join.having_cond {
            path = path.filter(having);
        }
        if let Some(qualify) = self.lex[block]
            .qualify_cond
            .filter(|_| !self.lex[block].windows.is_empty())
        {
            path = path.filter(qualify);
        }
        let e = &self.lex[expression];
        let skip_limit = e.contains_except_all && e.item.is_some() && self.lex.global_parameters(expression) != block;
        if e.select_limit_cnt != HA_POS_ERROR && !skip_limit || e.offset_limit_cnt != 0 {
            path = path.limit_offset(e.select_limit_cnt, e.offset_limit_cnt, join.calc_found_rows, false);
        }
        path
    }
}

impl<'r, 'a> Optimizer<'r, 'a> {
    pub fn new(r: &'r mut Resolver<'a>, block: QueryBlockId, expression: QueryExpressionId, j: Join) -> Self {
        Optimizer {
            r,
            block,
            expression,
            j,
            result_fields: ResultFields::default(),
            unhandled_duplicates: Vec::new(),
            pending_invalidators: Vec::new(),
        }
    }
}

impl Optimizer<'_, '_> {
    /// `JOIN::optimize`
    fn optimize(&mut self) -> Result<AccessPath, Reported> {
        let mut param = TempTableParam {
            allow_group_via_temp_table: true,
            ..Default::default()
        };
        let fields = self.j.fields.clone();
        self.count_field_types(&mut param, &fields, false, false);
        param.allow_group_via_temp_table &= !self.j.rollup;
        self.j.tmp_table_param = param;
        if !self.r.lex[self.block].windows.is_empty() {
            self.r.setup_windows2(self.block)?;
            let windows = &self.r.lex[self.block].windows;
            let sorts = |w: &u32| !self.r.lex.windows[*w as usize].sorting_order.is_empty();
            (self.j.windows_sort, self.j.windows_sort_first) =
                (windows.iter().any(sorts), windows.first().is_some_and(sorts));
        }
        let limit = self.r.lex[self.expression].select_limit_cnt;
        let options = self.r.lex[self.block].active_options;
        self.j.select_limit = limit;
        self.j.calc_found_rows = options & OPTION_FOUND_ROWS != 0 && limit != HA_POS_ERROR;
        if self.j.having_cond.is_some() || self.j.calc_found_rows {
            self.j.select_limit = HA_POS_ERROR;
        }
        if limit == 0 && !self.j.calc_found_rows {
            return Ok(self.zero_rows("Zero limit"));
        }
        let outer_join = self.r.lex[self.block].outer_join;
        if self.j.where_cond.is_some() || outer_join != 0 {
            let nest = self.r.lex[self.block].table_nest.clone();
            let mut cond = self.j.where_cond;
            let value = self.optimize_cond(&mut cond, Some(&nest))?;
            self.j.where_cond = cond;
            if value == CondResult::False {
                return Ok(self.zero_rows("Impossible WHERE"));
            }
        }
        if self.j.having_cond.is_some() {
            let mut cond = self.j.having_cond;
            let value = self.optimize_cond(&mut cond, None)?;
            self.j.having_cond = cond;
            if value == CondResult::False {
                return Ok(self.zero_rows("Impossible HAVING"));
            }
        }
        self.prune_table_partitions(self.j.where_cond)?;
        if self.r.lex[self.block].leaf_tables.is_empty() {
            self.j.best_rowcount = 1;
            self.make_tmp_tables_info()?;
            return self.create_root_access_path();
        }
        if self.j.implicit_grouping && options & OPTION_NO_CONST_TABLES == 0 {
            match self.optimize_aggregated_query()? {
                AggregateEvaluated::Regular => {}
                AggregateEvaluated::Complete => {
                    self.j.zero_result_cause = Some("Select tables optimized away");
                    self.j.best_rowcount = 1;
                    let path = AccessPath::fake_single_row();
                    return Ok(self
                        .r
                        .attach_having_and_limit(self.expression, self.block, &self.j, path));
                }
                AggregateEvaluated::Delayed => {
                    self.j.select_count = true;
                }
                AggregateEvaluated::Empty => return Ok(self.zero_rows("No matching min/max row")),
            }
        }
        self.j.sort_by_table = self.get_sort_by_table();
        if self.substitute_gc(self.j.where_cond)? {
            // There are more fields now.
            let fields = self.j.fields.clone();
            let mut param = std::mem::take(&mut self.j.tmp_table_param);
            self.count_field_types(&mut param, &fields, false, false);
            self.j.tmp_table_param = param;
        }
        self.make_join_plan()?;
        if let Some(cause) = self.j.zero_result_cause {
            return Ok(self.zero_rows(cause));
        }
        self.j.select_distinct &= !self.j.plan_is_const();
        if self.j.where_cond.is_none() && outer_join != 0 {
            self.j.where_cond = Some(self.bool_item(true));
        }
        if let Some(cond) = self.j.where_cond {
            let cond = self.substitute_for_best_equal_field(cond, self.j.cond_equal)?;
            self.r.items.update_used_tables(cond);
            self.j.where_cond = Some(cond);
        }
        for i in self.j.const_tables..self.j.tables {
            let tab = self.j.best_ref[i];
            if let Some(cond) = self.join_cond(tab) {
                let own = self.j.tabs[tab].join_cond_ref.expect("it has the condition");
                let cond = self.substitute_for_best_equal_field(cond, self.j.tabs[tab].cond_equal)?;
                self.r.items.update_used_tables(cond);
                self.r.lex[own].join_cond = Some(cond);
                self.r.items_context().cast_incompatible_args(cond)?;
            }
        }
        self.init_ref_access()?;
        if !self.make_join_query_block()? {
            return Ok(self.zero_rows("Impossible WHERE noticed after reading const tables"));
        }
        if let Some(cond) = self.j.where_cond {
            self.r.items_context().cast_incompatible_args(cond)?;
        }
        self.optimize_distinct_group_order()?;
        let first = self.j.best_ref[self.j.const_tables..].first();
        let first = first.and_then(|&tab| self.j.tabs[tab].table).map(|t| &self.r.lex[t]);
        let keeps_order = first.is_some_and(|t| {
            t.force_index_order && !self.j.order.is_empty() || t.force_index_group && !self.j.group_list.is_empty()
        });
        let searches_text = !self.r.lex[self.block].ftfunc_list.is_empty();
        let no_jbuf_after = if options & SELECT_NO_JOIN_CACHE != 0 || searches_text || keeps_order {
            0
        } else {
            usize::MAX
        };
        if searches_text {
            self.optimize_fts_query()?;
        }
        if let Some(having) = self.j.having_cond
            && self.j.const_tables > 0
            && !self.r.items[having].base.has(item::PROP_AGGREGATION)
        {
            self.r.items.update_used_tables(having);
            let (having, value) = self.remove_eq_conds(having)?;
            self.j.having_cond = having;
            if value == CondResult::False {
                return Ok(self.zero_rows("Impossible HAVING noticed after reading const tables"));
            }
        }
        let grouped_by = self.j.group_list.iter().map(|g| self.r.items.slot(g.item));
        let rest = self.j.having_cond.into_iter().chain(self.j.fields.iter().copied());
        for item in rest.chain(grouped_by).collect::<Vec<_>>() {
            self.r.items_context().cast_incompatible_args(item)?;
        }
        if self.replace_index_subquery()? {
            let tab = self.j.best_ref[0];
            let mut path = self.table_path_with_materialization(tab)?;
            if let Some(cond) = self.j.tabs[tab].condition {
                // Here MySQL leaves the costs unknown, and EXPLAIN shows none.
                path = path.filter(cond);
                (path.num_output_rows, path.cost, path.init_cost) = (-1.0, -1.0, -1.0);
            }
            let (expression, block) = (self.expression, self.block);
            return Ok(self.r.attach_having_and_limit(expression, block, &self.j, path));
        }
        let mut simple_sort = true;
        for i in self.j.const_tables..self.j.tables {
            self.setup_join_buffering(i, no_jbuf_after);
            if i >= self.j.primary_tables {
                continue;
            }
            simple_sort &= self.j.tabs[self.j.best_ref[i]].use_join_cache == JoinCache::None;
        }
        if !simple_sort {
            (self.j.simple_order, self.j.simple_group) = (false, false);
        }
        // The rows that a rollup adds are seen by what comes after it.
        let has_windows = !self.r.lex[self.block].windows.is_empty();
        self.j.need_tmp_before_win =
            self.j.rollup && (self.j.select_distinct || has_windows || !self.j.order.is_empty());
        self.j.need_tmp_before_win |= self.j.implicit_grouping && !self.fulltext_tables().is_empty();
        if !self.j.plan_is_const() {
            let (group, order) = (!self.j.group_list.is_empty(), !self.j.order.is_empty());
            self.j.need_tmp_before_win |= group && !self.j.simple_group
                || !has_windows
                    && (self.j.select_distinct
                        || order && !self.j.simple_order
                        || group && order
                        || options & OPTION_BUFFER_RESULT != 0)
                || has_windows
                    && self.j.primary_tables - self.j.const_tables > 1
                    && self.j.windows_sort_first
                    && !self.j.group_optimized_away;
            self.test_skip_sort()?;
            self.finalize_table_conditions()?;
        }
        self.setup_semijoin_dups_elimination(no_jbuf_after);
        self.make_join_readinfo();
        self.make_tmp_tables_info()?;
        if self.j.sort_cost > 0.0 && !self.uses_filesort() {
            self.j.best_read -= self.j.sort_cost;
            self.j.sort_cost = 0.0;
        }
        let path = self.create_root_access_path()?;
        self.r.thd.check_error()?;
        if self.j.rollup {
            self.check_access_path_with_fts(&path)?;
        }
        Ok(path)
    }

    /// `create_access_paths_for_zero_rows`
    fn zero_rows(&mut self, cause: &'static str) -> AccessPath {
        self.j.zero_result_cause = Some(cause);
        self.j.best_rowcount = 0;
        // `send_row_on_empty_set`
        if (self.j.implicit_grouping || self.j.rollup) && !cause.starts_with("Impossible HAVING") {
            let path = AccessPath::zero_rows_aggregated(cause);
            self.r
                .attach_having_and_limit(self.expression, self.block, &self.j, path)
        } else {
            AccessPath::zero_rows(cause)
        }
    }
}
