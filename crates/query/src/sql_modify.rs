// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_update.cc (update_single_table), sql/sql_delete.cc (delete_from_single_table) as far as they plan,
// sql/opt_explain.h (Modification_plan), sql/sql_select.cc (get_index_for_order).

//! How UPDATE and DELETE of one table find their rows: not by `JOIN`, but by a range, an index that has the order, or a scan.

use crate::opt_costmodel::TableCosts;
use crate::opt_explain::{merged_paths, used_index};
use crate::opt_explain_format::ModType;
use crate::range_optimizer::{EQ_RANGE, RangeRequest, RangeResult};
use crate::sql_opt_exec_shared::{JoinType, Position};
use crate::sql_optimizer::Conditions;
use crate::sql_optimizer::{CondResult, HA_POS_ERROR, Optimizer, Which};
use crate::sql_select::SortClause;
use crate::{AccessPath, AccessPathKind, Join, Order, OrderDirection, Resolver};
use errors::{ER_UPDATE_WITHOUT_KEY_IN_SAFE_MODE, HaError};
use handler::{Bitmap, HA_NOSAME, HA_PRIMARY_KEY_IN_READ_INDEX, MAX_KEY, Table};
use item::{ItemId, TableId};
use session::query_options::OPTION_SAFE_UPDATES;
use session::{Reported, SERVER_QUERY_NO_INDEX_USED};

/// `Modification_plan`, with the path that it describes.
#[derive(Debug)]
pub struct ModificationPlan {
    pub mod_type: ModType,
    pub table: TableId,
    /// `None`: a condition and a sort are in `path`, or there are none.
    pub path: AccessPath,
    pub row_condition: Option<ItemId>,
    pub condition: Option<ItemId>,
    pub range_scan: Option<Box<AccessPath>>,
    pub possible_keys: u64,
    pub key: Option<u32>,
    pub limit: u64,
    pub need_tmp_table: bool,
    pub need_sort: bool,
    pub used_key_is_modified: bool,
    /// The rows have to be found before one of them is changed.
    pub buffered: bool,
    pub message: Option<&'static str>,
    pub zero_result: bool,
    pub examined_rows: u64,
    /// The engine has deleted the `examined_rows` at once.
    pub is_done: bool,
}

impl ModificationPlan {
    fn new(table: TableId, mod_type: ModType) -> ModificationPlan {
        ModificationPlan {
            mod_type,
            table,
            path: AccessPath::table_scan(table),
            row_condition: None,
            condition: None,
            range_scan: None,
            possible_keys: 0,
            key: None,
            limit: HA_POS_ERROR,
            need_tmp_table: false,
            need_sort: false,
            used_key_is_modified: false,
            buffered: false,
            message: None,
            zero_result: false,
            examined_rows: 0,
            is_done: false,
        }
    }

    /// INSERT and REPLACE, whose rows come from no table.
    pub fn insert_values(table: TableId, mod_type: ModType) -> ModificationPlan {
        ModificationPlan::new(table, mod_type)
    }

    fn no_rows(table: TableId, mod_type: ModType, message: &'static str) -> ModificationPlan {
        ModificationPlan {
            path: AccessPath::zero_rows(message),
            limit: 0,
            message: Some(message),
            zero_result: true,
            ..ModificationPlan::new(table, mod_type)
        }
    }
}

/// `is_key_used`: whether one of the columns is in the key, or in the primary key that the engine keeps with each.
pub fn is_key_used(table: &Table, key: u32, columns: &Bitmap) -> bool {
    let has = |key: u32| {
        let parts = table.share.keys[key as usize].user_parts();
        parts.iter().any(|p| columns.is_set(p.field_index.into()))
    };
    let share = &table.share;
    let primary = table.state.cached_table_flags & HA_PRIMARY_KEY_IN_READ_INDEX != 0 && share.has_primary_key();
    has(key) || primary && has(share.primary_key)
}

/// `partition_key_modified` with more than one partition to read: a row can move to one that is read later.
pub fn may_meet_moved_rows(table: &Table) -> bool {
    let info = table.part_info.as_ref();
    info.is_some_and(|p| p.read_partitions.count() > 1 && p.info.full_part_field_set.overlaps(&table.write_set))
}

/// `uses_index_on_fields`
pub fn range_uses_columns(table: &Table, range: &AccessPath, columns: &Bitmap) -> bool {
    match used_index(&range.kind) {
        Some(key) => is_key_used(table, key, columns),
        None => merged_paths(&range.kind, table)
            .iter()
            .any(|path| range_uses_columns(table, path, columns)),
    }
}

/// `key_used_on_scan`: the key whose order a scan of the table follows.
fn key_used_on_scan(table: &Table) -> Option<u32> {
    let primary = table.share.primary_key;
    (primary != MAX_KEY && table.file.primary_key_is_clustered()).then_some(primary)
}

/// `unique_key_range`: one row at most.
fn unique_key_range(table: &Table, range: &AccessPathKind) -> bool {
    match range {
        AccessPathKind::IndexRangeScan(scan) => {
            let key = &table.share.keys[scan.index as usize];
            let all = handler::make_prev_keypart_map(key.user_defined_key_parts.into());
            key.flags & HA_NOSAME != 0
                && matches!(&scan.ranges[..], [one] if one.flag & EQ_RANGE != 0 && one.min_keypart_map == all)
        }
        _ => false,
    }
}

impl Resolver<'_> {
    /// The plan of UPDATE or DELETE of one table; what it selects by is in the current block. `row_by_row`: triggers or the log want each row that is deleted.
    pub fn plan_modification(
        &mut self,
        table: TableId,
        mod_type: ModType,
        row_by_row: bool,
    ) -> Result<ModificationPlan, Reported> {
        let block = self.lex.current();
        let expression = self.lex[block].master.expect("the statement has a query");
        for inner in self.lex[block].inner_query_expressions.clone() {
            match self.lex[inner]
                .derived_table
                .filter(|&t| self.lex[t].uses_materialization())
            {
                Some(table) => self.optimize_derived(table)?,
                None => self.optimize_expression(inner)?,
            }
        }
        self.set_limit(expression, block)?;
        let join = Join {
            order: self.lex[block].order_list.clone(),
            const_table_map: item::INNER_TABLE_BIT,
            found_const_table_map: item::INNER_TABLE_BIT,
            ..Default::default()
        };
        let mut optimizer = Optimizer::new(self, block, expression, join);
        let plan = optimizer.plan_modification(table, mod_type, row_by_row);
        let mut join = optimizer.j;
        // MySQL prints the statement as it was before the plan.
        join.where_cond = self.lex[block].where_cond;
        self.lex[block].join = Some(Box::new(join));
        let plan = plan?;
        self.lex[expression].root_access_path = Some(plan.path.clone());
        self.lex[expression].optimized = true;
        Ok(plan)
    }

    /// `ER_UPDATE_WITHOUT_KEY_IN_SAFE_MODE` with `get_first_condition_message`
    pub fn without_key_in_safe_mode(&mut self) -> Reported {
        let first = self.thd.da().conditions.first();
        let first = first.map_or(Vec::new(), |c| c.message_text.to_vec());
        self.thd
            .my_error(ER_UPDATE_WITHOUT_KEY_IN_SAFE_MODE, &[(&first).into()])
    }
}

impl Optimizer<'_, '_> {
    fn plan_modification(
        &mut self,
        table: TableId,
        mod_type: ModType,
        row_by_row: bool,
    ) -> Result<ModificationPlan, Reported> {
        let is_delete = mod_type == ModType::Delete;
        let limit = self.r.lex[self.expression].select_limit_cnt;
        let using_limit = limit != HA_POS_ERROR;
        let nothing = |message| ModificationPlan::no_rows(table, mod_type, message);
        if limit == 0 {
            return Ok(nothing("LIMIT is zero"));
        }
        self.init_planner_arrays()?;
        self.j.const_table_map = item::INNER_TABLE_BIT;
        let mut cond = self.r.lex[self.block].where_cond;
        let safe_update = self.r.thd.variables.option_bits & OPTION_SAFE_UPDATES != 0;
        let is_explain = self.r.lex.is_explain;
        self.prune_partitions(table, cond)?;
        let pruned = self.r.tables[table].part_info.as_ref();
        if pruned.is_some_and(|p| p.read_partitions.iter().next().is_none()) {
            return Ok(nothing("No matching rows after partition pruning"));
        }
        self.substitute_gc(cond)?;
        if is_delete && !using_limit && !self.r.lex[self.block].m_empty_query {
            let holds = match cond {
                None => true,
                Some(c) if self.r.items[c].base.const_item() => {
                    self.r.eval_item(c, |cx| cx.val_int(c))??.unwrap_or(0) != 0
                }
                Some(_) => false,
            };
            self.r.thd.check_error()?;
            if holds && !row_by_row && self.delete_all_rows(table, is_explain, safe_update)? {
                return Ok(ModificationPlan {
                    message: Some("Deleting all rows"),
                    examined_rows: self.stats_records(0),
                    limit: 0,
                    is_done: !is_explain,
                    ..ModificationPlan::new(table, mod_type)
                });
            }
        }
        if cond.is_some() {
            let nest = self.r.lex[self.block].table_nest.clone();
            let value = self.optimize_cond(&mut cond, Some(&nest))?;
            if value == CondResult::False {
                return Ok(nothing("Impossible WHERE"));
            }
            if let Some(c) = cond {
                let c = self.substitute_for_best_equal_field(c, self.j.cond_equal)?;
                self.r.items.update_used_tables(c);
                cond = Some(c);
            }
        }
        let mut range = None;
        if let Some(c) = cond {
            let request = RangeRequest {
                tab: 0,
                keys_to_use: !0,
                prev_tables: 0,
                read_tables: 0,
                limit,
                force_quick_range: safe_update,
                direction: OrderDirection::NotRelevant,
            };
            match self.test_quick_select(request, Some(c))? {
                RangeResult::Impossible => return Ok(nothing("Impossible WHERE")),
                RangeResult::None => {}
                RangeResult::Path(path) => range = Some(path),
            }
            self.r.thd.check_error()?;
        }
        if self.j.tabs[0].quick.keys == 0 {
            self.r.thd.server_status |= SERVER_QUERY_NO_INDEX_USED;
            if safe_update && !using_limit && !is_explain {
                return Err(self.r.without_key_in_safe_mode());
            }
        }
        if !is_delete {
            self.r.init_ftfuncs(self.block)?;
        }
        if let Some(c) = cond {
            self.update_const_key_parts(table, c);
            // `simple_remove_const`
            let order = std::mem::take(&mut self.j.order);
            let is_const = |o: &Order| self.check_field_is_const(c, self.order_item(o), &mut None);
            self.j.order = order.into_iter().filter(|o| !is_const(o)).collect();
        }
        let has_order = !self.j.order.is_empty();
        let (mut key, mut need_sort, mut reverse) = (None, false, false);
        if !is_delete || self.r.lex[self.block].is_ordered() {
            (key, need_sort, reverse) = self.index_for_order(table, limit, &mut range)?;
        }
        let open = &self.r.tables[table];
        let mut used_key_is_modified = false;
        if !is_delete {
            if need_sort {
                key = key_used_on_scan(open);
            }
            used_key_is_modified = match (key, &range) {
                (Some(key), _) => is_key_used(open, key, &open.write_set),
                (None, Some(range)) => {
                    !unique_key_range(open, &range.kind) && range_uses_columns(open, range, &open.write_set)
                }
                _ => false,
            } || may_meet_moved_rows(open);
        }
        let examined_rows = match &range {
            Some(range) => range.num_output_rows as u64,
            None if cond.is_none() && !need_sort && using_limit => limit,
            None => self.stats_records(0),
        };
        let mut path = match (&range, key) {
            (Some(range), _) => (**range).clone(),
            (None, Some(key)) if has_order && !need_sort => AccessPath::index_scan(table, key, true, reverse),
            (None, _) => AccessPath::table_scan(table),
        };
        if need_sort {
            if let Some(c) = cond {
                path = path.filter(c);
            }
            let order = self.j.order.clone();
            let mut filesort = self.filesort_in_slice(None, table, &order, true, false);
            if !is_delete {
                filesort.limit = limit;
            }
            self.set_explain_flag(SortClause::OrderBy, crate::SortProperty::UsingFilesort);
            path = path.sort(filesort);
        }
        Ok(ModificationPlan {
            path,
            row_condition: cond.filter(|_| !need_sort),
            condition: cond,
            possible_keys: self.j.tabs[0].quick.possible_keys,
            key,
            limit,
            need_tmp_table: !is_delete && !need_sort && (used_key_is_modified || has_order),
            need_sort,
            used_key_is_modified,
            buffered: need_sort || !is_delete && (used_key_is_modified || has_order),
            examined_rows,
            range_scan: range,
            ..ModificationPlan::new(table, mod_type)
        })
    }

    /// `ha_delete_all_rows` in place of reading the rows; not every engine has it.
    fn delete_all_rows(&mut self, table: TableId, is_explain: bool, safe_update: bool) -> Result<bool, Reported> {
        if is_explain {
            return Ok(true);
        }
        if safe_update {
            return Err(self.r.without_key_in_safe_mode());
        }
        match self.r.tables[table].ha_delete_all_rows(self.r.thd) {
            Ok(()) => Ok(true),
            Err(HaError::WRONG_COMMAND) => Ok(false),
            Err(e) => Err(self.r.tables[table].print_error(self.r.thd, e)),
        }
    }

    /// `TABLE::update_const_key_parts`
    fn update_const_key_parts(&mut self, table: TableId, cond: ItemId) {
        let context = self.r.lex[self.block].context.expect("every block has one");
        let share = self.r.tables[table].share.clone();
        for (k, key) in share.keys.iter().enumerate() {
            for (part, info) in key.user_parts().iter().enumerate() {
                let field = self.r.new_field_item(context, table, info.field_index);
                if !self.check_field_is_const(cond, field, &mut None) {
                    break;
                }
                self.j.tabs[0].set_const_key_part(k as u32, part as u32);
            }
        }
    }

    /// `get_index_for_order`: the key to read by, whether the rows have to be sorted, and whether it is read backwards.
    fn index_for_order(
        &mut self,
        table: TableId,
        limit: u64,
        range: &mut Option<Box<AccessPath>>,
    ) -> Result<(Option<u32>, bool, bool), Reported> {
        let open = &self.r.tables[table];
        let kind = range.as_ref().map(|r| &r.kind);
        if kind.is_some_and(|r| unique_key_range(open, r)) {
            return Ok((None, false, false));
        }
        if self.j.order.is_empty() {
            let key = match kind {
                Some(range) => used_index(range),
                None => key_used_on_scan(open),
            };
            return Ok((key, false, false));
        }
        let list = self.j.order.clone();
        let sorted_by = |o: &Order| {
            self.r
                .items
                .field_of(self.r.items.real_item(self.order_item(o)))
                .is_some()
        };
        if !list.iter().all(sorted_by) {
            return Ok((None, true, false));
        }
        if let Some(range) = range {
            let Some(key) = used_index(&range.kind) else {
                return Ok((None, true, false));
            };
            let order = self.test_if_order_by_key(&list, 0, key);
            if order.direction != 0
                && let AccessPathKind::IndexRangeScan(scan) = &mut range.kind
            {
                scan.sorted = true;
            }
            return Ok(match order.direction {
                1 => (Some(key), false, false),
                -1 if !order.skip_quick => {
                    if let AccessPathKind::IndexRangeScan(scan) = &mut range.kind {
                        let own = self.r.tables[table].share.keys[key as usize].user_defined_key_parts;
                        scan.using_extended_key_parts = order.used_key_parts > own.into();
                        scan.reverse = true;
                    }
                    (Some(key), false, false)
                }
                _ => (None, true, false),
            });
        }
        if limit != HA_POS_ERROR {
            self.j.tabs[0].join_type = JoinType::All;
            self.j.tabs[0].position = Some(Position {
                read_cost: self.r.tables[table].table_scan_cost(),
                ..Default::default()
            });
            let usable = self.r.lex[table].keys_in_use_for_order_by;
            if let Some((key, direction)) = self.cheaper_ordering(0, Which::Order, &list, usable, limit) {
                return Ok((Some(key), false, direction < 0));
            }
        }
        Ok((None, true, false))
    }
}
