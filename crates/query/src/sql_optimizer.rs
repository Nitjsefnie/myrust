// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_optimizer.cc (JOIN::optimize), sql/sql_union.cc (Query_expression::optimize),
// sql/sql_executor.cc (JOIN::create_access_paths).

//! From a resolved query to its plan.

use crate::sql_union::Executor;
use crate::{AccessPath, Resolver};
use item::{EvalContext, ItemId, ItemKind, QueryBlockId, QueryExpressionId};
use session::Reported;
use session::query_options::OPTION_FOUND_ROWS;

/// `HA_POS_ERROR`: no limit.
pub const HA_POS_ERROR: u64 = u64::MAX;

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
    pub root_access_path: Option<AccessPath>,
    pub grouped: bool,
    pub implicit_grouping: bool,
    /// `sum_funcs`: the aggregates that the rows of this query are added to.
    pub sum_funcs: Vec<ItemId>,
    /// `group_fields`: the expressions a new value of which begins a group.
    pub group_fields: Vec<ItemId>,
}

impl Resolver<'_> {
    /// `Query_expression::optimize`
    pub fn optimize_expression(&mut self, expression: QueryExpressionId) -> Result<(), Reported> {
        debug_assert!(self.lex[expression].prepared && !self.lex[expression].optimized);
        let saved = self.lex.current_query_block;
        let result = self.optimize_expression_inner(expression);
        self.lex.current_query_block = saved;
        result
    }

    fn optimize_expression_inner(&mut self, expression: QueryExpressionId) -> Result<(), Reported> {
        if !self.lex.is_simple(expression) {
            return Err(self.not_supported("UNION, INTERSECT and EXCEPT"));
        }
        let block = self.lex[expression].query_blocks[0];
        self.lex.current_query_block = Some(block);
        self.set_limit(expression, block)?;
        self.optimize_block(expression, block)?;
        // `create_access_paths`: a simple query has the plan of its block.
        let join = self.lex[block].join.as_mut().expect("it was optimized");
        self.lex[expression].root_access_path = join.root_access_path.take();
        self.lex[expression].optimized = true;
        Ok(())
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
            Some(item) => Ok(self.eval(|cx| cx.val_int(item))?.unwrap_or(0) as u64),
            None => Ok(default),
        }
    }

    /// Evaluates something while the plan is being made. Subqueries in it have to be optimized already.
    pub fn eval<T>(&mut self, f: impl FnOnce(&mut EvalContext) -> T) -> T {
        let executor = Executor::new(self.lex);
        f(&mut EvalContext {
            thd: self.thd,
            items: self.items,
            tables: self.tables,
            services: &executor,
        })
    }

    /// `Query_block::optimize`
    fn optimize_block(&mut self, expression: QueryExpressionId, block: QueryBlockId) -> Result<(), Reported> {
        // MySQL optimizes the subqueries after the block, and one that a constant condition needs when it is evaluated. No subquery's plan
        // depends on that of the block around it, so all of them come first here.
        for inner in self.lex[block].inner_query_expressions.clone() {
            if !self.lex[inner].optimized {
                self.optimize_expression(inner)?;
            }
        }
        let join = self.optimize_join(expression, block)?;
        self.lex[block].join = Some(Box::new(join));
        Ok(())
    }

    /// `JOIN::optimize`
    fn optimize_join(&mut self, expression: QueryExpressionId, block: QueryBlockId) -> Result<Join, Reported> {
        let b = &self.lex[block];
        let limit = self.lex[expression].select_limit_cnt;
        let mut join = Join {
            where_cond: b.where_cond,
            having_cond: b.having_cond,
            select_limit: limit,
            grouped: b.is_explicitly_grouped(),
            implicit_grouping: b.is_implicitly_grouped(),
            calc_found_rows: b.active_options & OPTION_FOUND_ROWS != 0 && limit != HA_POS_ERROR,
            ..Default::default()
        };
        if join.having_cond.is_some() || join.calc_found_rows {
            join.select_limit = HA_POS_ERROR;
        }
        if limit == 0 && !join.calc_found_rows {
            return self.zero_rows(join, block, "Zero limit");
        }
        if self.is_impossible(&mut join.where_cond)? {
            return self.zero_rows(join, block, "Impossible WHERE");
        }
        if self.is_impossible(&mut join.having_cond)? {
            return self.zero_rows(join, block, "Impossible HAVING");
        }
        let b = &self.lex[block];
        if b.leaf_tables.len() > 1 || b.has_tables() && (b.is_explicitly_grouped() || b.is_distinct() || b.is_ordered())
        {
            return Err(self.not_supported("a join, GROUP BY, DISTINCT or ORDER BY of a table"));
        }
        self.make_sum_func_list(block, &mut join);
        join.best_rowcount = 1;
        let mut path = match self.lex[block].leaf_tables.first() {
            Some(&table) => AccessPath::table_scan(table),
            None => AccessPath::fake_single_row(),
        };
        if let Some(condition) = join.where_cond {
            path = path.filter(condition);
        }
        if join.implicit_grouping {
            path = path.aggregate();
        }
        join.root_access_path = Some(self.attach_having_and_limit(expression, &join, path));
        Ok(join)
    }

    /// The part of `optimize_cond` (`remove_eq_conds`) for a condition that is one constant: a true one is dropped.
    fn is_impossible(&mut self, condition: &mut Option<ItemId>) -> Result<bool, Reported> {
        let Some(item) = *condition else {
            return Ok(false);
        };
        if !self.items[item].base.const_for_execution() || self.items[item].base.has(item::PROP_SUBQUERY) {
            return Ok(false);
        }
        let holds = self.eval(|cx| cx.val_bool(item))?.unwrap_or(false);
        self.thd.check_error()?;
        if holds {
            *condition = None;
        }
        Ok(!holds)
    }

    /// `create_access_paths_for_zero_rows`
    fn zero_rows(&mut self, mut join: Join, block: QueryBlockId, cause: &'static str) -> Result<Join, Reported> {
        join.zero_result_cause = Some(cause);
        // `send_row_on_empty_set`
        join.root_access_path = Some(if join.implicit_grouping && cause != "Impossible HAVING" {
            let expression = self.lex[block].master.expect("it is part of a query");
            self.attach_having_and_limit(expression, &join, AccessPath::zero_rows_aggregated(cause))
        } else {
            AccessPath::zero_rows(cause)
        });
        Ok(join)
    }

    /// `JOIN::make_sum_func_list`
    fn make_sum_func_list(&self, block: QueryBlockId, join: &mut Join) {
        let is_own = |&id: &ItemId| {
            matches!(&self.items[id].kind,
                ItemKind::Sum(s) if s.window.is_none() && s.aggr_query_block.is_none_or(|b| b == block))
        };
        join.sum_funcs = self.lex[block].fields.iter().copied().filter(is_own).collect();
    }

    /// `attach_access_paths_for_having_qualify_limit`
    fn attach_having_and_limit(&self, expression: QueryExpressionId, join: &Join, mut path: AccessPath) -> AccessPath {
        if let Some(having) = join.having_cond {
            path = path.filter(having);
        }
        let e = &self.lex[expression];
        if e.select_limit_cnt != HA_POS_ERROR || e.offset_limit_cnt != 0 {
            path = path.limit_offset(e.select_limit_cnt, e.offset_limit_cnt, join.calc_found_rows, false);
        }
        path
    }
}
