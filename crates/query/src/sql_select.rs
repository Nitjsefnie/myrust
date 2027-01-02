// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_select.cc (make_tmp_tables_info and what it calls), sql/sql_executor.cc (create_intermediate_table,
// change_to_use_tmp_fields, setup_tmptable_write_func).

//! What happens between the join and the result: temporary tables for groups, distinct rows, order and windows, and the items that read them.
//!
//! The same expression is computed from the rows of the join first, and read from a column of a temporary table later. `base_ref_items`, to which
//! ORDER BY, HAVING and references point, therefore holds other items in each phase: a slice for each (`RefSlices`).

use crate::sql_opt_exec_shared::{JoinTab, JoinType, OpType, PSEUDO_TABLE_BITS};
use crate::sql_optimizer::{HA_POS_ERROR, Optimizer, OrderedIndexUsage};
use crate::sql_tmp_table::{TempTableParam, TmpTableRequest};
use crate::{AccessPathKind, Filesort, Order, OrderDirection, SortField};
use handler::{FieldType, ItemResult};
use item::item_func_var::ItemFuncSetUserVar;
use item::item_rollup::ItemRollupGroupItem;
use item::*;
use session::Reported;
use session::query_options::{OPTION_BUFFER_RESULT, SELECT_BIG_RESULT};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

pub const REF_SLICE_TMP1: usize = 1;
pub const REF_SLICE_TMP2: usize = 2;
pub const REF_SLICE_SAVED_BASE: usize = 3;
pub const REF_SLICE_WIN_1: usize = 4;

/// `JOIN::ref_items`: what `base_ref_items` holds in each phase. An empty one is not there (`is_null()`).
#[derive(Debug, Default)]
pub struct RefSlices {
    slots: Vec<SlotId>,
    slices: Vec<Vec<ItemId>>,
    current: AtomicUsize,
}

impl Clone for RefSlices {
    fn clone(&self) -> RefSlices {
        RefSlices {
            slots: self.slots.clone(),
            slices: self.slices.clone(),
            current: self.current.load(Relaxed).into(),
        }
    }
}

impl RefSlices {
    pub fn is_null(&self, slice: usize) -> bool {
        self.slices.get(slice).is_none_or(Vec::is_empty)
    }
    pub fn current(&self) -> usize {
        self.current.load(Relaxed)
    }
    fn set_slice(&mut self, slice: usize, items: Vec<ItemId>) {
        if self.slices.len() <= slice {
            self.slices.resize(slice + 1, Vec::new());
        }
        self.slices[slice] = items;
    }

    /// `JOIN::set_ref_item_slice`
    pub fn set(&self, items: &Items, slice: usize) {
        if self.current() != slice && !self.is_null(slice) {
            for (&slot, &item) in self.slots.iter().zip(&self.slices[slice]) {
                items.set_slot(slot, item);
            }
            self.current.store(slice, Relaxed);
        }
    }
}

/// `enum_explain_sort_clause`: why there is a sort or a temporary table; and `Explain_sort_property`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortClause {
    OrderBy,
    GroupBy,
    Distinct,
    BufferResult,
    Windowing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortProperty {
    UsingFilesort,
    UsingTmptable,
    DupsRemoval,
}

fn is_plain_sum(kind: &ItemKind) -> bool {
    matches!(kind, ItemKind::Sum(s) if s.window.is_none())
}

impl Optimizer<'_, '_> {
    /// `count_field_types`
    pub(crate) fn count_field_types(
        &mut self,
        param: &mut TempTableParam,
        fields: &[ItemId],
        reset_with_sum_func: bool,
        save_sum_fields: bool,
    ) {
        param.sum_func_count = 0;
        param.outer_sum_func_count = 0;
        param.hidden_field_count = 0;
        let save_sum_fields = save_sum_fields || param.precomputed_group_by;
        for &field in fields {
            let real = self.r.items.real_item(field);
            let base = &self.r.items[field].base;
            match &self.r.items[real].kind {
                ItemKind::Sum(s) if s.window.is_none() => {
                    if !base.const_item() {
                        if s.aggr_query_block.is_none_or(|b| b == self.block) {
                            param.allow_group_via_temp_table &= s.allow_group_via_temp_table;
                            param.sum_func_count += 1;
                        }
                    } else if save_sum_fields && real != field {
                        param.sum_func_count += 1;
                    }
                }
                ItemKind::Sum(_) => {}
                // `reset_aggregation`: the aggregates are columns by now, so that their expression can be one too.
                _ if reset_with_sum_func => self.r.items[field].base.accum_properties &= !PROP_AGGREGATION,
                _ => param.outer_sum_func_count += usize::from(base.has(PROP_AGGREGATION)),
            }
        }
    }

    /// `calc_group_buffer`
    pub(crate) fn calc_group_buffer(&mut self) {
        let group: Vec<_> = (self.j.group_list.iter()).map(|g| self.r.items.slot(g.item)).collect();
        if !group.is_empty() {
            self.j.grouped = true;
        }
        // HA_KEY_BLOB_LENGTH, MAX_BLOB_WIDTH
        const LENGTH_BYTES: u32 = 2;
        const MAX_BLOB_WIDTH: u32 = 16_777_216;
        let (mut length, mut nullable) = (0u32, 0);
        for &item in &group {
            let base = &self.r.items[item].base;
            let field = self.r.result_field(&self.result_fields, item).map(|(table, column)| {
                let share = &self.r.tables[table].share;
                share.fields[column as usize].clone()
            });
            let part = match &field {
                Some(field) => match field.field_type() {
                    FieldType::Blob => MAX_BLOB_WIDTH,
                    FieldType::Varchar | FieldType::VarString => field.field_length + LENGTH_BYTES,
                    FieldType::Bit => 8,
                    _ => field.pack_length(),
                },
                None => match self.r.items[item].result_type() {
                    ItemResult::Real | ItemResult::Int => 8,
                    ItemResult::Decimal => {
                        let digits = base.max_length - u32::from(base.decimals > 0);
                        mysys::my_decimal::my_decimal_get_binary_size(digits, base.decimals.into()) as u32
                    }
                    _ if base.is_temporal() => 8,
                    _ if base.data_type == FieldType::Blob => MAX_BLOB_WIDTH,
                    _ => base.max_length.saturating_add(LENGTH_BYTES),
                },
            };
            length = length.saturating_add(part);
            nullable += u32::from(base.nullable);
        }
        self.j.tmp_table_param.group_length = length.saturating_add(nullable);
        self.j.tmp_table_param.group_parts = group.len();
    }

    /// `JOIN::make_sum_func_list`
    fn make_sum_func_list(&mut self, fields: &[ItemId]) {
        self.j.sum_funcs = self.own_sums(fields);
        // `prepare_sum_aggregators`: the index may give each value of a DISTINCT once.
        let need_distinct = self.loose_index_scan() != Some(true);
        for &sum in &self.j.sum_funcs {
            if let ItemKind::Sum(sum) = &self.r.items[sum].kind {
                sum.imp.set_aggregator(need_distinct);
            }
        }
    }

    /// `is_loose_index_scan` of the first table, and then `is_agg_loose_index_scan`: aggregates are still to be computed.
    fn loose_index_scan(&self) -> Option<bool> {
        let tab = &self.j.tabs[*self.j.best_ref.first()?];
        match &tab.range_scan.as_ref()?.kind {
            AccessPathKind::GroupIndexSkipScan(scan) => Some(scan.have_agg_distinct),
            AccessPathKind::IndexSkipScan(scan) => Some(scan.has_aggregate_function),
            _ => None,
        }
    }

    pub(crate) fn own_sums(&self, fields: &[ItemId]) -> Vec<ItemId> {
        let is_own = |&id: &ItemId| {
            matches!(&self.r.items[id].kind,
                ItemKind::Sum(s) if s.window.is_none() && s.aggr_query_block.is_none_or(|b| b == self.block))
                && !self.r.items[id].base.const_item()
        };
        fields.iter().copied().filter(is_own).collect()
    }

    /// `make_group_fields`: from now on groups are told by a change of these.
    fn make_group_fields(&mut self) {
        if self.j.group_fields.is_empty() {
            self.j.group_fields = (self.j.group_list.iter()).map(|g| self.r.items.slot(g.item)).collect();
        }
        self.j.streaming_aggregation = true;
    }

    fn slices(&mut self) -> &mut RefSlices {
        Arc::make_mut(&mut self.j.slices)
    }

    /// `alloc_ref_item_slice`, `copy_ref_item_slice` of REF_SLICE_SAVED_BASE.
    fn save_base_slice(&mut self) {
        let slots = self.r.lex[self.block].base_ref_items[..self.j.fields.len()].to_vec();
        let items = slots.iter().map(|&s| self.r.items.slot(s)).collect();
        let slices = self.slices();
        slices.slots = slots;
        slices.set_slice(REF_SLICE_SAVED_BASE, items);
        slices.current = REF_SLICE_SAVED_BASE.into();
    }

    pub(crate) fn set_ref_item_slice(&mut self, slice: usize) {
        self.j.slices.set(self.r.items, slice);
    }

    /// `compute_ria_idx`: the place in `base_ref_items` of a field, for hidden ones stand behind the others there.
    fn compute_ria_idx(&self, fields: &[ItemId], i: usize) -> usize {
        let border = fields.iter().filter(|&&f| self.r.items[f].base.hidden).count();
        let added = self.r.lex[self.block].added_non_hidden_fields;
        if i < border {
            return fields.len() - i - 1 - added;
        }
        let idx = i - border;
        if idx >= fields.len() - border - added {
            idx + border
        } else {
            idx
        }
    }

    /// Takes the items that stand for `fields` in the next phase as slice `slice`.
    fn add_slice(&mut self, slice: usize, fields: &[ItemId], new_fields: &[ItemId]) {
        let mut items = new_fields.to_vec();
        for (i, &new) in new_fields.iter().enumerate() {
            let hidden = self.r.items[fields[i]].base.hidden;
            self.r.items[new].base.hidden = hidden;
        }
        for (i, &new) in new_fields.iter().enumerate() {
            items[self.compute_ria_idx(fields, i)] = new;
        }
        self.slices().set_slice(slice, items);
        self.j
            .tmp_fields
            .resize(self.j.tmp_fields.len().max(slice + 1), Vec::new());
        self.j.tmp_fields[slice] = new_fields.to_vec();
        self.set_ref_item_slice(slice);
    }

    /// An item that reads the column an item was put into, with the names of that item.
    fn column_for(&mut self, item: ItemId, (table, column): (TableId, u16)) -> ItemId {
        let field = self.r.tmp_field_item(table, column);
        let name = self.r.items[item].base.item_name.clone();
        let real = self.r.items.real_item(item);
        let origin = match &self.r.items[real].kind {
            ItemKind::Field(f) => Some(f.ident.clone()),
            _ => None,
        };
        let of_ref = match &self.r.items[item].kind {
            ItemKind::Ref(r) => Some(r.ident.clone()),
            _ => None,
        };
        let new = &mut self.r.items[field];
        new.base.item_name = name;
        if let ItemKind::Field(f) = &mut new.kind {
            match (of_ref, origin) {
                (None, Some(origin)) => f.ident = origin,
                (Some(of_ref), origin) => {
                    f.ident.table_name = of_ref.table_name;
                    f.ident.db_name = of_ref.db_name;
                    f.ident.orig_db_name = of_ref.orig_db_name;
                    if let Some(origin) = origin {
                        f.ident.orig_table_name = origin.orig_table_name;
                        f.ident.orig_field_name = origin.orig_field_name;
                    }
                }
                (None, None) => {}
            }
        }
        field
    }

    /// `change_to_use_tmp_fields`: every item that has a column is read from it now, aggregates included.
    fn change_to_use_tmp_fields(&mut self, fields: &[ItemId], slice: usize, windowing: bool) {
        let mut new_fields = Vec::with_capacity(fields.len());
        for &item in fields {
            let base = &self.r.items[item].base;
            let is_sum = matches!(self.r.items[item].kind, ItemKind::Sum(_));
            let sets_variable = self.r.items.is_function_of_type(item, Functype::Suservar);
            let place = self.r.result_field(&self.result_fields, item);
            let new = match place {
                _ if base.has(PROP_AGGREGATION) && !is_sum => item,
                None => {
                    self.replace_rollup_references(item, fields);
                    item
                }
                Some(place) if sets_variable && (!windowing || base.has(PROP_WINDOW_FUNCTION)) => {
                    let column = self.column_for(item, place);
                    self.replace_set_var_item(item, column)
                }
                Some(place) if is_sum && self.r.tables[place.0].group.is_some() => {
                    let column = self.column_for(item, place);
                    let result = self.r.items.sum_result_item(item, column);
                    let name = self.r.items[item].base.item_name.clone();
                    self.r.items[result].base.item_name = name;
                    result
                }
                Some(place) => self.column_for(item, place),
            };
            new_fields.push(new);
        }
        self.add_slice(slice, fields, &new_fields);
    }

    /// `replace_embedded_rollup_references_with_tmp_fields`: an expression over wrapped ones reads those from their columns.
    fn replace_rollup_references(&mut self, item: ItemId, fields: &[ItemId]) {
        // What a window function takes is read through the slots, which hold the columns of its own table while it runs.
        let is_window = matches!(&self.r.items[item].kind, ItemKind::Sum(_));
        if is_window || !self.r.items[item].base.has(PROP_HAS_GROUPING_SET_DEP) {
            return;
        }
        for (i, child) in self.r.items.children(item).to_vec().into_iter().enumerate() {
            if !self.r.items.is_function_of_type(child, Functype::RollupGroupItem) {
                self.replace_rollup_references(child, fields);
                continue;
            }
            let same = fields.iter().find(|&&f| self.r.items.eq(f, child)).copied();
            let place = same.and_then(|f| self.r.result_field(&self.result_fields, f));
            if let Some(place) = place {
                let column = self.column_for(child, place);
                self.r.items.set_child(item, i, column);
            }
        }
    }

    /// `ReplaceSetVarItem`: `@a := x` again, with the value from the column.
    fn replace_set_var_item(&mut self, item: ItemId, column: ItemId) -> ItemId {
        let base = self.r.items[item].base.clone();
        let ItemKind::Func(f) = &self.r.items[item].kind else {
            unreachable!("the caller looked");
        };
        let imp = f
            .imp
            .as_any()
            .downcast_ref::<ItemFuncSetUserVar>()
            .map(|_| f.imp.boxed_clone());
        let new = self.r.items.add(Item {
            base,
            kind: ItemKind::Func(ItemFunc {
                args: [column].into_iter().collect(),
                imp: imp.expect("the function that sets a variable"),
            }),
        });
        self.r.items.update_used_tables(new);
        new
    }

    /// `change_to_use_tmp_fields_except_sums`: the table has the arguments of the aggregates, which are computed from it.
    fn change_to_use_tmp_fields_except_sums(&mut self, fields: &[ItemId], slice: usize) {
        let implicit = self.r.lex[self.block].is_implicitly_grouped();
        let mut new_fields = Vec::with_capacity(fields.len());
        for &item in fields {
            if let Some(new) = self.wrapper_of_column(item) {
                new_fields.push(new);
                continue;
            }
            let used = self.r.items[item].base.used_tables;
            let no_table = used & !(RAND_TABLE_BIT | INNER_TABLE_BIT) == 0;
            let new = if implicit && no_table {
                item
            } else {
                self.get_tmp_table_item(item)
            };
            self.r.items.update_used_tables(new);
            new_fields.push(new);
        }
        self.add_slice(slice, fields, &new_fields);
    }

    /// `replace_contents_of_rollup_wrappers_with_tmp_fields`: the rows of a rollup are still to be made, so that what may be NULL in them stays
    /// wrapped.
    fn wrapper_of_column(&mut self, item: ItemId) -> Option<ItemId> {
        let min_level = match &self.r.items[item].kind {
            ItemKind::Func(f) => f.imp.as_any().downcast_ref::<ItemRollupGroupItem>()?.min_level,
            _ => return None,
        };
        // `find_rollup_item_in_group_list`: a wrapper inside an expression has no column of its own, but that of its group is in the table.
        let is_same = |&f: &ItemId| match &self.r.items[f].kind {
            ItemKind::Func(f) => {
                let wrapper = f.imp.as_any().downcast_ref::<ItemRollupGroupItem>();
                wrapper.is_some_and(|w| w.min_level == min_level)
            }
            _ => false,
        };
        let of_group = self.j.fields.iter().copied().filter(is_same);
        let place = std::iter::once(item)
            .chain(of_group)
            .find_map(|i| self.r.result_field(&self.result_fields, i));
        let inner = match place {
            Some(place) => self.column_for(item, place),
            None => self.r.items.children(item)[0],
        };
        let base = self.r.items[item].base.clone();
        let new = self.r.items.add(Item {
            base,
            kind: ItemKind::Func(ItemFunc {
                args: [inner].into_iter().collect(),
                imp: Box::new(ItemRollupGroupItem::new(min_level)),
            }),
        });
        self.r.items.update_used_tables(new);
        self.r.lex[self.block].rollup_items.push(new);
        Some(new)
    }

    /// `get_tmp_table_item`
    fn get_tmp_table_item(&mut self, item: ItemId) -> ItemId {
        let base = &self.r.items[item].base;
        let computed_before = !base.has(PROP_AGGREGATION | PROP_WINDOW_FUNCTION)
            && !(base.const_for_execution() && self.r.evaluate_during_optimization(item, self.block));
        match &self.r.items[item].kind {
            ItemKind::Field(_) | ItemKind::Ref(_) => {}
            ItemKind::Func(_) | ItemKind::Cond(_) if self.j.rollup && base.has(PROP_HAS_GROUPING_SET_DEP) => {
                for (i, child) in self.r.items.children(item).to_vec().into_iter().enumerate() {
                    let new = self
                        .wrapper_of_column(child)
                        .unwrap_or_else(|| self.get_tmp_table_item(child));
                    self.r.items.set_child(item, i, new);
                }
                return item;
            }
            ItemKind::Func(_) | ItemKind::Cond(_) | ItemKind::Subselect(_) if computed_before => {}
            _ => return item,
        }
        match self.r.result_field(&self.result_fields, item) {
            Some(place) => self.column_for(item, place),
            None => match &self.r.items[item].kind {
                ItemKind::Ref(r) => {
                    let target = self.r.items.ref_item(r);
                    self.get_tmp_table_item(target)
                }
                _ => item,
            },
        }
    }

    pub(crate) fn set_explain_flag(&mut self, clause: SortClause, property: SortProperty) {
        if !self.j.explain_flags.contains(&(clause, property)) {
            self.j.explain_flags.push((clause, property));
        }
    }

    pub(crate) fn group_clause(&self) -> SortClause {
        match self.j.group_is_distinct {
            true => SortClause::Distinct,
            false => SortClause::GroupBy,
        }
    }

    /// `create_intermediate_table`
    fn create_intermediate_table(
        &mut self,
        fields: &[ItemId],
        group: &[Order],
        save_sum_fields: bool,
    ) -> Result<usize, Reported> {
        let b = &self.r.lex[self.block];
        let options = b.active_options;
        let windowing = !b.windows.is_empty();
        let no_order = self.j.order.is_empty() || self.j.skip_sort_order;
        let rows_limit = if no_order && group.is_empty() && !windowing && !b.with_sum_func {
            self.j.select_limit
        } else {
            HA_POS_ERROR
        };
        let mut param = self.j.tmp_table_param.clone();
        param.skip_create_table = true;
        let is_last = param.window.is_some_and(|w| self.r.lex.windows[w as usize].is_last);
        let distinct = self.j.select_distinct && self.j.group_list.is_empty() && (!windowing || is_last);
        let request = TmpTableRequest {
            fields,
            group,
            distinct,
            save_sum_fields,
            all_columns: false,
            select_options: options,
            rows_limit,
            alias: "",
        };
        let mut results = std::mem::take(&mut self.result_fields);
        let table = self.r.create_tmp_table(self.block, &mut param, request, &mut results);
        self.result_fields = results;
        let table = table?;
        self.j.tmp_table_param.using_outer_summary_function = param.using_outer_summary_function;
        let is_distinct = self.r.tables[table].share.is_distinct;
        let has_group = self.r.tables[table].group.is_some();
        if param.window.is_none() {
            let clause = if has_group {
                Some(self.group_clause())
            } else if is_distinct || self.j.select_distinct {
                Some(SortClause::Distinct)
            } else {
                let nothing = self.j.group_list.is_empty() && (self.j.order.is_empty() || windowing);
                let asked = options & (SELECT_BIG_RESULT | OPTION_BUFFER_RESULT) != 0;
                (nothing && !self.j.select_distinct || asked).then_some(SortClause::BufferResult)
            };
            if let Some(clause) = clause {
                self.set_explain_flag(clause, SortProperty::UsingTmptable);
            }
        }
        self.j.tmp_tabs.push(JoinTab {
            table: Some(table),
            idx: self.j.primary_tables + self.j.tmp_tabs.len(),
            tmp_table_param: Some(Box::new(param)),
            ..Default::default()
        });
        let tab = self.j.tmp_tabs.len() - 1;
        let all_fields = self.j.fields.clone();
        if !self.j.group_list.is_empty() && self.j.simple_group {
            if self.j.ordered_index_usage != OrderedIndexUsage::GroupBy {
                let (group, clause) = (self.j.group_list.clone(), self.group_clause());
                self.add_sorting_to_table(self.j.const_tables, &group, clause);
            }
            self.make_group_fields();
            self.make_sum_func_list(&all_fields);
            self.j.group_list.clear();
        } else {
            self.make_sum_func_list(&all_fields);
            if self.j.group_list.is_empty()
                && !is_distinct
                && !self.j.order.is_empty()
                && self.j.simple_order
                && self.r.lex[self.block].olap == crate::OlapType::Unspecified
                && !self.j.windows_sort
            {
                if self.j.ordered_index_usage != OrderedIndexUsage::OrderBy {
                    let order = self.j.order.clone();
                    self.add_sorting_to_table(self.j.const_tables, &order, SortClause::OrderBy);
                }
                self.j.order.clear();
            }
        }
        Ok(tab)
    }

    /// The table number `idx` of the plan: one of the query, or behind them a temporary one.
    fn qep_tab(&mut self, idx: usize) -> &mut JoinTab {
        match idx.checked_sub(self.j.primary_tables) {
            Some(tmp) => &mut self.j.tmp_tabs[tmp],
            None => {
                let tab = self.j.best_ref[idx];
                &mut self.j.tabs[tab]
            }
        }
    }

    /// `JOIN::add_sorting_to_table`
    fn add_sorting_to_table(&mut self, idx: usize, list: &[Order], clause: SortClause) {
        let tab = self.qep_tab(idx);
        if matches!(tab.join_type, JoinType::Const | JoinType::EqRef) {
            return;
        }
        // A table of the query is read with the items of the first phase.
        let (slice, table) = (tab.ref_item_slice.or(Some(REF_SLICE_SAVED_BASE)), tab.table());
        self.set_explain_flag(clause, SortProperty::UsingFilesort);
        let changes_rows = self.r.lex.needs_row_ids && Some(self.expression) == self.r.lex.unit;
        let force_sort_rowids = changes_rows || self.weedout_goes_past(idx);
        let filesort = self.filesort_in_slice(slice, table, list, force_sort_rowids, false);
        self.qep_tab(idx).filesort = Some(Box::new(filesort));
    }

    /// A weedout begins at or before the table and ends behind it: it needs the position of the row.
    fn weedout_goes_past(&self, idx: usize) -> bool {
        self.j.weedouts.iter().any(|w| w.first <= idx && w.end > idx)
    }

    /// `Filesort(…)` with the items that the list has in this phase.
    pub(crate) fn filesort_in_slice(
        &mut self,
        slice: Option<usize>,
        table: TableId,
        list: &[Order],
        force_sort_rowids: bool,
        remove_duplicates: bool,
    ) -> Filesort {
        let current = self.j.slices.current();
        if let Some(slice) = slice {
            self.set_ref_item_slice(slice);
        }
        let field = |o: &Order| SortField {
            item: self.r.items.slot(o.item),
            reverse: o.direction == OrderDirection::Desc,
        };
        let filesort = Filesort {
            order: list.iter().map(field).collect(),
            limit: HA_POS_ERROR,
            tables: vec![table],
            remove_duplicates,
            force_sort_rowids,
        };
        self.set_ref_item_slice(current);
        filesort
    }

    /// `setup_tmptable_write_func`
    fn setup_tmptable_write_func(&mut self, tab: usize) {
        let sums = self.j.sum_funcs.clone();
        let streaming = self.j.streaming_aggregation;
        let t = &mut self.j.tmp_tabs[tab];
        let table = &self.r.tables[t.table()];
        let param = t.tmp_table_param.as_mut().expect("it was made with it");
        let is_window = t.ref_item_slice.is_some_and(|s| s >= REF_SLICE_WIN_1);
        let copy_sums = if table.group.is_some() && param.sum_func_count > 0 && !param.precomputed_group_by {
            t.op_type = OpType::AggregateIntoTmpTable;
            false
        } else if streaming && !param.precomputed_group_by {
            t.op_type = OpType::AggregateThenMaterialize;
            true
        } else {
            t.op_type = if is_window {
                OpType::WindowingFunction
            } else {
                OpType::Materialize
            };
            param.precomputed_group_by
        };
        if copy_sums {
            for sum in sums {
                if let Some((_, column)) = self.result_fields.get(&sum) {
                    param.items_to_copy.push((sum, *column));
                }
            }
        }
    }

    /// `test_if_subpart`
    fn test_if_subpart(&mut self) -> bool {
        let (a, b) = (&self.j.group_list, &self.j.order);
        let same = |(x, y): (&Order, &Order)| self.r.items.eq(self.r.items.slot(x.item), self.r.items.slot(y.item));
        if b.len() > a.len() || !a.iter().zip(b).all(same) {
            return false;
        }
        let order = self.j.order.clone();
        for (g, o) in self.j.group_list.iter_mut().zip(&order) {
            g.direction = o.direction;
        }
        true
    }

    /// `optimize_distinct`: tables of which no column is selected need only show that there is a row.
    fn optimize_distinct(&mut self) {
        let selected = self.r.lex[self.block].select_list_tables;
        for i in (0..self.j.primary_tables).rev() {
            let tab = self.j.best_ref[i];
            if selected & self.map_of(tab) != 0 {
                break;
            }
            self.j.tabs[tab].not_used_in_distinct = true;
        }
        if self.j.skip_sort_order && self.j.ordered_index_usage == OrderedIndexUsage::OrderBy {
            self.j.order.clear();
        }
    }

    /// `add_having_as_tmp_table_cond`: what of HAVING only needs the rows of the table is tested when they are read.
    fn add_having_as_tmp_table_cond(&mut self, idx: usize) -> Result<(), Reported> {
        let having = self.j.having_cond.expect("the caller looked");
        self.r.items.update_used_tables(having);
        let tab = self.qep_tab(idx);
        let map = match tab.table {
            Some(table) if tab.is_table_ref => self.r.lex[table].map,
            _ => 1,
        };
        let used = map | PSEUDO_TABLE_BITS;
        if let Some(cond) = self.make_cond_for_table(having, used, 0, false)? {
            let own = self.qep_tab(idx).condition;
            let both = self.and_conditions(own, Some(cond)).expect("one is given");
            self.r.items.apply_is_true(both);
            self.qep_tab(idx).condition = Some(both);
            self.j.having_cond = self.make_cond_for_table(having, !0, !used, false)?;
        }
        Ok(())
    }

    /// `make_tmp_tables_info`
    pub(crate) fn make_tmp_tables_info(&mut self) -> Result<(), Reported> {
        let has_tables = !self.j.tabs.is_empty();
        let primary = self.j.primary_tables;
        let mut curr_fields = self.j.fields.clone();
        let mut curr = self.j.const_tables;
        let mut materialize_join = false;
        let has_windows = !self.r.lex[self.block].windows.is_empty();
        let plan_is_const = !has_tables || self.j.plan_is_const();
        let windowing_steps =
            has_windows && !plan_is_const && !self.j.implicit_grouping && !self.j.group_optimized_away;
        self.j.windowing_steps = windowing_steps;
        self.j.having_for_explain = self.j.having_cond;
        if let Some(has_aggregates) = self.loose_index_scan() {
            self.j.tmp_table_param.precomputed_group_by = !has_aggregates;
        }
        let has_group_by = self.j.grouped;
        let mut exec_has_group = false;
        let hidden = |o: &Self, fields: &[ItemId]| fields.iter().filter(|&&f| o.r.items[f].base.hidden).count();
        if self.j.need_tmp_before_win {
            self.save_base_slice();
            let tmp_group = match self.j.simple_group {
                true => Vec::new(),
                false => self.j.group_list.clone(),
            };
            self.j.tmp_table_param.hidden_field_count = hidden(self, &curr_fields);
            let save_sums = !self.j.group_list.is_empty() && self.j.simple_group;
            let tab = self.create_intermediate_table(&curr_fields, &tmp_group, save_sums)?;
            curr = primary + tab;
            let table = self.j.tmp_tabs[tab].table();
            let is_distinct = self.r.tables[table].share.is_distinct;
            exec_has_group = self.r.tables[table].group.is_some();
            if is_distinct {
                self.optimize_distinct();
            }
            if self.j.streaming_aggregation || exec_has_group || self.j.tmp_table_param.precomputed_group_by {
                self.change_to_use_tmp_fields(&curr_fields, REF_SLICE_TMP1, false);
            } else {
                self.change_to_use_tmp_fields_except_sums(&curr_fields, REF_SLICE_TMP1);
            }
            curr_fields = self.j.tmp_fields[REF_SLICE_TMP1].clone();
            self.j.tmp_tabs[tab].ref_item_slice = Some(REF_SLICE_TMP1);
            self.setup_tmptable_write_func(tab);
            if self.j.having_cond.is_some()
                && (self.j.streaming_aggregation || is_distinct && self.j.group_list.is_empty())
            {
                if !self.j.select_distinct {
                    self.add_having_as_tmp_table_cond(curr)?;
                }
                self.j.tmp_tabs[tab].having = self.j.having_cond.take();
            }
            if exec_has_group {
                let has_direction = |g: &Order| g.direction != OrderDirection::NotRelevant;
                if self.j.order.is_empty() && !self.j.skip_sort_order && self.j.group_list.iter().any(has_direction) {
                    self.j.order = self.j.group_list.clone();
                    self.j.order_is_group = true;
                }
                self.j.group_list.clear();
            }
            if self.j.streaming_aggregation || exec_has_group {
                self.j.tmp_table_param.sum_func_count = 0;
            }
            let regroup = !self.j.group_list.is_empty()
                && (!self.test_if_subpart() || self.j.select_distinct || windowing_steps || self.j.rollup);
            let outer_sums = self.j.tmp_table_param.using_outer_summary_function;
            if regroup || self.j.select_distinct && (outer_sums || self.j.rollup) {
                self.calc_group_buffer();
                let mut param = std::mem::take(&mut self.j.tmp_table_param);
                let distinct_only = self.j.select_distinct && self.j.group_list.is_empty();
                self.count_field_types(&mut param, &curr_fields, distinct_only, false);
                param.hidden_field_count = hidden(self, &curr_fields);
                self.j.tmp_table_param = param;
                self.j.streaming_aggregation = false;
                if !exec_has_group && !is_distinct {
                    materialize_join = true;
                    self.set_explain_flag(SortClause::BufferResult, SortProperty::UsingTmptable);
                }
                if self.loose_index_scan().is_some() {
                    self.j.tmp_table_param.precomputed_group_by = true;
                }
                let tab = self.create_intermediate_table(&curr_fields, &[], true)?;
                curr = primary + tab;
                if !self.j.group_list.is_empty() {
                    let clause = self.group_clause();
                    self.set_explain_flag(clause, SortProperty::UsingTmptable);
                    if !plan_is_const {
                        let group = self.j.group_list.clone();
                        self.add_sorting_to_table(curr - 1, &group, clause);
                    }
                    self.make_group_fields();
                }
                if !self.j.group_list.is_empty() || self.j.tmp_table_param.sum_func_count > 0 {
                    self.make_sum_func_list(&curr_fields);
                    self.j.group_list.clear();
                }
                self.change_to_use_tmp_fields(&curr_fields, REF_SLICE_TMP2, false);
                curr_fields = self.j.tmp_fields[REF_SLICE_TMP2].clone();
                self.j.tmp_tabs[tab].ref_item_slice = Some(REF_SLICE_TMP2);
                self.setup_tmptable_write_func(tab);
            }
            let tab = curr - primary;
            if self.r.tables[self.j.tmp_tabs[tab].table()].share.is_distinct {
                self.j.select_distinct = false;
            }
            if self.j.select_distinct && self.j.group_list.is_empty() && !windowing_steps {
                if let Some(having) = self.j.having_cond.take() {
                    self.r.items.update_used_tables(having);
                    self.j.tmp_tabs[tab].having = Some(having);
                }
                self.j.tmp_tabs[tab].needs_duplicate_removal = true;
                self.set_explain_flag(SortClause::Distinct, SortProperty::DupsRemoval);
                self.j.select_distinct = false;
            }
            self.j.streaming_aggregation = false;
            if !self.j.group_optimized_away {
                self.j.grouped = false;
            }
            self.calc_group_buffer();
            let mut param = std::mem::take(&mut self.j.tmp_table_param);
            self.count_field_types(&mut param, &curr_fields, false, false);
            self.j.tmp_table_param = param;
        }
        if (self.j.grouped || self.j.implicit_grouping) && !windowing_steps {
            self.make_group_fields();
            self.make_sum_func_list(&curr_fields);
        }
        let wants_order = !self.j.group_list.is_empty() || !self.j.order.is_empty() && !windowing_steps;
        if has_tables && wants_order {
            if self.j.having_cond.is_some() && self.j.group_list.is_empty() && !self.j.streaming_aggregation {
                self.add_having_as_tmp_table_cond_if_table(curr)?;
            }
            if self.j.grouped {
                self.j.select_limit = HA_POS_ERROR;
            } else if !self.j.need_tmp_before_win {
                for i in self.j.const_tables + 1..primary {
                    let t = &self.j.tabs[self.j.best_ref[i]];
                    if t.condition.is_some() || t.keyuse.is_some() && t.first_inner.is_none() {
                        self.j.select_limit = HA_POS_ERROR;
                        break;
                    }
                }
            }
            let by_group = !self.j.group_list.is_empty();
            let list = match by_group {
                true => self.j.group_list.clone(),
                false => self.j.order.clone(),
            };
            let clause = match by_group || self.j.order_is_group {
                true => self.group_clause(),
                false => SortClause::OrderBy,
            };
            let from_index = match by_group {
                true => OrderedIndexUsage::GroupBy,
                false => OrderedIndexUsage::OrderBy,
            };
            let has_tab = curr < primary + self.j.tmp_tabs.len();
            if self.j.ordered_index_usage != from_index && !windowing_steps && has_tab {
                if self.j.need_tmp_before_win && !materialize_join && !exec_has_group {
                    self.set_explain_flag(clause, SortProperty::UsingTmptable);
                }
                self.add_sorting_to_table(curr, &list, clause);
                let limit = if has_group_by || primary > curr + 1 || self.j.calc_found_rows {
                    self.j.select_limit
                } else {
                    self.r.lex[self.expression].select_limit_cnt
                };
                if let Some(filesort) = &mut self.qep_tab(curr).filesort {
                    filesort.limit = limit;
                }
            }
        }
        if has_tables && windowing_steps {
            curr_fields = self.make_window_tables(curr, curr_fields)?;
        }
        if !self.j.slices.is_null(REF_SLICE_SAVED_BASE) {
            self.refresh_base_slice();
        } else if self.j.rollup {
            self.save_base_slice();
            self.refresh_base_slice();
            self.slices().current = usize::MAX.into();
        }
        self.j.current_fields = curr_fields;
        self.set_ref_item_slice(REF_SLICE_SAVED_BASE);
        self.j.grouped = has_group_by;
        Ok(())
    }

    /// Without a table to read there is none that could test the condition.
    fn add_having_as_tmp_table_cond_if_table(&mut self, idx: usize) -> Result<(), Reported> {
        match idx < self.j.primary_tables + self.j.tmp_tabs.len() {
            true => self.add_having_as_tmp_table_cond(idx),
            false => Ok(()),
        }
    }

    /// `JOIN::refresh_base_slice`: the items of the first phase, some of which were replaced since.
    fn refresh_base_slice(&mut self) {
        let fields = self.j.fields.clone();
        let mut items = fields.clone();
        for (i, &field) in fields.iter().enumerate() {
            items[self.compute_ria_idx(&fields, i)] = field;
        }
        self.slices().set_slice(REF_SLICE_SAVED_BASE, items);
    }

    /// `get_end_select_func`: the groups are made last, for the result itself.
    pub(crate) fn aggregates_at_end(&self) -> bool {
        self.j.streaming_aggregation && !self.j.tmp_table_param.precomputed_group_by
    }

    pub(crate) fn uses_filesort(&self) -> bool {
        self.j.tabs.iter().chain(&self.j.tmp_tabs).any(|t| t.filesort.is_some())
    }

    /// The part of `make_tmp_tables_info` about windows: each has a table for its rows, which the next one reads.
    fn make_window_tables(&mut self, mut curr: usize, mut fields: Vec<ItemId>) -> Result<Vec<ItemId>, Reported> {
        let primary = self.j.primary_tables;
        let has_tables_before = !self.j.tmp_tabs.is_empty();
        for (i, w) in self.r.lex[self.block].windows.clone().into_iter().enumerate() {
            if !has_tables_before && i == 0 && self.j.slices.is_null(REF_SLICE_SAVED_BASE) {
                self.save_base_slice();
            }
            self.j.tmp_table_param.window = Some(w);
            let hidden = fields.iter().filter(|&&f| self.r.items[f].base.hidden).count();
            self.j.tmp_table_param.hidden_field_count = hidden;
            let tab = self.create_intermediate_table(&fields, &[], false)?;
            let before = curr;
            curr = primary + tab;
            let slice = REF_SLICE_WIN_1 + i;
            self.change_to_use_tmp_fields(&fields, slice, true);
            fields = self.j.tmp_fields[slice].clone();
            self.j.tmp_tabs[tab].ref_item_slice = Some(slice);
            self.setup_tmptable_write_func(tab);
            self.unwrap_window_arguments(w);
            let sorting = self.r.lex.windows[w as usize].sorting_order.clone();
            if !sorting.is_empty() {
                let before = if i == 0 && !has_tables_before {
                    self.j.const_tables
                } else {
                    before
                };
                self.add_sorting_to_table(before, &sorting, SortClause::Windowing);
            }
            if self.r.lex.windows[w as usize].is_last {
                if !self.j.order.is_empty() && self.j.ordered_index_usage != OrderedIndexUsage::OrderBy {
                    let order = self.j.order.clone();
                    self.add_sorting_to_table(curr, &order, SortClause::OrderBy);
                }
                let has_keys = !self.r.tables[self.j.tmp_tabs[tab].table()].share.keys.is_empty();
                let buffers = self.r.lex[self.block].active_options & OPTION_BUFFER_RESULT != 0;
                self.j.window_short_circuit = self.j.tmp_tabs[tab].filesort.is_none()
                    && !has_keys
                    && (!buffers || self.j.need_tmp_before_win || i >= 1);
            }
            if let Some(having) = self.j.having_cond.take() {
                self.j.tmp_tabs[tab].having = Some(having);
            }
        }
        self.j.tmp_table_param.window = None;
        Ok(fields)
    }

    /// The rows of the rollup are made: a window function takes the column of its table in place of the wrapped expression.
    fn unwrap_window_arguments(&mut self, window: u32) {
        for function in self.r.lex.windows[window as usize].functions.clone() {
            for (i, arg) in self.r.items.children(function).into_iter().enumerate() {
                if !self.r.items.is_function_of_type(arg, Functype::RollupGroupItem) {
                    continue;
                }
                let inner = self.r.items.children(arg)[0];
                if let ItemKind::Ref(r) = &self.r.items[inner].kind {
                    let column = self.r.items.ref_item(r);
                    self.r.items.set_child(function, i, column);
                }
            }
        }
    }

    pub(crate) fn is_sum(&self, item: ItemId) -> bool {
        is_plain_sum(&self.r.items[item].kind)
    }
}
