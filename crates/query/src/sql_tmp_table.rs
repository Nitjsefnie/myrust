// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/temp_table_param.h, sql/sql_select.cc (count_field_types, calc_group_buffer, make_tmp_tables_info).

//! Temporary tables between the join and the result.

use crate::sql_optimizer::{Optimizer, OrderedIndexUsage};
use crate::{AccessPath, HA_POS_ERROR};
use item::{ItemKind, PROP_AGGREGATION};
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

    /// `make_tmp_tables_info`
    pub(crate) fn make_tmp_tables_info(&mut self) -> Result<(), Reported> {
        if self.j.need_tmp_before_win {
            return Err(self.r.not_supported("a temporary table"));
        }
        let has_group_by = self.j.grouped;
        if self.j.grouped || self.j.implicit_grouping {
            self.j.group_fields = self.j.group_list.iter().map(|g| self.r.items.slot(g.item)).collect();
            self.make_sum_func_list();
            self.j.do_aggregate = true;
        }
        let by_group = !self.j.group_list.is_empty();
        if !self.j.tabs.is_empty() && (by_group || !self.j.order.is_empty()) && !self.j.plan_is_const() {
            let usage = if by_group {
                OrderedIndexUsage::GroupBy
            } else {
                OrderedIndexUsage::OrderBy
            };
            if has_group_by {
                self.j.select_limit = HA_POS_ERROR;
            }
            if self.j.ordered_index_usage != usage {
                return Err(self.r.not_supported("sorting"));
            }
        }
        Ok(())
    }

    pub(crate) fn uses_filesort(&self) -> bool {
        self.j.tabs.iter().any(|t| t.filesort.is_some())
    }

    /// The part of `create_root_access_path_for_join` about temporary tables.
    pub(crate) fn attach_tmp_tables(&mut self, path: AccessPath) -> Result<AccessPath, Reported> {
        Ok(path)
    }

    /// A table that is sorted before it is joined.
    pub(crate) fn sort_table_path(&mut self, _tab: usize, path: AccessPath) -> Result<AccessPath, Reported> {
        Ok(path)
    }
}
