// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/temp_table_param.h, sql/sql_select.cc (count_field_types, calc_group_buffer, make_tmp_tables_info).

//! Temporary tables between the join and the result.

use crate::sql_opt_exec_shared::JoinType;
use crate::sql_optimizer::{Optimizer, OrderedIndexUsage};
use crate::{AccessPath, Filesort, HA_POS_ERROR, Order, OrderDirection, SortField};
use item::{ItemId, ItemKind, PROP_AGGREGATION};
use session::Reported;

/// `Temp_table_param`
#[derive(Clone, Debug, Default)]
pub struct TempTableParam {
    pub sum_func_count: usize,
    pub outer_sum_func_count: usize,
    pub allow_group_via_temp_table: bool,
    pub group_parts: usize,
}

impl Optimizer<'_, '_> {
    /// `count_field_types`
    pub(crate) fn count_field_types(&mut self) {
        let mut param = TempTableParam {
            allow_group_via_temp_table: true,
            ..Default::default()
        };
        for &field in &self.j.fields {
            match &self.r.items[self.r.items.real_item(field)].kind {
                ItemKind::Sum(s) if s.window.is_none() => {
                    if s.aggr_query_block.is_none_or(|b| b == self.block) {
                        param.allow_group_via_temp_table &= s.allow_group_via_temp_table;
                        param.sum_func_count += 1;
                    }
                }
                _ => param.outer_sum_func_count += usize::from(self.r.items[field].base.has(PROP_AGGREGATION)),
            }
        }
        self.j.tmp_table_param = param;
    }

    /// `calc_group_buffer`
    pub(crate) fn calc_group_buffer(&mut self) {
        if !self.j.group_list.is_empty() {
            self.j.grouped = true;
        }
        self.j.tmp_table_param.group_parts = self.j.group_list.len();
    }

    /// `Filesort` of a list; `limit`: so many rows are wanted.
    fn filesort(&self, list: &[Order], limit: u64) -> Filesort {
        let field = |o: &Order| SortField {
            item: self.r.items.slot(o.item),
            reverse: o.direction == OrderDirection::Desc,
        };
        Filesort {
            order: list.iter().map(field).collect(),
            limit,
        }
    }

    /// `make_tmp_tables_info`: what happens to the rows after the join, as steps, and to those of the first table before it.
    pub(crate) fn make_tmp_tables_info(&mut self) -> Result<(), Reported> {
        let has_group_by = self.j.grouped;
        let grouping = self.j.grouped || self.j.implicit_grouping || self.j.group_optimized_away;
        let by_group = !self.j.group_list.is_empty();
        let mut group_list = self.j.group_list.clone();
        self.j.group_fields = group_list.iter().map(|g| self.r.items.slot(g.item)).collect();
        if grouping {
            self.make_sum_func_list();
        }
        let need_tmp = self.j.need_tmp_before_win;
        let plan_is_const = self.j.tabs.is_empty() || self.j.plan_is_const();
        let limit = self.r.lex[self.expression].select_limit_cnt;
        let mut order = self.j.order.clone();
        let mut in_temp_table = false;
        if by_group && !plan_is_const {
            if self.j.ordered_index_usage == OrderedIndexUsage::GroupBy {
                // The rows come in the order of the groups.
            } else if self.j.simple_group {
                self.sort_first_table(&group_list, HA_POS_ERROR);
            } else if self.j.tmp_table_param.allow_group_via_temp_table {
                in_temp_table = true;
                if order.is_empty()
                    && !self.j.skip_sort_order
                    && group_list.iter().any(|g| g.direction != OrderDirection::NotRelevant)
                {
                    order = std::mem::take(&mut group_list);
                }
            } else {
                let filesort = self.filesort(&group_list, HA_POS_ERROR);
                self.j.steps.push(Step::Sort(filesort, false));
            }
        }
        if grouping {
            self.j.steps.push(if in_temp_table {
                Step::TemptableAggregate
            } else {
                Step::Aggregate
            });
        }
        let sorts = !order.is_empty() && !plan_is_const && self.j.ordered_index_usage != OrderedIndexUsage::OrderBy;
        if (self.j.select_distinct || sorts && grouping)
            && let Some(having) = self.j.having_cond.take()
        {
            self.j.steps.push(Step::Filter(having));
        }
        if self.j.select_distinct {
            self.j.steps.push(Step::Distinct);
        }
        if sorts {
            if !need_tmp && !grouping && self.j.simple_order {
                let later = self.j.const_tables + 1..self.j.primary_tables;
                let filters = later.into_iter().any(|i| {
                    let t = &self.j.tabs[self.j.best_ref[i]];
                    t.condition.is_some() || t.keyuse.is_some() && t.first_inner.is_none()
                });
                if filters {
                    self.j.select_limit = HA_POS_ERROR;
                }
                let one = self.j.plan_is_single_table() && !self.j.calc_found_rows;
                self.sort_first_table(&order, if one { limit } else { self.j.select_limit });
            } else {
                let all = has_group_by && !in_temp_table;
                let limited = if self.j.calc_found_rows || has_group_by {
                    self.j.select_limit
                } else {
                    limit
                };
                let filesort = self.filesort(&order, if all { HA_POS_ERROR } else { limited });
                self.j.steps.push(Step::Sort(filesort, grouping));
            }
        }
        Ok(())
    }

    /// `add_sorting_to_table` of the first table of the plan that is no constant.
    fn sort_first_table(&mut self, list: &[Order], limit: u64) {
        let tab = self.j.best_ref[self.j.const_tables];
        if matches!(self.j.tabs[tab].join_type, JoinType::Const | JoinType::EqRef) {
            return;
        }
        self.j.tabs[tab].filesort = Some(Box::new(self.filesort(list, limit)));
    }

    pub(crate) fn uses_filesort(&self) -> bool {
        self.j.tabs.iter().any(|t| t.filesort.is_some()) || self.j.steps.iter().any(|s| matches!(s, Step::Sort(..)))
    }

    /// The part of `create_root_access_path_for_join` that is about what comes after the join.
    pub(crate) fn attach_steps(&mut self, mut path: AccessPath) -> AccessPath {
        for step in self.j.steps.clone() {
            path = match step {
                Step::Aggregate => path.aggregate(),
                Step::TemptableAggregate => path.temptable_aggregate(),
                Step::Filter(condition) => path.filter(condition),
                Step::Distinct => path.distinct(),
                Step::Sort(filesort, after_groups) => path.sort(filesort, after_groups),
            };
        }
        path
    }
}

/// What is done with the rows of the join before LIMIT: MySQL has a temporary table for each but the plain aggregation.
#[derive(Clone, Debug)]
pub enum Step {
    Aggregate,
    TemptableAggregate,
    Filter(ItemId),
    Distinct,
    /// Of rows, or of groups.
    Sort(Filesort, bool),
}
