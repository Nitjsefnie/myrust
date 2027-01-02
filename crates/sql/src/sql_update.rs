// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_update.cc, sql/parse_tree_nodes.cc (PT_update).

//! UPDATE of one table and of several.

use crate::sql_data_change::{
    CheckOption, CopyInfo, SingleTablePlan, check_constraints, check_sql_safe_update, compare_records, for_each_row,
    is_fixed_length, print_error, records_are_comparable, rows_at, view_check_option,
};
use crate::sql_delete::note_modified;
use crate::sql_foreign_key_constraint::{FkDmlType, check_all_child_fk_ref, check_all_parent_fk_ref};
use crate::sql_insert::{column_numbers, end_scans, fill_record, validate_gc_assignment};
use crate::sql_select::SqlCmdDml;
use crate::sql_trigger::{
    check_field_nulls, enable_fields_temporary_nullability, has_triggers, mark_fields, process_triggers,
};
use crate::statement_log::warn_of_unsafe;
use crate::thread_tables::{unique_table, update_non_unique_table_error};
use binlog::session_log::mark_row_image;
use dd::{EnumActionTiming, EnumEventType};
use errors::*;
use handler::*;
use item::{EvalContext, ItemId, ItemKind, Items, TableId, Walk};
use parser::{PtTableReference, PtUpdate, TableReferenceKind};
use protocol::Protocol;
use protocol::mysql_com::CLIENT_FOUND_ROWS;
use query::{
    BINLOG_STMT_UNSAFE_LIMIT, DataChange, Executor, JoinTab, JoinType, MarkColumns, ModType, ModificationPlan,
    ParseContext, ParsingContext, QueryResult, Resolver, field_for_view_update, is_key_used, may_meet_moved_rows,
    range_uses_columns,
};
use session::query_options::{OPTION_BUFFER_RESULT, SELECT_NO_JOIN_CACHE, SELECT_NO_UNLOCK};
use session::{CheckFields, Reported, Severity, Sqlcom, Thd};
use std::collections::HashSet;
use std::sync::Arc;

/// `lex->sql_command` of a tree.
pub fn sql_command(update: &PtUpdate) -> Sqlcom {
    let is_table = |table: &PtTableReference| {
        let kind = &table.kind;
        matches!(
            kind,
            TableReferenceKind::TableFactorTableIdent(_) | TableReferenceKind::DerivedTable(_)
        )
    };
    if matches!(&update.join_table_list[..], [table] if is_table(table)) {
        Sqlcom::Update
    } else {
        Sqlcom::UpdateMulti
    }
}

/// What the statement sets in one table.
struct TableUpdate {
    table: TableId,
    share: Arc<TableShare>,
    fixed_length: bool,
    info: CopyInfo,
    check_option: Option<CheckOption>,
}

/// `Sql_cmd_update`
struct SqlCmdUpdate {
    multitable: bool,
    columns: Vec<ItemId>,
    values: Vec<ItemId>,
    updates: Vec<TableUpdate>,
    /// Of several tables the one whose rows are changed while the others are read, chosen with the plan.
    immediate: Option<TableId>,
}

/// `PT_update::make_cmd`
pub fn make_cmd(r: &mut Resolver, tree: PtUpdate) -> Result<Box<dyn SqlCmdDml>, Reported> {
    r.lex.ignore = tree.ignore;
    let block = r.lex.current();
    let context = r.lex[block].context.expect("every block has one");
    let mut pc = ParseContext::new(block);
    if let Some(with) = tree.with_clause {
        r.contextualize_with(&pc, *with)?;
    }
    for table in tree.join_table_list {
        r.contextualize_table(&mut pc, table)?;
    }
    let first = r.lex[block].table_list.first().copied();
    r.lex[context].table_list = first;
    r.lex[context].first_name_resolution_table = first;
    r.lex[block].parsing_place = ParsingContext::UpdateValue;
    let columns = r.itemize_all(&mut pc, tree.update_list.columns)?;
    let values = r.itemize_all(&mut pc, tree.update_list.values)?;
    r.lex[block].parsing_place = ParsingContext::None;
    let multitable = r.lex[block].table_list.len() > 1;
    r.lex.sql_command = if multitable {
        Sqlcom::UpdateMulti
    } else {
        Sqlcom::Update
    };
    // `set_lock_for_tables`
    let lock_type = if tree.low_priority {
        ThrLockType::WriteLowPriority
    } else {
        ThrLockType::WriteDefault
    };
    for table in r.lex[block].table_list.clone() {
        if r.lex[table].is_base_table() {
            r.lex.set_lock_for_table(table, lock_type, ThrLockedRowAction::Default);
        }
    }
    let where_cond = r.itemize_clause(&mut pc, tree.opt_where_clause, ParsingContext::Where)?;
    r.lex[block].where_cond = where_cond;
    r.contextualize_order_and_limit(&mut pc, tree.opt_order_clause.map(|o| *o), None)?;
    if let Some(limit) = tree.opt_limit_clause {
        r.lex[block].select_limit = Some(r.itemize(&mut pc, limit)?);
        r.lex.binlog_stmt_flags |= BINLOG_STMT_UNSAFE_LIMIT;
    }
    r.contextualize_hints(block, tree.opt_hints)?;
    Ok(Box::new(SqlCmdUpdate {
        multitable,
        columns,
        values,
        updates: Vec::new(),
        immediate: None,
    }))
}

impl SqlCmdUpdate {
    /// The columns and values by table, in the order in which the statement names the tables first.
    fn split_by_table(&mut self, r: &mut Resolver) {
        let of = |r: &Resolver, c: ItemId| field_for_view_update(r.items, c).expect("it was checked").0;
        for t in r.lex[r.lex.current()].leaf_tables.clone() {
            let own = (0..self.columns.len()).filter(|&i| of(r, self.columns[i]) == t);
            let own: Vec<usize> = own.collect();
            if own.is_empty() {
                continue;
            }
            let columns: Vec<ItemId> = own.iter().map(|&i| self.columns[i]).collect();
            let values = own.iter().map(|&i| self.values[i]).collect();
            let share = r.tables[t].share.clone();
            self.updates.push(TableUpdate {
                table: t,
                fixed_length: is_fixed_length(&share),
                share,
                info: CopyInfo::update(column_numbers(r.items, &columns), values),
                check_option: CheckOption::of(r, r.lex.top_table(t)),
            });
        }
    }

    /// Which columns the engine has to read and to write.
    fn mark_columns(&mut self, r: &mut Resolver) {
        for update in &mut self.updates {
            let merge_keys = r.lex[update.table].merge_keys;
            r.lex[update.table].covering_keys = 0;
            let table = &mut r.tables[update.table];
            update.info.add_function_default_columns(table);
            if self.multitable || update.info.has_function_defaults() {
                // Whether the row changes has to be known before it is written.
                let Table {
                    read_set, write_set, ..
                } = table;
                read_set.union(write_set);
            }
            mark_fields(table, EnumEventType::Update);
            // Of several tables the plan is chosen before.
            if !self.multitable {
                table.mark_columns_needed_for_update(false, merge_keys);
                table.prepare_for_position();
            }
        }
    }
}

/// `unsafe_key_update`: a table that is read twice cannot have its clustered key changed.
fn unsafe_key_update(r: &mut Resolver, updated: &[TableId]) -> Result<(), Reported> {
    for (i, &one) in updated.iter().enumerate() {
        let table = &r.tables[one];
        if !table.file.primary_key_is_clustered() || !table.share.has_primary_key() {
            continue;
        }
        let key = &table.share.keys[table.share.primary_key as usize];
        for &two in &updated[i + 1..] {
            let other = &r.tables[two];
            let changes = |t: &Table| {
                key.user_parts()
                    .iter()
                    .any(|p| t.write_set.is_set(p.field_index.into()))
            };
            if Arc::ptr_eq(&table.share, &other.share) && (changes(table) || changes(other)) {
                let alias = |t: TableId| r.lex[r.lex.top_table(t)].alias.clone();
                let (one, two) = (alias(one), alias(two));
                let args = [(&one[..]).into(), (&two[..]).into()];
                return Err(r.thd.my_error(ER_MULTI_UPDATE_KEY_CONFLICT, &args));
            }
        }
    }
    Ok(())
}

impl SqlCmdDml for SqlCmdUpdate {
    /// `Sql_cmd_update::prepare_inner`
    fn prepare_inner(&mut self, r: &mut Resolver) -> Result<(), Reported> {
        let block = r.lex.current();
        let nest = r.lex[block].table_nest.clone();
        r.propagate_nullability(&nest, false);
        r.setup_tables(block, false)?;
        r.lex.mark_used_columns = MarkColumns::Read;
        r.lex.want_privilege = session::auth_acls::SELECT_ACL;
        let is_single_table_syntax = !self.multitable;
        if is_single_table_syntax {
            let table = r.lex[block].table_list[0];
            if !r.lex[table].updatable {
                let alias = r.lex[table].alias.clone();
                let args = [(&alias[..]).into(), "UPDATE".into()];
                return Err(r.thd.my_error(ER_NON_UPDATABLE_TABLE, &args));
            }
        }
        // A view may be several tables.
        self.multitable |= r.lex[block].leaf_tables.len() >= 2 || r.should_switch_to_multi_table_if_subqueries(block);
        if r.lex[block].leaf_tables.len() >= 2 {
            let context = r.lex[block].context.expect("every block has one");
            r.setup_natural_join_row_types(&nest, context)?;
        }
        let session = r.thd.variables.option_bits;
        if self.multitable {
            let added = SELECT_NO_JOIN_CACHE | SELECT_NO_UNLOCK;
            r.lex[block].make_active_options(session, added, OPTION_BUFFER_RESULT);
            r.lex[block].sj_candidates = Some(Vec::new());
        } else {
            r.lex[block].make_active_options(session, SELECT_NO_JOIN_CACHE, 0);
        }
        r.lex.needs_row_ids = true;
        r.lex.allow_sum_func = 0;
        r.setup_conds(block)?;
        r.setup_base_ref_items(block);
        r.setup_columns(&mut self.columns, false)?;
        let leaves = r.lex[block].leaf_tables.clone();
        for &t in &leaves {
            let is_updated = |&c: &ItemId| field_for_view_update(r.items, c).is_some_and(|(of, _)| of == t);
            let updated = self.columns.iter().any(is_updated);
            (r.lex[t].updated, r.lex[t].updating) = (updated, updated);
        }
        r.setup_values(&self.columns, &mut self.values)?;
        r.resolve_limits(block)?;
        for &t in &leaves {
            if !r.lex[t].updated {
                if r.lex[t].is_base_table() {
                    r.lex[t].lock_type = ThrLockType::ReadDefault;
                }
                continue;
            }
            if r.tables[t].file.table_flags(r.thd) & HA_UPDATE_NOT_SUPPORTED != 0 {
                let name = r.lex[t].table_name.clone();
                return Err(r.thd.my_error(ER_ILLEGAL_HA, &[(&name[..]).into()]));
            }
            validate_gc_assignment(r, t, &self.columns, &self.values)?;
        }
        let updated: Vec<TableId> = leaves.iter().copied().filter(|&t| r.lex[t].updated).collect();
        // A view of several tables lets one of them be changed.
        let map = updated.iter().fold(0, |map, &t| map | r.lex[t].map);
        for view in r.lex[block].table_list.clone() {
            if r.lex[view].is_merged() && !r.single_table_below(view, map, &mut None) {
                let (db, name) = (r.lex[view].db.clone(), r.lex[view].table_name.clone());
                let args = [(&db[..]).into(), (&name[..]).into()];
                return Err(r.thd.my_error(ER_VIEW_MULTIUPDATE, &args));
            }
        }
        unsafe_key_update(r, &updated)?;
        for &t in &updated {
            let view = r.lex.top_table(t);
            if view == t {
                continue;
            }
            if r.lex[view].is_view {
                r.prepare_check_option(view, false)?;
            }
            if r.lex[block].has_limit() && !r.has_key_in_view(view, t) {
                let alias = r.lex[view].alias.clone();
                if r.thd.variables.updatable_views_with_limit == 0 {
                    let args = [(&alias[..]).into(), "UPDATE".into()];
                    return Err(r.thd.my_error(ER_NON_UPDATABLE_TABLE, &args));
                }
                r.thd.push_warning(Severity::Note, ER_WARN_VIEW_WITHOUT_KEY, &[]);
            }
        }
        prepare_partial_update(r, &self.columns, &self.values);
        r.lex[block].exclude_from_table_unique_test = true;
        let all = r.lex.query_tables.clone();
        for &t in &updated {
            if unique_table(r, t, &all, false).is_some() {
                return Err(update_non_unique_table_error(r, leaves[0]));
            }
        }
        r.lex[block].exclude_from_table_unique_test = false;
        if !is_single_table_syntax {
            let clause = match () {
                () if r.lex[block].is_ordered() => Some("ORDER BY"),
                () if r.lex[block].has_limit() => Some("LIMIT"),
                () => None,
            };
            if let Some(clause) = clause {
                return Err(r.thd.my_error(ER_WRONG_USAGE, &["UPDATE".into(), clause.into()]));
            }
        }
        if r.lex[block].is_ordered() {
            r.setup_order(block)?;
        }
        r.setup_ftfuncs(block)?;
        self.split_by_table(r);
        if r.lex[block].sj_candidates.take().is_some() {
            r.flatten_subqueries(block)?;
        }
        r.apply_local_transforms(block)?;
        self.mark_columns(r);
        let unit = r.lex.unit.expect("the statement has a query");
        r.lex[unit].prepared = true;
        Ok(())
    }

    fn plan(&mut self, r: &mut Resolver) -> Result<Option<ModificationPlan>, Reported> {
        r.lex.data_change = Some(Box::new(DataChange {
            update_field_list: self.columns.clone(),
            update_value_list: self.values.clone(),
            ..Default::default()
        }));
        if self.multitable {
            let unit = r.lex.unit.expect("the statement has a query");
            r.optimize_expression(unit)?;
            self.immediate = self.immediate_table(r);
            for update in &self.updates {
                let table = &mut r.tables[update.table];
                table.mark_columns_needed_for_update(false, r.lex[update.table].merge_keys);
                table.prepare_for_position();
                mark_row_image(r.thd, table);
            }
            return Ok(None);
        }
        let plan = r.plan_modification(self.updates[0].table, ModType::Update, false)?;
        Ok(Some(plan))
    }

    fn changed_tables(&self, _: &Resolver) -> Option<Vec<(TableId, bool)>> {
        let tables = self.updates.iter();
        let tables = tables.map(|u| (u.table, Some(u.table) == self.immediate));
        Some(tables.collect())
    }

    fn execute_inner(&mut self, r: &mut Resolver, protocol: &mut Protocol) -> Result<(), Reported> {
        // shortcut: the bit of a single table; those of a multi-table UPDATE are its tables' numbers, for a replica's filters.
        r.thd.table_map_for_update = 1;
        let plan = self.plan(r)?;
        if plan.is_none() {
            check_sql_safe_update(r)?;
        }
        for update in &self.updates {
            if r.lex.ignore {
                let _ = r.tables[update.table].file.extra(HaExtra::IgnoreDupKey);
            }
        }
        r.thd.num_truncated_fields = 0;
        let mut counts = Counts::default();
        let done = match plan {
            None => self.update_tables(r, &mut counts),
            Some(plan) => self.update_single_table(r, &plan, &mut counts),
        };
        let thd = &mut *r.thd;
        thd.check_for_truncated_fields = CheckFields::Ignore;
        done?;
        thd.current_found_rows = counts.found;
        warn_of_unsafe(thd);
        let warnings = thd.da().current_statement_cond_count;
        let text = text_in(ER_UPDATE_INFO, thd.message_language);
        let text = format(text, &[counts.found.into(), counts.updated.into(), warnings.into()]);
        let id = if thd.arg_of_last_insert_id_function {
            thd.first_successful_insert_id_in_prev_stmt
        } else {
            0
        };
        let counts_found = protocol.has_client_capability(CLIENT_FOUND_ROWS);
        thd.my_ok(if counts_found { counts.found } else { counts.updated }, id, &text);
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Counts {
    found: u64,
    updated: u64,
}

/// `prepare_partial_update`: a JSON column whose new value is made out of the old one is changed where it lies, if its engine can do that and all
/// of its assignments are of that kind.
fn prepare_partial_update(r: &mut Resolver, columns: &[ItemId], values: &[ItemId]) {
    let place = |items: &Items, column: ItemId| match &items[items.real_item(column)].kind {
        ItemKind::Field(f) => f.table.map(|t| (t, f.field_index)),
        _ => None,
    };
    let assignments: Vec<_> = columns.iter().map(|&c| place(r.items, c)).zip(values).collect();
    for &(at, &value) in &assignments {
        let Some((table, field)) = at else {
            continue;
        };
        if r.tables[table].file.table_flags(r.thd) & HA_BLOB_PARTIAL_UPDATE == 0 {
            continue;
        }
        let mut own = assignments.iter().filter(|a| a.0 == at);
        if own.all(|a| r.items.supports_partial_update(*a.1, table, field)) {
            r.items.mark_for_partial_update(value);
        }
    }
}

impl TableUpdate {
    /// Changes the row that was read: `record[1]` keeps it, `record[0]` gets the new values.
    fn update_row(&self, cx: &mut EvalContext, counts: &mut Counts) -> Result<(), Reported> {
        cx.tables[self.table].store_record();
        counts.found += 1;
        self.write_row(cx, &self.info.update_values, counts)
    }

    /// `fill_record_n_invoke_before_triggers`. Returns whether the row is another now.
    fn fill_and_invoke(&self, cx: &mut EvalContext, values: &[ItemId]) -> Result<bool, Reported> {
        let columns = &self.info.changed_columns;
        fill_record(cx, self.table, &self.share, columns, values, false)?;
        let is_changed = |cx: &EvalContext| {
            let table = &cx.tables[self.table];
            !records_are_comparable(table) || compare_records(table, self.fixed_length)
        };
        let changed = is_changed(cx);
        if changed {
            self.info.set_function_defaults(cx, self.table)?;
        }
        let event = EnumEventType::Update;
        if !has_triggers(&self.share, event) {
            return Ok(changed);
        }
        let table = &mut cx.tables[self.table];
        process_triggers(cx.thd, table, event, EnumActionTiming::Before, true)?;
        Ok(is_changed(cx))
    }

    /// Writes the new values, if they are others.
    fn write_row(&self, cx: &mut EvalContext, values: &[ItemId], counts: &mut Counts) -> Result<(), Reported> {
        let event = EnumEventType::Update;
        let has_triggers = has_triggers(&self.share, event);
        if has_triggers {
            enable_fields_temporary_nullability(&mut cx.tables[self.table]);
        }
        let changed = self.fill_and_invoke(cx, values);
        if has_triggers {
            check_field_nulls(cx.thd, &mut cx.tables[self.table], false)?;
        }
        let changed = changed?;
        if changed && !self.write_changed_row(cx, counts)? {
            return Ok(());
        }
        // They run for a row that stayed as it was, too.
        process_triggers(cx.thd, &mut cx.tables[self.table], event, EnumActionTiming::After, true)
    }

    /// `false`: a constraint or a key keeps the row from being written, and IGNORE goes on.
    fn write_changed_row(&self, cx: &mut EvalContext, counts: &mut Counts) -> Result<bool, Reported> {
        if !view_check_option(cx, self.check_option.as_ref())? {
            return Ok(false);
        }
        let table = &mut cx.tables[self.table];
        if !check_constraints(cx.thd, table, true)? {
            return Ok(false);
        }
        let update = FkDmlType::Update;
        let kept = check_all_child_fk_ref(cx.thd, table, update);
        if kept
            .and_then(|()| check_all_parent_fk_ref(cx.thd, table, update))
            .is_err()
        {
            cx.thd.check_error()?;
            return Ok(false);
        }
        match table.ha_update_row(cx.thd) {
            Ok(()) => counts.updated += 1,
            Err(HaError::RECORD_IS_THE_SAME) => {}
            Err(error) => {
                print_error(cx.thd, table, Err(error))?;
                cx.thd.check_error()?;
                return Ok(false);
            }
        }
        cx.thd.check_error()?;
        Ok(true)
    }
}

/// The columns of `table` that conditions name.
fn columns_in(items: &Items, conditions: &[ItemId], table: TableId, columns: &mut Bitmap) {
    for &condition in conditions {
        items.walk(condition, Walk::Postfix, &mut |items, id| {
            if let ItemKind::Field(f) = &items[id].kind
                && f.table == Some(table)
            {
                columns.set(f.field_index.into());
            }
            false
        });
    }
}

impl SqlCmdUpdate {
    /// `update_single_table`
    fn update_single_table(
        &self,
        r: &mut Resolver,
        plan: &ModificationPlan,
        counts: &mut Counts,
    ) -> Result<(), Reported> {
        let update = &self.updates[0];
        let buffered = plan.buffered;
        let plan = SingleTablePlan::from(plan);
        r.thd.check_for_truncated_fields = CheckFields::Warn;
        mark_row_image(r.thd, &mut r.tables[update.table]);
        r.tables[update.table].file.try_semi_consistent_read(!plan.is_sorted);
        let done = for_each_row(r, update.table, &plan, buffered, &mut |cx| {
            update.update_row(cx, counts)
        });
        r.tables[update.table].file.try_semi_consistent_read(false);
        note_modified(r.thd, &r.tables[update.table], counts.updated);
        done
    }

    /// `GetImmediateUpdateTable`, `safe_update_on_fly`: the first table of the plan, if its rows can be changed while the others are read.
    fn immediate_table(&self, r: &Resolver) -> Option<TableId> {
        let block = r.lex.current();
        let join = r.lex[block].join.as_ref()?;
        if join.zero_result_cause.is_some() {
            return None;
        }
        let tabs: Vec<&JoinTab> = join.best_ref.iter().map(|&tab| &join.tabs[tab]).collect();
        let first = *tabs.first()?;
        let id = first.table?;
        if !r.lex[id].updated || unique_table(r, id, &r.lex.query_tables, false).is_some() {
            return None;
        }
        let table = &r.tables[id];
        if may_meet_moved_rows(table) {
            return None;
        }
        // `CollectColumnsReferencedInJoinConditions`
        let mut columns = Bitmap::new(table.share.fields.len() as u32);
        for (i, tab) in tabs.iter().enumerate().skip(1) {
            // The key of the second table is made before the first one's row changes.
            let mut conditions = if i > 1 { tab.lookup.items.clone() } else { Vec::new() };
            conditions.extend(tab.condition);
            columns_in(r.items, &conditions, id, &mut columns);
        }
        if columns.overlaps(&table.write_set) {
            return None;
        }
        let is_safe = match first.join_type {
            JoinType::System | JoinType::Const | JoinType::EqRef => true,
            JoinType::Ref | JoinType::RefOrNull => {
                !is_key_used(table, first.lookup.key.expect("it has a key"), &table.write_set)
            }
            JoinType::IndexScan | JoinType::Ft => false,
            _ if (first.range_scan.as_ref())
                .is_some_and(|range| range_uses_columns(table, range, &table.write_set)) =>
            {
                false
            }
            _ => {
                let clustered = table.state.cached_table_flags & HA_PRIMARY_KEY_IN_READ_INDEX != 0;
                !(clustered && table.share.has_primary_key())
                    || !is_key_used(table, table.share.primary_key, &table.write_set)
            }
        };
        is_safe.then_some(id)
    }

    /// `Sql_cmd_dml::execute_inner` with a `Query_result_update`.
    fn update_tables(&self, r: &mut Resolver, counts: &mut Counts) -> Result<(), Reported> {
        let immediate = self.immediate;
        let block = r.lex.current();
        let context = r.lex[block].context.expect("every block has one");
        let mut delayed = Vec::new();
        for update in self.updates.iter().filter(|u| Some(u.table) != immediate) {
            // Its columns are those that are set, so that a value is converted, and warned of, once.
            let share = update.share.clone();
            let columns = &update.info.changed_columns;
            let mut items = Vec::new();
            for &c in columns {
                let item = r.new_field_item(context, update.table, c);
                r.items[item].base.nullable = share.fields[c as usize].is_nullable();
                items.push(item);
            }
            let values = r.new_result_table(&items)?;
            let columns = (0..items.len() as u16).map(|i| r.new_field_item(context, values, i));
            let columns = columns.collect();
            delayed.push(Delayed {
                update,
                values,
                columns,
                seen: HashSet::new(),
                positions: Vec::new(),
                rows: Vec::new(),
            });
        }
        let place = self.updates.iter().position(|u| Some(u.table) == immediate);
        let mut rows = UpdateRows {
            before_immediate: place.unwrap_or(0),
            immediate: self.updates.iter().find(|u| Some(u.table) == immediate),
            delayed,
            counts,
        };
        r.thd.check_for_truncated_fields = CheckFields::Warn;
        let executor = Executor::new(r.lex);
        let mut done = executor.execute(r.thd, r.items, r.tables, &mut rows);
        let cx = &mut EvalContext {
            thd: r.thd,
            items: r.items,
            tables: r.tables,
            services: &executor,
        };
        if let Some(update) = rows.immediate {
            note_modified(cx.thd, &cx.tables[update.table], rows.counts.updated);
        }
        let failed_before = done.is_err();
        if done.is_ok() || cx.thd.cannot_safely_rollback_stmt && rows.counts.updated > 0 {
            // `DoDelayedUpdates`
            for delayed in &rows.delayed {
                let updated = delayed.run(cx, rows.counts);
                done = done.and(updated);
                if done.is_err() {
                    break;
                }
            }
            end_scans(cx.tables);
            if done.is_err() && !failed_before {
                let text = b"An error occurred in multi-table update";
                return Err(cx.thd.my_message(ER_UNKNOWN_ERROR, text.to_vec()));
            }
        }
        done
    }
}

/// A table whose rows are changed after the query has run: where they stand, and the values.
struct Delayed<'a> {
    update: &'a TableUpdate,
    /// The temporary table with a column for each that is set, and items that read them.
    values: TableId,
    columns: Vec<ItemId>,
    seen: HashSet<Vec<u8>>,
    positions: Vec<Vec<u8>>,
    rows: Vec<Record>,
}

impl Delayed<'_> {
    fn store(&mut self, cx: &mut EvalContext, counts: &mut Counts) -> Result<(), Reported> {
        if cx.tables[self.update.table].null_row {
            return Ok(());
        }
        let share = cx.tables[self.values].share.clone();
        let all: Vec<u16> = (0..share.fields.len() as u16).collect();
        let table = &mut cx.tables[self.update.table];
        table.position();
        let position = table.position.clone();
        fill_record(cx, self.values, &share, &all, &self.update.info.update_values, false)?;
        if self.seen.insert(position.clone()) {
            self.positions.push(position);
            self.rows.push(cx.tables[self.values].record[0].clone());
            counts.found += 1;
        }
        Ok(())
    }

    fn run(&self, cx: &mut EvalContext, counts: &mut Counts) -> Result<(), Reported> {
        let update = self.update;
        let before = counts.updated;
        let done = rows_at(cx, update.table, &self.positions, &mut |cx, i| {
            cx.tables[self.values].record[0].copy_from(&self.rows[i]);
            cx.tables[update.table].store_record();
            update.write_row(cx, &self.columns, counts)
        });
        note_modified(cx.thd, &cx.tables[update.table], counts.updated - before);
        done
    }
}

/// `UpdateRowsIterator`
struct UpdateRows<'a> {
    immediate: Option<&'a TableUpdate>,
    delayed: Vec<Delayed<'a>>,
    /// How many of these come before that one.
    before_immediate: usize,
    counts: &'a mut Counts,
}

impl QueryResult for UpdateRows<'_> {
    fn send_result_set_metadata(&mut self, _: &mut Thd, _: &Items, _: &[ItemId], _: u32) -> Result<(), Reported> {
        Ok(())
    }
    /// `DoImmediateUpdatesAndBufferRowIds`
    fn send_data(&mut self, cx: &mut EvalContext, _: &[ItemId]) -> Result<(), Reported> {
        // In the order of the tables, since a later one reads what is set at once.
        for delayed in &mut self.delayed[..self.before_immediate] {
            delayed.store(cx, self.counts)?;
        }
        if let Some(update) = self.immediate {
            let table = &mut cx.tables[update.table];
            if !table.null_row && table.status & STATUS_UPDATED == 0 {
                table.status |= STATUS_UPDATED;
                update.update_row(cx, self.counts)?;
            }
        }
        for delayed in &mut self.delayed[self.before_immediate..] {
            delayed.store(cx, self.counts)?;
        }
        Ok(())
    }
    fn send_eof(&mut self, _: &mut Thd) -> Result<(), Reported> {
        Ok(())
    }
}
