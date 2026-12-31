// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_insert.cc, sql/sql_base.cc (fill_record and kin), sql/parse_tree_nodes.cc (PT_insert).

//! INSERT and REPLACE.

use crate::sql_data_change::{
    CopyInfo, Duplicates, OperationType, compare_records, is_fixed_length, print_error, records_are_comparable,
    update_generated_write_fields,
};
use crate::sql_select::SqlCmdDml;
use crate::thread_tables::{unique_table, update_non_unique_table_error};
use errors::*;
use handler::*;
use item::{EvalContext, ItemId, ItemKind, OpenTables, Place, TableId};
use parser::{InsertSource, LockOption, PtInsert, PtInsertValuesList, QueryExpressionBody, QueryExpressionBodyKind};
use protocol::Protocol;
use protocol::mysql_com::CLIENT_FOUND_ROWS;
use query::{ColumnPos, ContextId, Executor, NewTable, ParseContext, ParsingContext, Resolver, field_for_view_update};
use session::query_options::OPTION_WARNINGS;
use session::{CheckFields, Reported, Severity, Sqlcom, Thd};
use std::cell::Cell;
use std::sync::Arc;

/// `lex->sql_command` of a tree.
pub fn sql_command(insert: &PtInsert) -> Sqlcom {
    let has_query_block = matches!(&insert.source, InsertSource::QueryExpression(q) if !q.is_table_value_constructor());
    match (insert.is_replace, has_query_block) {
        (false, false) => Sqlcom::Insert,
        (false, true) => Sqlcom::InsertSelect,
        (true, false) => Sqlcom::Replace,
        (true, true) => Sqlcom::ReplaceSelect,
    }
}

/// `thr_lock_type` of an option.
pub fn lock_type(option: LockOption) -> ThrLockType {
    match option {
        LockOption::Read => ThrLockType::Read,
        LockOption::ReadNoInsert => ThrLockType::ReadNoInsert,
        LockOption::WriteConcurrentDefault => ThrLockType::WriteConcurrentDefault,
        LockOption::WriteDefault => ThrLockType::WriteDefault,
        LockOption::WriteLowPriority => ThrLockType::WriteLowPriority,
        LockOption::Write => ThrLockType::Write,
    }
}

/// `Sql_cmd_insert_base`
struct SqlCmdInsert {
    duplicates: Duplicates,
    /// `lex->insert_table`
    table: TableId,
    insert_field_list: Vec<ItemId>,
    /// `insert_many_values`; `None`: the rows come from a query.
    insert_many_values: Option<Vec<Vec<ItemId>>>,
    update_field_list: Vec<ItemId>,
    update_value_list: Vec<ItemId>,
    /// How many columns the statement names, and how many values a row has.
    column_count: usize,
    value_count: usize,
}

/// `get_row_value_list`: the rows of `INSERT ... VALUES ROW(...)`.
fn row_value_list(query: QueryExpressionBody) -> Option<PtInsertValuesList> {
    match query.into_inner().kind {
        QueryExpressionBodyKind::TableValueConstructor(rows) => Some(rows),
        QueryExpressionBodyKind::QueryExpression(expression) => row_value_list(expression.body),
        QueryExpressionBodyKind::Locking { query_expression, .. } => row_value_list(query_expression),
        _ => None,
    }
}

/// `PT_insert::make_cmd`
pub fn make_cmd(r: &mut Resolver, tree: PtInsert) -> Result<Box<dyn SqlCmdDml>, Reported> {
    r.lex.sql_command = sql_command(&tree);
    let mut duplicates = Duplicates::Error;
    if tree.is_replace {
        duplicates = Duplicates::Replace;
    } else {
        r.lex.ignore = tree.ignore;
    }
    let block = r.lex.current();
    let mut pc = ParseContext::new(block);
    let table = r.add_table_to_list(
        block,
        NewTable {
            name: Some(tree.table_ident),
            lock_type: r.lex.yacc_lock_type,
            mdl_type: r.lex.yacc_mdl_type,
            updating: true,
            ..Default::default()
        },
    )?;
    if tree.opt_use_partition.is_some() {
        return Err(r.not_supported("PARTITION (...)"));
    }
    r.lex
        .set_lock_for_table(table, lock_type(tree.lock_option), ThrLockedRowAction::Default);
    let insert_field_list = r.itemize_all(&mut pc, tree.column_list)?;
    let rows = match tree.source {
        InsertSource::Values(rows) => rows,
        InsertSource::QueryExpression(query) => match row_value_list(query) {
            Some(rows) => rows,
            None => return Err(r.not_supported("INSERT ... SELECT")),
        },
    };
    r.lex[block].parsing_place = ParsingContext::InsertValues;
    let insert_many_values = Some(r.contextualize_values(&mut pc, rows)?);
    r.lex[block].parsing_place = ParsingContext::None;
    if tree.opt_values_table_alias.is_some() || tree.opt_on_duplicate.is_some() {
        return Err(r.not_supported("ON DUPLICATE KEY UPDATE"));
    }
    Ok(Box::new(SqlCmdInsert {
        duplicates,
        table,
        insert_field_list,
        insert_many_values,
        update_field_list: Vec::new(),
        update_value_list: Vec::new(),
        column_count: 0,
        value_count: 0,
    }))
}

/// The names in the statement mean columns of `table` only, until `restore` (`Name_resolution_context_state`).
struct ContextState {
    context: ContextId,
    table: TableId,
    first: Option<TableId>,
    last: Option<TableId>,
    table_list: Option<TableId>,
    next: Option<TableId>,
    resolve_in_select_list: bool,
}

impl ContextState {
    fn save(r: &Resolver, context: ContextId, table: TableId) -> ContextState {
        let c = &r.lex[context];
        ContextState {
            context,
            table,
            first: c.first_name_resolution_table,
            last: c.last_name_resolution_table,
            table_list: c.table_list,
            next: r.lex[table].next_name_resolution_table,
            resolve_in_select_list: c.resolve_in_select_list,
        }
    }

    fn restore(&self, r: &mut Resolver) {
        r.lex[self.table].next_name_resolution_table = self.next;
        let c = &mut r.lex[self.context];
        c.first_name_resolution_table = self.first;
        c.last_name_resolution_table = self.last;
        c.table_list = self.table_list;
        c.resolve_in_select_list = self.resolve_in_select_list;
    }
}

/// The numbers of the columns that are written.
fn column_numbers(r: &Resolver, columns: &[ItemId]) -> Vec<u16> {
    let number = |&c: &ItemId| field_for_view_update(r.items, c).expect("it was checked").1;
    columns.iter().map(number).collect()
}

/// `validate_gc_assignment`: a generated column takes `DEFAULT` only.
pub fn validate_gc_assignment(
    r: &mut Resolver,
    table: TableId,
    fields: &[ItemId],
    values: &[ItemId],
) -> Result<(), Reported> {
    let share = r.tables[table].share.clone();
    if share.vfields == 0 && share.gen_def_field_count == 0 {
        return Ok(());
    }
    for (&column, &value) in fields.iter().zip(values) {
        let Some((of, index)) = field_for_view_update(r.items, column) else {
            continue;
        };
        let field = &share.fields[index as usize];
        if of != table || field.is_hidden_by_system() {
            continue;
        }
        let is_default = matches!(r.items[value].kind, ItemKind::DefaultValue(_));
        if let (Some(default), true) = (&field.default_val_expr, is_default) {
            r.tables[table].read_set.union(&default.base_columns);
        }
        if r.tables[table].write_set.is_set(index.into()) && field.is_gcol() && !is_default {
            let args = [(&field.field_name).into(), (&share.table_name).into()];
            return Err(r.thd.my_error(ER_NON_DEFAULT_VALUE_FOR_GENERATED_COLUMN, &args));
        }
    }
    Ok(())
}

impl SqlCmdInsert {
    /// `check_insert_fields`: the columns that the statement names, or all.
    fn check_insert_fields(&mut self, r: &mut Resolver) -> Result<(), Reported> {
        let table = self.table;
        r.lex.insert_table_leaf = Some(table);
        if self.insert_field_list.is_empty() {
            for i in 0..r.tables[table].share.fields.len() as u16 {
                if !r.tables[table].share.fields[i as usize].is_hidden() {
                    let column = r.create_column_item(ColumnPos::Table(table, i));
                    self.insert_field_list.push(column);
                }
            }
        } else {
            let block = r.lex.current();
            let context = r.lex[block].context.expect("every block has one");
            let state = ContextState::save(r, context, table);
            r.lex.resolve_in_table_list_only(context, Some(table));
            r.setup_columns(&mut self.insert_field_list, true)?;
            state.restore(r);
            let fields = &self.insert_field_list;
            if (r.tables[table].write_set.count() as usize) < fields.len() {
                for (i, &one) in fields.iter().enumerate() {
                    if fields[i + 1..].iter().any(|&other| r.items.eq(one, other)) {
                        let name = r.items[one].base.item_name.as_bytes().to_vec();
                        return Err(r.thd.my_error(ER_FIELD_SPECIFIED_TWICE, &[(&name).into()]));
                    }
                }
            }
        }
        if r.tables[table].share.vfields > 0 {
            r.tables[table].mark_generated_columns(false);
        }
        Ok(())
    }

    /// The part of `prepare_inner` about the rows in the statement.
    fn prepare_values(&mut self, r: &mut Resolver) -> Result<(), Reported> {
        let field_count = self.insert_field_list.len();
        let mut rows = self.insert_many_values.take().expect("the caller looked");
        for (i, values) in rows.iter_mut().enumerate() {
            let number = i as u64 + 1;
            let is_default_row = values.is_empty() && self.column_count == 0;
            if values.len() != field_count && !is_default_row || i > 0 && self.value_count != values.len() {
                return Err(r.thd.my_error(ER_WRONG_VALUE_COUNT_ON_ROW, &[number.into()]));
            }
            self.value_count = values.len();
            if self.value_count == 0 {
                self.insert_field_list.clear();
            }
            r.setup_values(&self.insert_field_list, values)?;
            validate_gc_assignment(r, self.table, &self.insert_field_list, values)?;
        }
        self.insert_many_values = Some(rows);
        Ok(())
    }

    /// `get_default_columns`: what the defaults of columns without a value read.
    fn get_default_columns(&self, r: &mut Resolver) {
        let table = &mut r.tables[self.table];
        let share = table.share.clone();
        for field in &share.fields {
            if let Some(default) = &field.default_val_expr
                && !table.write_set.is_set(field.field_index.into())
            {
                table.read_set.union(&default.base_columns);
            }
        }
    }
}

impl SqlCmdDml for SqlCmdInsert {
    /// `Sql_cmd_insert_base::prepare_inner`
    fn prepare_inner(&mut self, r: &mut Resolver) -> Result<(), Reported> {
        self.column_count = self.insert_field_list.len();
        let table = self.table;
        let block = r.lex.current();
        let context = r.lex[block].context.expect("every block has one");
        let state = ContextState::save(r, context, table);
        r.lex.insert_table = Some(table);
        r.lex.in_update_value_clause = false;
        r.lex[table].next_name_resolution_table = None;
        r.setup_tables_of(block, &[table])?;
        self.check_insert_fields(r)?;
        r.lex[table].inserted = true;
        r.lex[table].deleted = self.duplicates == Duplicates::Replace;
        r.lex[table].updated = self.duplicates == Duplicates::Update;
        self.prepare_values(r)?;
        if self.column_count == 0 && self.value_count > 0 {
            r.tables[table].write_set.set_all();
        }
        self.get_default_columns(r);
        let others = r.lex.query_tables.clone();
        if unique_table(r, table, &others, true).is_some() {
            return Err(update_non_unique_table_error(r, table));
        }
        r.apply_local_transforms(block)?;
        state.restore(r);
        let unit = r.lex.unit.expect("the statement has a query");
        r.lex[unit].prepared = true;
        Ok(())
    }

    /// `Sql_cmd_insert_values::execute_inner`
    fn execute_inner(&mut self, r: &mut Resolver, protocol: &mut Protocol) -> Result<(), Reported> {
        let block = r.lex.current();
        for inner in r.lex[block].inner_query_expressions.clone() {
            r.optimize_expression(inner)?;
        }
        let rows = self.insert_many_values.as_ref().expect("the rows are in the statement");
        let manage_defaults = self.column_count > 0 || self.value_count == 0;
        let mut target = InsertTarget {
            id: self.table,
            share: r.tables[self.table].share.clone(),
            fixed_length: is_fixed_length(&r.tables[self.table].share),
            info: CopyInfo::insert(
                column_numbers(r, &self.insert_field_list),
                manage_defaults,
                self.duplicates,
            ),
            update: CopyInfo::update(
                column_numbers(r, &self.update_field_list),
                self.update_value_list.clone(),
            ),
        };
        let table = &mut r.tables[self.table];
        if self.duplicates != Duplicates::Error {
            table.prepare_for_position();
        }
        target.start(table, r.lex.ignore, rows.len() as u64);
        let thd = &mut *r.thd;
        thd.check_for_truncated_fields = if rows.len() == 1 && !r.lex.ignore {
            CheckFields::ErrorForNull
        } else {
            CheckFields::Warn
        };
        thd.num_truncated_fields = 0;
        let executor = Executor::new(r.lex);
        let cx = &mut EvalContext {
            thd,
            items: r.items,
            tables: r.tables,
            services: &executor,
        };
        let written = rows.iter().try_for_each(|values| {
            let written = target.write_values(cx, values);
            cx.tables[target.id]
                .autoinc_field_has_explicit_non_null_value
                .set(false);
            written?;
            cx.thd.da().current_row_for_condition += 1;
            Ok(())
        });
        end_scans(cx.tables);
        let ended = target.end(cx, written);
        let id = target.last_insert_id(cx);
        let thd = &mut *cx.thd;
        cx.tables[target.id].next_number_field = None;
        thd.check_for_truncated_fields = CheckFields::Ignore;
        ended?;
        let counts_found = protocol.has_client_capability(CLIENT_FOUND_ROWS);
        let one_row =
            rows.len() == 1 && (thd.variables.option_bits & OPTION_WARNINGS == 0 || thd.num_truncated_fields == 0);
        target.info.stats.updated += target.update.stats.updated;
        target.send_ok(thd, id, counts_found, !one_row);
        Ok(())
    }
}

/// Subqueries leave the scans of their tables open for the next time.
fn end_scans(tables: &mut OpenTables) {
    for table in tables.tables.iter_mut().flatten() {
        let _ = table.ha_index_or_rnd_end();
        table.set_keyread(false);
    }
}

/// `fill_record`: values into the columns `fields` of `record[0]`. `raise_autoinc`: a value for the AUTO_INCREMENT column is one of its own.
pub fn fill_record(
    cx: &mut EvalContext,
    id: TableId,
    share: &TableShare,
    fields: &[u16],
    values: &[ItemId],
    raise_autoinc: bool,
) -> Result<(), Reported> {
    for (&column, &value) in fields.iter().zip(values) {
        let table = &mut cx.tables[id];
        let field = &share.fields[column as usize];
        if let Some(set) = &mut table.fields_set_during_insert {
            set.set(column.into());
        }
        if field.is_gcol() {
            continue;
        }
        if table.next_number_field == Some(column) {
            let explicit = Cell::new(raise_autoinc || table.autoinc_field_has_explicit_non_null_value.get());
            let how = Saving {
                next_number: Some(&explicit),
                ..Default::default()
            };
            // Its error or warning is in the diagnostics area.
            let _ = cx.save_in_field(value, field, Place::Table(id, 0), how);
            cx.tables[id]
                .autoinc_field_has_explicit_non_null_value
                .set(explicit.get());
        } else {
            let _ = cx.save_in_field(value, field, Place::Table(id, 0), Saving::default());
        }
        cx.thd.check_error()?;
    }
    update_generated_write_fields(cx.thd, &mut cx.tables[id], None)?;
    cx.thd.check_error()
}

/// `validate_default_values_of_unset_fields`: a default such as '0000-00-00' may be none in the SQL mode of now.
fn validate_default_values_of_unset_fields(thd: &mut Thd, table: &Table) -> Result<(), Reported> {
    for field in &table.share.fields {
        if !table.write_set.is_set(field.field_index.into())
            && field.flags & NO_DEFAULT_VALUE_FLAG == 0
            && field.validate_stored_val(thd, &table.record[0]) != TypeConversionStatus::Ok
        {
            thd.check_error()?;
        }
    }
    Ok(())
}

/// `check_that_all_fields_are_given_values`
pub fn check_that_all_fields_are_given_values(thd: &mut Thd, table: &mut Table) -> Result<(), Reported> {
    let Table {
        fields_set_during_insert,
        share,
        record,
        ..
    } = table;
    let set = fields_set_during_insert.as_mut().expect("the statement writes rows");
    for field in &share.fields {
        if set.is_set(field.field_index.into())
            || field.flags & NO_DEFAULT_VALUE_FLAG == 0
            || field.default_val_expr.is_some()
            || field.real_type() == FieldType::Enum
        {
            continue;
        }
        if field.field_type() == FieldType::Geometry {
            let _ = thd.my_error(ER_NO_DEFAULT_FOR_FIELD, &[(&field.field_name).into()]);
        } else {
            field.set_warning_once(thd, &mut record[0], Severity::Warning, ER_NO_DEFAULT_FOR_FIELD);
        }
    }
    set.clear_all();
    thd.check_error()
}

/// `last_uniq_key`
fn last_uniq_key(table: &Table, key: u32) -> bool {
    table.state.cached_table_flags & HA_DUPLICATE_KEY_NOT_IN_ORDER == 0
        && !table.share.keys[key as usize + 1..]
            .iter()
            .any(|k| k.flags & HA_NOSAME != 0)
}

/// The table that rows are inserted into: what `Sql_cmd_insert_values` and `Query_result_insert` have in common.
pub struct InsertTarget {
    pub id: TableId,
    pub share: Arc<TableShare>,
    fixed_length: bool,
    pub info: CopyInfo,
    pub update: CopyInfo,
}

impl InsertTarget {
    /// Before the first row. `rows`: how many there will be, 0 if that is not known.
    fn start(&mut self, table: &mut Table, ignore: bool, rows: u64) {
        let duplicates = self.info.handle_duplicates;
        self.info.add_function_default_columns(table);
        if duplicates == Duplicates::Update {
            self.update.add_function_default_columns(table);
        }
        table.next_number_field = self.share.found_next_number_field;
        table.fields_set_during_insert = Some(Bitmap::new(self.share.fields.len() as u32));
        if duplicates == Duplicates::Replace {
            let _ = table.file.extra(HaExtra::WriteCanReplace);
        }
        if duplicates == Duplicates::Update {
            let _ = table.file.extra(HaExtra::InsertWithUpdate);
        }
        if duplicates != Duplicates::Error || ignore {
            let _ = table.file.extra(HaExtra::IgnoreDupKey);
        }
        table.state.bulk_insert_row_cnt = rows;
        table.ha_start_bulk_insert(rows);
        // `prepare_triggers_for_insert_stmt`
        table.mark_columns_needed_for_insert();
        table.record[0].reset_states();
    }

    /// A row of VALUES.
    fn write_values(&mut self, cx: &mut EvalContext, values: &[ItemId]) -> Result<(), Reported> {
        let table = &mut cx.tables[self.id];
        table.restore_default_values();
        validate_default_values_of_unset_fields(cx.thd, table)?;
        self.fill_record_n_invoke_before_triggers(cx, OperationType::Insert, values)?;
        check_that_all_fields_are_given_values(cx.thd, &mut cx.tables[self.id])?;
        self.write_record(cx)
    }

    /// `fill_record_n_invoke_before_triggers`: gives whether an UPDATE changes the row. `values` are those of INSERT.
    fn fill_record_n_invoke_before_triggers(
        &mut self,
        cx: &mut EvalContext,
        optype: OperationType,
        values: &[ItemId],
    ) -> Result<bool, Reported> {
        let (info, values) = match optype {
            OperationType::Insert => (&self.info, values),
            OperationType::Update => (&self.update, &self.update.update_values[..]),
        };
        fill_record(cx, self.id, &self.share, &info.changed_columns, values, true)?;
        let table = &cx.tables[self.id];
        let changed = optype == OperationType::Insert
            || !records_are_comparable(table)
            || compare_records(table, self.fixed_length);
        if changed && info.function_defaults_apply_on_columns(&table.write_set) {
            info.set_function_defaults(cx, self.id)?;
        }
        Ok(changed)
    }

    /// `write_record`
    fn write_record(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let prev_insert_id = cx.tables[self.id].state.next_insert_id;
        self.info.stats.records += 1;
        let result = match self.info.handle_duplicates {
            Duplicates::Error => {
                let table = &mut cx.tables[self.id];
                match table.ha_write_row(cx.thd) {
                    Ok(()) => {
                        self.row_is_written(cx);
                        Ok(())
                    }
                    Err(error) => {
                        let printed = print_error(cx.thd, table, Err(error));
                        if printed.is_ok() {
                            table.restore_auto_increment(prev_insert_id);
                        }
                        printed
                    }
                }
            }
            _ => {
                let table = &cx.tables[self.id];
                let saved = (table.read_set.clone(), table.write_set.clone());
                let written = self.write_or_change(cx, prev_insert_id);
                let table = &mut cx.tables[self.id];
                if table.read_set != saved.0 || table.write_set != saved.1 {
                    (table.read_set, table.write_set) = saved;
                    table.file.column_bitmaps_signal();
                }
                written
            }
        };
        if result.is_err() {
            cx.tables[self.id].restore_auto_increment(prev_insert_id);
            return result;
        }
        // `ok_or_after_trg_err`
        if cx.tables[self.id].state.cached_table_flags & HA_NO_TRANSACTIONS != 0 {
            cx.thd.cannot_safely_rollback_stmt = true;
        }
        Ok(())
    }

    /// `after_trg_n_copied_inc`
    fn row_is_written(&mut self, cx: &mut EvalContext) {
        self.info.stats.copied += 1;
        let id = cx.tables[self.id].state.insert_id_for_cur_row;
        cx.thd.record_first_successful_insert_id_in_cur_stmt(id);
    }

    /// The loop of `write_record` for REPLACE and ON DUPLICATE KEY UPDATE.
    fn write_or_change(&mut self, cx: &mut EvalContext, mut prev_insert_id: u64) -> Result<(), Reported> {
        let is_update = self.info.handle_duplicates == Duplicates::Update;
        let mut insert_id_for_cur_row = 0;
        let has_transactions = cx.tables[self.id].state.cached_table_flags & HA_NO_TRANSACTIONS == 0;
        loop {
            let table = &mut cx.tables[self.id];
            let Err(error) = table.ha_write_row(cx.thd) else {
                break;
            };
            if table.state.insert_id_for_cur_row > 0 {
                insert_id_for_cur_row = table.state.insert_id_for_cur_row;
            } else {
                table.state.insert_id_for_cur_row = insert_id_for_cur_row;
            }
            if !is_ignorable_error(error) {
                return Err(table.print_error(cx.thd, error));
            }
            if !matches!(error, HaError::FOUND_DUPP_KEY | HaError::FOUND_DUPP_UNIQUE) {
                return print_error(cx.thd, table, Err(error));
            }
            let Some(key_nr) = table.get_dup_key(cx.thd, error) else {
                return Err(table.print_error(cx.thd, HaError::FOUND_DUPP_KEY));
            };
            table.use_all_columns();
            if !is_update
                && table.next_number_field.is_some()
                && key_nr == self.share.next_number_index
                && insert_id_for_cur_row > 0
            {
                // It would delete the row that the last value belongs to, again and again.
                return Err(table.print_error(cx.thd, error));
            }
            self.read_duplicate(cx, error, key_nr)?;
            let table = &mut cx.tables[self.id];
            if is_update {
                if insert_id_for_cur_row > 0 {
                    prev_insert_id = insert_id_for_cur_row;
                }
                return self.update_duplicate(cx, prev_insert_id, insert_id_for_cur_row);
            }
            if last_uniq_key(table, key_nr) {
                match table.ha_update_row(cx.thd) {
                    Ok(()) => self.info.stats.deleted += 1,
                    Err(HaError::RECORD_IS_THE_SAME) => {}
                    Err(error) => return Err(table.print_error(cx.thd, error)),
                }
                self.row_is_written(cx);
                return Ok(());
            }
            if let Err(error) = table.ha_delete_row(cx.thd, 1) {
                return Err(table.print_error(cx.thd, error));
            }
            self.info.stats.deleted += 1;
            if !has_transactions {
                cx.thd.cannot_safely_rollback_stmt = true;
            }
        }
        let table = &mut cx.tables[self.id];
        if table.state.insert_id_for_cur_row == 0 {
            table.state.insert_id_for_cur_row = insert_id_for_cur_row;
        }
        self.row_is_written(cx);
        Ok(())
    }

    /// Reads the row that has the key already into `record[1]`.
    fn read_duplicate(&self, cx: &mut EvalContext, error: HaError, key_nr: u32) -> Result<(), Reported> {
        let table = &mut cx.tables[self.id];
        if table.state.cached_table_flags & HA_DUPLICATE_POS != 0 {
            let position = table.file.dup_ref().to_vec();
            // MySQL reports the first error, not that of the read.
            return match table.ha_rnd_pos(cx.thd, 1, &position) {
                Ok(()) => Ok(()),
                Err(_) => Err(table.print_error(cx.thd, error)),
            };
        }
        let Some(key) = self.share.keys.get(key_nr as usize) else {
            return Err(table.print_error(cx.thd, HaError::FOUND_DUPP_KEY));
        };
        update_generated_write_fields(cx.thd, table, None)?;
        let mut image = [0; MAX_KEY_LENGTH as usize];
        key_copy(&mut image, &table.record[0], &self.share.fields, key, 0);
        let whole = key.range(&image, KeyPartMap::MAX, RkeyFunction::ReadKeyExact);
        match table.ha_index_read_idx(cx.thd, 1, key_nr, whole) {
            Ok(()) => Ok(()),
            Err(error) => Err(table.print_error(cx.thd, error)),
        }
    }

    /// What ON DUPLICATE KEY UPDATE does with the row in `record[1]`.
    fn update_duplicate(
        &mut self,
        cx: &mut EvalContext,
        prev_insert_id: u64,
        insert_id_for_cur_row: u64,
    ) -> Result<(), Reported> {
        let table = &mut cx.tables[self.id];
        {
            let Table {
                insert_values, record, ..
            } = table;
            match insert_values {
                Some(values) => values.copy_from(&record[0]),
                None => *insert_values = Some(Box::new(record[0].clone())),
            }
            let [new, old] = record;
            new.copy_from(old);
        }
        table.autoinc_field_has_explicit_non_null_value.set(false);
        let changed = self.fill_record_n_invoke_before_triggers(cx, OperationType::Update, &[])?;
        let table = &mut cx.tables[self.id];
        let mut insert_id_consumed = false;
        if table.autoinc_field_has_explicit_non_null_value.get()
            && insert_id_for_cur_row > 0
            && let Some(number) = table.next_number_field
        {
            // Values that the statement has reserved may not be used by hand.
            let value = self.share.fields[number as usize].val_int(cx.thd, &table.record[0])? as u64;
            let reserved = table.state.auto_inc_interval_for_cur_row;
            if value == insert_id_for_cur_row {
                insert_id_consumed = true;
            } else if (reserved.minimum..reserved.maximum).contains(&value) {
                return Err(cx.thd.my_error(ER_AUTO_INCREMENT_CONFLICT, &[]));
            }
        }
        if !insert_id_consumed {
            table.restore_auto_increment(prev_insert_id);
        }
        self.info.stats.touched += 1;
        if !changed {
            return Ok(());
        }
        match table.ha_update_row(cx.thd) {
            Ok(()) => self.info.stats.updated += 1,
            Err(HaError::RECORD_IS_THE_SAME) => {}
            Err(error) => return print_error(cx.thd, table, Err(error)),
        }
        table.state.insert_id_for_cur_row = 0;
        self.info.stats.copied += 1;
        Ok(())
    }

    /// After the last row, or the one with an error.
    fn end(&mut self, cx: &mut EvalContext, written: Result<(), Reported>) -> Result<(), Reported> {
        let table = &mut cx.tables[self.id];
        table.ha_release_auto_increment();
        let ended = table.ha_end_bulk_insert();
        written?;
        ended.map_err(|error| table.print_error(cx.thd, error))
    }

    /// The `insert_id` of the OK packet, which is not always what `LAST_INSERT_ID()` gives next.
    fn last_insert_id(&self, cx: &mut EvalContext) -> u64 {
        let thd = &mut *cx.thd;
        if thd.first_successful_insert_id_in_cur_stmt > 0 {
            return thd.first_successful_insert_id_in_cur_stmt;
        }
        if thd.arg_of_last_insert_id_function {
            return thd.first_successful_insert_id_in_prev_stmt;
        }
        let table = &cx.tables[self.id];
        match table.next_number_field {
            Some(number) if self.info.stats.copied > 0 => self.share.fields[number as usize]
                .val_int(thd, &table.record[0])
                .unwrap_or(0) as u64,
            _ => 0,
        }
    }

    /// `my_ok`, with the line `Records: 3  Duplicates: 0  Warnings: 0` if `tells`.
    fn send_ok(&self, thd: &mut Thd, id: u64, counts_found: bool, tells: bool) {
        let stats = &self.info.stats;
        let updated = if counts_found { stats.touched } else { stats.updated };
        let affected = stats.copied + stats.deleted + updated;
        if !tells {
            return thd.my_ok(affected, id, b"");
        }
        let duplicates = if thd.is_ignore {
            stats.records - stats.copied
        } else {
            stats.deleted + updated
        };
        let warnings = thd.da().current_statement_cond_count;
        let text = text_in(ER_INSERT_INFO, thd.message_language);
        let args = [stats.records.into(), duplicates.into(), warnings.into()];
        thd.my_ok(affected, id, &format(text, &args));
    }
}
