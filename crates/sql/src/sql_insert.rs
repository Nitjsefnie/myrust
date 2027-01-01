// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_insert.cc, sql/sql_base.cc (fill_record and kin), sql/parse_tree_nodes.cc (PT_insert).

//! INSERT and REPLACE.

use crate::sql_data_change::{
    CheckOption, CopyInfo, Duplicates, OperationType, check_constraints, compare_records, is_fixed_length, print_error,
    records_are_comparable, store_default, update_generated_write_fields, view_check_option,
};
use crate::sql_foreign_key_constraint::{
    FkDmlType, check_all_child_fk_ref, check_all_parent_fk_ref, is_referenced_by_foreign_key,
};
use crate::sql_select::SqlCmdDml;
use crate::sql_trigger::{
    check_field_nulls, enable_fields_temporary_nullability, has_triggers, mark_fields, process_triggers,
};
use crate::thread_tables::{partition_names, unique_table, update_non_unique_table_error};
use dd::{EnumActionTiming, EnumEventType};
use errors::*;
use handler::*;
use item::{EvalContext, ItemId, ItemKind, Items, OpenTables, Place, TableId};
use parser::{InsertSource, LockOption, PtInsert, PtInsertValuesList, QueryExpressionBody, QueryExpressionBodyKind};
use protocol::Protocol;
use protocol::mysql_com::CLIENT_FOUND_ROWS;
use query::{
    ColumnPos, ContextId, DataChange, Executor, FieldTranslator, ModType, ModificationPlan, NewTable, ParseContext,
    ParsingContext, QueryResult, Resolver, ViewAlgorithm, field_for_view_update, store_row,
};
use session::auth_acls::{DELETE_ACL, INSERT_ACL, UPDATE_ACL};
use session::query_options::{OPTION_BUFFER_RESULT, OPTION_WARNINGS, SELECT_NO_UNLOCK};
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
    /// `values_table`, `values_column_list`: `AS new(a, b)`.
    values_table: Option<(TableId, Vec<Box<[u8]>>)>,
    /// How many columns the statement names, and how many values a row has.
    column_count: usize,
    value_count: usize,
    /// The query reads the table that is written: its rows are kept here first, with what the update values take of its tables.
    buffer: Option<Buffer>,
    view: ThroughView,
}

/// What the view that a statement writes through asks of the rows
#[derive(Clone, Default)]
pub struct ThroughView {
    /// Database and name
    name: Option<(Box<[u8]>, Box<[u8]>)>,
    check_option: Option<CheckOption>,
    replace_filter: Option<ItemId>,
}

impl ThroughView {
    /// `prepare_check_option`, `prepare_replace_filter`
    pub fn of(r: &mut Resolver, view: TableId, duplicates: Duplicates) -> Result<ThroughView, Reported> {
        r.prepare_check_option(view, false)?;
        let top = &r.lex[r.lex.top_table(view)];
        Ok(ThroughView {
            name: Some((top.db.clone(), top.table_name.clone())),
            check_option: CheckOption::of(r, view),
            replace_filter: match duplicates {
                Duplicates::Replace => r.replace_filter(view)?,
                _ => None,
            },
        })
    }
}

/// The temporary table of `OPTION_BUFFER_RESULT`.
pub struct Buffer {
    table: TableId,
    /// What is stored, and the columns that have it then. The first `visible` are the select list.
    items: Vec<ItemId>,
    columns: Vec<ItemId>,
    visible: usize,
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
        r.lex.replaces = true;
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
    r.lex[table].partition_names = partition_names(tree.opt_use_partition);
    r.lex
        .set_lock_for_table(table, lock_type(tree.lock_option), ThrLockedRowAction::Default);
    let insert_field_list = r.itemize_all(&mut pc, tree.column_list)?;
    let rows = match tree.source {
        InsertSource::Values(rows) => Some(rows),
        InsertSource::QueryExpression(query) if query.is_table_value_constructor() => row_value_list(query),
        InsertSource::QueryExpression(query) => {
            // From here on the block has the tables of the query only.
            r.lex[block].table_list.clear();
            r.contextualize_query(&mut pc, query)?;
            r.finalize_query_expression(&mut pc)?;
            None
        }
    };
    let mut insert_many_values = None;
    if let Some(rows) = rows {
        r.lex[block].parsing_place = ParsingContext::InsertValues;
        insert_many_values = Some(r.contextualize_values(&mut pc, rows)?);
        r.lex[block].parsing_place = ParsingContext::None;
    }
    let mut values_table = None;
    if let Some(alias) = tree.opt_values_table_alias {
        if alias.as_bytes() == &*r.lex[table].alias {
            return Err(r.thd.my_error(ER_NONUNIQ_TABLE, &[alias.as_bytes().into()]));
        }
        let new = NewTable {
            derived: r.lex.unit,
            alias: Some(alias.as_bytes().into()),
            lock_type: ThrLockType::Read,
            ..Default::default()
        };
        let names = tree.opt_values_column_list.iter().map(|n| n.as_bytes().into());
        values_table = Some((r.add_table_to_list(block, new)?, names.collect()));
    }
    let (mut update_field_list, mut update_value_list) = (Vec::new(), Vec::new());
    if let Some(update) = tree.opt_on_duplicate {
        duplicates = Duplicates::Update;
        r.lex.on_duplicate_update = true;
        let t = &mut r.lex[table];
        if t.lock_type == ThrLockType::WriteConcurrentDefault {
            t.lock_type = ThrLockType::WriteDefault;
        }
        r.lex[block].parsing_place = ParsingContext::InsertUpdate;
        update_field_list = r.itemize_all(&mut pc, update.columns)?;
        update_value_list = r.itemize_all(&mut pc, update.values)?;
        r.lex[block].parsing_place = ParsingContext::None;
    }
    r.lex.insert_privilege = INSERT_ACL
        | match duplicates {
            Duplicates::Replace => DELETE_ACL,
            Duplicates::Update => UPDATE_ACL,
            _ => 0,
        };
    Ok(Box::new(SqlCmdInsert {
        duplicates,
        table,
        insert_field_list,
        insert_many_values,
        update_field_list,
        update_value_list,
        values_table,
        column_count: 0,
        value_count: 0,
        buffer: None,
        view: ThroughView::default(),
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
pub fn column_numbers(items: &Items, columns: &[ItemId]) -> Vec<u16> {
    let number = |&c: &ItemId| field_for_view_update(items, c).expect("it was checked").1;
    columns.iter().map(number).collect()
}

/// `check_valid_table_refs`: what stands in an INSERT into a view reads only the table that the rows go into.
fn check_valid_table_refs(r: &mut Resolver, values: &[ItemId]) -> Result<(), Reported> {
    let view = r.lex.insert_table.expect("the statement names it");
    let leaf = r.lex.insert_table_leaf.expect("it was looked for");
    let map = r.lex[leaf].map | query::PSEUDO_TABLE_BITS;
    if !r.lex[view].is_view || values.iter().all(|&v| r.items[v].base.used_tables & !map == 0) {
        return Ok(());
    }
    let (db, name) = (r.lex[view].db.clone(), r.lex[view].table_name.clone());
    Err(r
        .thd
        .my_error(ER_VIEW_MULTIUPDATE, &[(&db[..]).into(), (&name[..]).into()]))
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
    /// `insert_view_fields`: all columns of the view
    fn insert_view_fields(&mut self, r: &mut Resolver) -> Result<(), Reported> {
        for column in r.lex[self.table].field_translation.clone().unwrap_or_default() {
            let item = r.items.slot(column.slot);
            if field_for_view_update(r.items, item).is_none() {
                return Err(r.thd.my_error(ER_NONUPDATEABLE_COLUMN, &[(&column.name[..]).into()]));
            }
            self.insert_field_list.push(r.items.real_item(item));
        }
        Ok(())
    }

    /// The part of `check_insert_fields` that finds the table of the view which the rows go into.
    fn find_insert_table(&mut self, r: &mut Resolver) -> Result<(), Reported> {
        let view = self.table;
        let map = (self.insert_field_list.iter()).fold(0, |map, &c| map | r.items[c].base.used_tables);
        let mut leaf = None;
        if !r.single_table_below(view, map, &mut leaf) {
            let (db, name) = (r.lex[view].db.clone(), r.lex[view].table_name.clone());
            return Err(r
                .thd
                .my_error(ER_VIEW_MULTIUPDATE, &[(&db[..]).into(), (&name[..]).into()]));
        }
        let leaf = leaf.expect("a column has a table");
        r.lex.insert_table_leaf = Some(leaf);
        self.table = leaf;
        // `check_view_insertability`: every column of the view is one of a table, and none of this table stands twice in it.
        let mut used = Vec::new();
        let is_insertable = (r.lex[view].field_translation.iter().flatten()).all(|column| {
            let field = field_for_view_update(r.items, r.items.slot(column.slot));
            let is_new = field.is_some_and(|f| f.0 != leaf || !used.contains(&f));
            used.extend(field);
            is_new
        });
        if !is_insertable {
            let alias = r.lex[view].alias.clone();
            return Err(r
                .thd
                .my_error(ER_NON_INSERTABLE_TABLE, &[(&alias[..]).into(), "INSERT".into()]));
        }
        Ok(())
    }

    /// `check_insert_fields`: the columns that the statement names, or all.
    fn check_insert_fields(&mut self, r: &mut Resolver) -> Result<(), Reported> {
        let table = self.table;
        r.lex.insert_table_leaf = Some(table);
        if self.insert_field_list.is_empty() {
            r.check_grant_all_columns(table, INSERT_ACL)?;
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
            if r.lex[table].is_view {
                self.find_insert_table(r)?;
            }
            let table = self.table;
            let fields = &self.insert_field_list;
            let is_checked = !r.lex[r.lex.insert_table.unwrap_or(table)].is_view;
            if is_checked && (r.tables[table].write_set.count() as usize) < fields.len() {
                for (i, &one) in fields.iter().enumerate() {
                    if fields[i + 1..].iter().any(|&other| r.items.eq(one, other)) {
                        let name = r.items[one].base.item_name.as_bytes().to_vec();
                        return Err(r.thd.my_error(ER_FIELD_SPECIFIED_TWICE, &[(&name).into()]));
                    }
                }
            }
        }
        let table = self.table;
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
            check_valid_table_refs(r, values)?;
            validate_gc_assignment(r, self.table, &self.insert_field_list, values)?;
        }
        self.insert_many_values = Some(rows);
        Ok(())
    }

    /// `prepare_values_table`: the alias of the new row is a table whose columns are `VALUES(col)`.
    fn prepare_values_table(&mut self, r: &mut Resolver) -> Result<(), Reported> {
        let Some((table, names)) = &mut self.values_table else {
            return Ok(());
        };
        let columns: Vec<ItemId> = self.insert_field_list.iter().map(|&c| r.items.real_item(c)).collect();
        let columns = if columns.is_empty() {
            let all = 0..r.tables[self.table].share.fields.len() as u16;
            let is_shown = |r: &Resolver, i: u16| !r.tables[self.table].share.fields[i as usize].is_hidden_by_system();
            let mut columns = Vec::new();
            for i in all {
                if is_shown(r, i) {
                    columns.push(r.create_column_item(ColumnPos::Table(self.table, i)));
                }
            }
            columns
        } else {
            columns
        };
        if names.is_empty() {
            let name = |&c: &ItemId| r.items.field_of(c).map(|f| f.field_name.as_bytes().into());
            names.extend(columns.iter().filter_map(name));
        }
        // `check_duplicate_names`
        if names.len() != columns.len() {
            return Err(r.thd.my_error(ER_VIEW_WRONG_LIST, &[]));
        }
        for (i, name) in names.iter().enumerate() {
            if names[..i].iter().any(|other| query::same_name(other, name)) {
                return Err(r.thd.my_error(ER_DUP_FIELDNAME, &[(&name[..]).into()]));
            }
        }
        let mut translation = Vec::new();
        for (&column, name) in columns.iter().zip(&*names) {
            let base = Default::default();
            let mut item = r.items.add(item::Item {
                base,
                kind: ItemKind::InsertValue(column),
            });
            r.lex.in_update_value_clause = true;
            r.items_context().fix_fields(&mut item)?;
            r.lex.in_update_value_clause = false;
            translation.push(FieldTranslator {
                slot: r.items.add_slot(item),
                name: name[..].into(),
            });
        }
        let table = &mut r.lex[*table];
        table.field_translation = Some(translation);
        table.effective_algorithm = ViewAlgorithm::Merge;
        Ok(())
    }

    /// `resolve_update_expressions`
    fn resolve_update_expressions(&mut self, r: &mut Resolver) -> Result<(), Reported> {
        r.lex.in_update_value_clause = true;
        r.setup_values(&self.update_field_list, &mut self.update_value_list)?;
        check_valid_table_refs(r, &self.update_value_list)?;
        validate_gc_assignment(r, self.table, &self.update_field_list, &self.update_value_list)?;
        r.lex.in_update_value_clause = false;
        // `update_value_transformer`: columns of the query are read where its rows were put aside.
        let Some(buffer) = &mut self.buffer else {
            return Ok(());
        };
        let table = self.table;
        for value in &mut self.update_value_list {
            *value = r.items.transform(*value, &mut |items, id| {
                let is_of_query = matches!(&items[id].kind, ItemKind::Field(f) if f.table != Some(table));
                if !is_of_query {
                    return Ok(id);
                }
                let copy = items[id].base.clone();
                let ident = match &items[id].kind {
                    ItemKind::Field(f) => f.ident.clone(),
                    _ => unreachable!("just looked"),
                };
                let column = items.add(item::Item {
                    base: copy,
                    ..item::Item::field(ident)
                });
                buffer.items.push(id);
                buffer.columns.push(column);
                Ok(column)
            })?;
        }
        Ok(())
    }

    /// The part of `prepare_inner` about the query.
    fn prepare_query(&mut self, r: &mut Resolver) -> Result<(), Reported> {
        let block = r.lex.current();
        let unit = r.lex.unit.expect("the statement has a query");
        let context = r.lex[block].context.expect("every block has one");
        let field_count = self.insert_field_list.len();
        let others = r.lex.query_tables.clone();
        if unique_table(r, self.table, &others, false).is_some() {
            self.buffer = Some(Buffer {
                table: self.table,
                items: Vec::new(),
                columns: Vec::new(),
                visible: 0,
            });
        }
        let is_simple = r.lex.is_simple(unit);
        let updates = self.duplicates == Duplicates::Update;
        if is_simple {
            r.lex[block].skip_local_transforms = true;
        } else if updates {
            self.resolve_update_expressions(r)?;
        }
        let first = r.lex[block].table_list.first().copied();
        r.lex[context].table_list = first;
        r.lex[context].first_name_resolution_table = first;
        r.prepare_expression(unit, SELECT_NO_UNLOCK, 0)?;
        r.lex.current_query_block = Some(block);
        let fields = r.visible_fields(r.lex.global_parameters(unit));
        if field_count != fields.len() {
            return Err(r.thd.my_error(ER_WRONG_VALUE_COUNT_ON_ROW, &[1.into()]));
        }
        validate_gc_assignment(r, self.table, &self.insert_field_list, &fields)?;
        if let Some(buffer) = &mut self.buffer {
            (buffer.visible, buffer.items) = (fields.len(), fields);
        }
        if updates && is_simple {
            if !r.lex[block].is_grouped() {
                r.lex[self.table].next_name_resolution_table = r.lex[context].first_name_resolution_table;
            }
            r.lex[context].first_name_resolution_table = Some(self.table);
            if r.lex[block].is_grouped() {
                r.lex[context].last_name_resolution_table = Some(self.table);
            }
            self.resolve_update_expressions(r)?;
        }
        if is_simple {
            r.apply_local_transforms(block)?;
        }
        self.make_buffer(r)
    }

    /// The temporary table for the rows of the query, once it is known what it has to hold.
    fn make_buffer(&mut self, r: &mut Resolver) -> Result<(), Reported> {
        let Some(buffer) = &mut self.buffer else {
            return Ok(());
        };
        let table = r.new_result_table(&buffer.items)?;
        for (i, &column) in buffer.columns.iter().enumerate() {
            r.set_field(column, table, (buffer.visible + i) as u16);
        }
        let block = r.lex.current();
        let context = r.lex[block].context.expect("every block has one");
        let shown = (0..buffer.visible as u16).map(|i| r.new_field_item(context, table, i));
        let shown: Vec<ItemId> = shown.collect();
        buffer.columns.splice(0..0, shown);
        buffer.table = table;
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
        r.lex.resolve_in_table_list_only(context, Some(table));
        r.setup_tables_of(block, &[table])?;
        let into_view = r.lex[table].is_view;
        if into_view {
            r.resolve_view_for_insert(block, table)?;
        }
        let named = |r: &Resolver| (r.lex[table].db.clone(), r.lex[table].table_name.clone());
        if !r.lex[table].insertable {
            let alias = r.lex[table].alias.clone();
            let args = [(&alias[..]).into(), "INSERT".into()];
            return Err(r.thd.my_error(ER_NON_INSERTABLE_TABLE, &args));
        }
        let is_multiple = r.is_multiple_tables(table);
        if into_view && self.column_count == 0 {
            if is_multiple {
                let (db, name) = named(r);
                return Err(r
                    .thd
                    .my_error(ER_VIEW_NO_INSERT_FIELD_LIST, &[(&db[..]).into(), (&name[..]).into()]));
            }
            self.insert_view_fields(r)?;
        }
        if is_multiple && self.duplicates == Duplicates::Replace {
            let (db, name) = named(r);
            return Err(r
                .thd
                .my_error(ER_VIEW_DELETE_MERGE_VIEW, &[(&db[..]).into(), (&name[..]).into()]));
        }
        self.check_insert_fields(r)?;
        let (view, table) = (table, self.table);
        if self.duplicates == Duplicates::Update {
            // `set_insert_values`
            let table = &mut r.tables[table];
            table.insert_values = Some(Box::new(table.share.new_record()));
        }
        r.lex[table].inserted = true;
        r.lex[table].deleted = self.duplicates == Duplicates::Replace;
        r.lex[table].updated = self.duplicates == Duplicates::Update;
        let has_query = self.insert_many_values.is_none();
        if !has_query {
            self.prepare_values(r)?;
        }
        if (into_view || self.column_count == 0) && (has_query || self.value_count > 0) {
            r.tables[table].write_set.set_all();
        }
        self.get_default_columns(r);
        self.prepare_values_table(r)?;
        r.setup_columns(&mut self.update_field_list, false)?;
        check_valid_table_refs(r, &self.update_field_list)?;
        if into_view {
            self.view = ThroughView::of(r, view, self.duplicates)?;
        }
        if has_query {
            self.prepare_query(r)?;
            state.restore(r);
            return Ok(());
        }
        let others = r.lex.query_tables.clone();
        if unique_table(r, table, &others, true).is_some() {
            return Err(update_non_unique_table_error(r, table));
        }
        if self.duplicates == Duplicates::Update {
            r.lex[table].next_name_resolution_table = state.next;
            self.resolve_update_expressions(r)?;
        }
        r.apply_local_transforms(block)?;
        state.restore(r);
        let unit = r.lex.unit.expect("the statement has a query");
        r.lex[unit].prepared = true;
        Ok(())
    }

    fn plan(&mut self, r: &mut Resolver) -> Result<Option<ModificationPlan>, Reported> {
        r.lex.data_change = Some(Box::new(DataChange {
            insert_field_list: match self.column_count {
                0 => Vec::new(),
                _ => self.insert_field_list.clone(),
            },
            insert_many_values: self.insert_many_values.clone().unwrap_or_default(),
            update_field_list: self.update_field_list.clone(),
            update_value_list: self.update_value_list.clone(),
        }));
        if self.insert_many_values.is_none() {
            if self.buffer.is_some() {
                let block = r.lex.current();
                r.lex[block].active_options |= OPTION_BUFFER_RESULT;
            }
            let unit = r.lex.unit.expect("the statement has a query");
            r.optimize_expression(unit)?;
            return Ok(None);
        }
        for inner in r.lex[r.lex.current()].inner_query_expressions.clone() {
            r.optimize_expression(inner)?;
        }
        let mod_type = match self.duplicates {
            Duplicates::Replace => ModType::Replace,
            _ => ModType::Insert,
        };
        Ok(Some(ModificationPlan::insert_values(self.table, mod_type)))
    }

    fn execute_inner(&mut self, r: &mut Resolver, protocol: &mut Protocol) -> Result<(), Reported> {
        let counts_found = protocol.has_client_capability(CLIENT_FOUND_ROWS);
        let manage_defaults = self.column_count > 0 || self.value_count == 0;
        let mut target = InsertTarget::new(
            self.table,
            &mut r.tables[self.table],
            CopyInfo::insert(
                column_numbers(r.items, &self.insert_field_list),
                manage_defaults,
                self.duplicates,
            ),
        );
        target.update = CopyInfo::update(
            column_numbers(r.items, &self.update_field_list),
            self.update_value_list.clone(),
        );
        target.view.clone_from(&self.view);
        match self.insert_many_values.take() {
            Some(rows) => insert_values(r, target, &rows, counts_found),
            None => self.insert_select(r, target, counts_found),
        }
    }
}

/// `Sql_cmd_insert_values::execute_inner`
fn insert_values(
    r: &mut Resolver,
    mut target: InsertTarget,
    rows: &[Vec<ItemId>],
    counts_found: bool,
) -> Result<(), Reported> {
    let block = r.lex.current();
    for inner in r.lex[block].inner_query_expressions.clone() {
        r.optimize_expression(inner)?;
    }
    target.start(&mut r.tables[target.id], r.lex.ignore, rows.len() as u64);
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
    thd.check_for_truncated_fields = CheckFields::Ignore;
    ended?;
    let one_row =
        rows.len() == 1 && (thd.variables.option_bits & OPTION_WARNINGS == 0 || thd.num_truncated_fields == 0);
    target.send_ok(thd, id, counts_found, !one_row);
    Ok(())
}

/// `Query_result_insert`, and `Query_result_create`: the rows of a query go into a table, or into `buffer` first.
pub struct QueryResultInsert<'a> {
    pub target: InsertTarget,
    buffer: Option<&'a Buffer>,
}

impl QueryResult for QueryResultInsert<'_> {
    fn send_result_set_metadata(&mut self, _: &mut Thd, _: &Items, _: &[ItemId], _: u32) -> Result<(), Reported> {
        Ok(())
    }

    fn send_data(&mut self, cx: &mut EvalContext, fields: &[ItemId]) -> Result<(), Reported> {
        let all = cx.items;
        let shown = fields.iter().copied().filter(|&f| !all[f].base.hidden);
        match self.buffer {
            Some(buffer) => {
                // The temporary table is filled while the first row is asked for.
                cx.thd.da().current_row_for_condition = 1;
                // What is selected may be read from a temporary table by now, so it is not `items` that has it.
                let items: Vec<ItemId> = shown.chain(buffer.items[buffer.visible..].iter().copied()).collect();
                store_row(cx, buffer.table, &items)?;
                let written = cx.tables[buffer.table].ha_write_row(cx.thd);
                written.map_err(|error| cx.tables[buffer.table].print_error(cx.thd, error))
            }
            None => {
                let shown: Vec<ItemId> = shown.collect();
                self.target.send_data(cx, &shown)
            }
        }
    }

    /// The statement ends in `insert_query`, where the tables are at hand.
    fn send_eof(&mut self, _: &mut Thd) -> Result<(), Reported> {
        Ok(())
    }
}

/// Runs the query of the statement, whose rows go into `target`, and answers. The target has been started.
pub fn insert_query(
    r: &mut Resolver,
    target: InsertTarget,
    buffer: Option<&Buffer>,
    counts_found: bool,
) -> Result<(), Reported> {
    r.thd.num_truncated_fields = 0;
    let mut result = QueryResultInsert { target, buffer };
    let executor = Executor::new(r.lex);
    let mut done = executor.execute(r.thd, r.items, r.tables, &mut result);
    let mut target = result.target;
    let cx = &mut EvalContext {
        thd: r.thd,
        items: r.items,
        tables: r.tables,
        services: &executor,
    };
    if let (Ok(()), Some(buffer)) = (&done, buffer) {
        done = target.send_buffer(cx, buffer);
        end_scans(cx.tables);
    }
    let ended = target.end(cx, done);
    cx.thd.check_for_truncated_fields = CheckFields::Ignore;
    ended?;
    cx.thd.check_error()?;
    let id = target.last_insert_id(cx);
    target.send_ok(cx.thd, id, counts_found, true);
    Ok(())
}

impl SqlCmdInsert {
    /// `Sql_cmd_dml::execute_inner` with a `Query_result_insert`.
    fn insert_select(&self, r: &mut Resolver, mut target: InsertTarget, counts_found: bool) -> Result<(), Reported> {
        let unit = r.lex.unit.expect("the statement has a query");
        r.optimize_expression(unit)?;
        r.tables[target.id].restore_default_values();
        target.start(&mut r.tables[target.id], r.lex.ignore, 0);
        target.autoinc_value_of_last_inserted_row = Some(0);
        insert_query(r, target, self.buffer.as_ref(), counts_found)
    }
}

/// Subqueries leave the scans of their tables open for the next time.
pub fn end_scans(tables: &mut OpenTables) {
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
        if field.default_val_expr.is_some() && matches!(cx.items[value].kind, ItemKind::DefaultValue(None)) {
            store_default(cx.thd, table, column)?;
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
pub fn validate_default_values_of_unset_fields(thd: &mut Thd, table: &Table) -> Result<(), Reported> {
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
fn check_that_all_fields_are_given_values(
    thd: &mut Thd,
    table: &mut Table,
    view: &ThroughView,
) -> Result<(), Reported> {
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
        if let Some((db, name)) = &view.name {
            let args = [(&db[..]).into(), (&name[..]).into()];
            if field.field_type() == FieldType::Geometry {
                let _ = thd.my_error(ER_NO_DEFAULT_FOR_VIEW_FIELD, &args);
            } else if thd.check_for_truncated_fields != CheckFields::Ignore {
                thd.num_truncated_fields += 1;
                thd.push_warning(Severity::Warning, ER_NO_DEFAULT_FOR_VIEW_FIELD, &args);
            }
        } else if field.field_type() == FieldType::Geometry {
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
    /// For the rows of a query, which leave no value in the record.
    pub autoinc_value_of_last_inserted_row: Option<u64>,
    /// `Query_result_create`: the columns that the query does not name keep their defaults.
    creates: bool,
    pub view: ThroughView,
}

impl InsertTarget {
    pub fn new(id: TableId, table: &mut Table, info: CopyInfo) -> InsertTarget {
        if info.handle_duplicates != Duplicates::Error {
            table.prepare_for_position();
        }
        InsertTarget {
            id,
            share: table.share.clone(),
            fixed_length: is_fixed_length(&table.share),
            info,
            update: CopyInfo::update(Vec::new(), Vec::new()),
            autoinc_value_of_last_inserted_row: None,
            creates: false,
            view: ThroughView::default(),
        }
    }

    /// Before the first row. `rows`: how many there will be, 0 if that is not known.
    pub fn start(&mut self, table: &mut Table, ignore: bool, rows: u64) {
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
        for event in [EnumEventType::Insert, EnumEventType::Update, EnumEventType::Delete] {
            mark_fields(table, event);
        }
        table.mark_columns_needed_for_insert();
        table.record[0].reset_states();
    }

    /// `Query_result_create::start_execution`
    pub fn start_create(&mut self, thd: &mut Thd, table: &mut Table, ignore: bool) -> Result<(), Reported> {
        self.creates = true;
        table.restore_default_values();
        self.start(table, ignore, 0);
        if let Some(set) = &mut table.fields_set_during_insert {
            self.info.changed_columns.iter().for_each(|&c| set.set(c.into()));
            self.info.add_function_default_columns_to(set);
        }
        thd.check_for_truncated_fields = CheckFields::Warn;
        let given = check_that_all_fields_are_given_values(thd, table, &self.view);
        thd.check_for_truncated_fields = CheckFields::Ignore;
        given
    }

    /// A row of VALUES.
    fn write_values(&mut self, cx: &mut EvalContext, values: &[ItemId]) -> Result<(), Reported> {
        if self.creates {
            self.info.set_function_defaults(cx, self.id)?;
            self.fill_record_n_invoke_before_triggers(cx, OperationType::Insert, values)?;
            return self.check_and_write(cx).map(|_| ());
        }
        let table = &mut cx.tables[self.id];
        table.restore_default_values();
        validate_default_values_of_unset_fields(cx.thd, table)?;
        self.fill_record_n_invoke_before_triggers(cx, OperationType::Insert, values)?;
        check_that_all_fields_are_given_values(cx.thd, &mut cx.tables[self.id], &self.view)?;
        self.check_and_write(cx).map(|_| ())
    }

    /// `false`: with IGNORE a row that a constraint refuses is left out.
    pub fn check_and_write(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        if !view_check_option(cx, self.view.check_option.as_ref())?
            || !check_constraints(cx.thd, &mut cx.tables[self.id], false)?
        {
            return Ok(false);
        }
        if check_all_parent_fk_ref(cx.thd, &mut cx.tables[self.id], FkDmlType::Insert).is_err() {
            return cx.thd.check_error().map(|()| false);
        }
        self.write_record(cx).map(|()| true)
    }

    /// `Query_result_insert::send_data`: a row of the query.
    fn send_data(&mut self, cx: &mut EvalContext, values: &[ItemId]) -> Result<(), Reported> {
        cx.thd.check_for_truncated_fields = CheckFields::Warn;
        let written = self.write_values(cx, values);
        cx.thd.check_for_truncated_fields = CheckFields::ErrorForNull;
        let table = &mut cx.tables[self.id];
        table.autoinc_field_has_explicit_non_null_value.set(false);
        written?;
        if self.info.handle_duplicates == Duplicates::Update {
            table.restore_default_values();
        }
        if let Some(number) = table.next_number_field {
            let field = &self.share.fields[number as usize];
            if cx.thd.first_successful_insert_id_in_cur_stmt == 0 {
                let value = field.val_int(cx.thd, &table.record[0])?;
                self.autoinc_value_of_last_inserted_row = Some(value as u64);
            }
            let _ = field.reset(&mut table.record[0]);
        }
        Ok(())
    }

    /// The rows that were put aside.
    fn send_buffer(&mut self, cx: &mut EvalContext, buffer: &Buffer) -> Result<(), Reported> {
        let started = cx.tables[buffer.table].ha_rnd_init(cx.thd, true);
        started.map_err(|error| cx.tables[buffer.table].print_error(cx.thd, error))?;
        cx.thd.da().current_row_for_condition = 1;
        while cx.tables[buffer.table].ha_rnd_next(cx.thd).is_ok() {
            cx.thd.check_killed()?;
            self.send_data(cx, &buffer.columns[..buffer.visible])?;
            cx.thd.da().current_row_for_condition += 1;
        }
        Ok(())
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
        let event = match optype {
            OperationType::Insert => EnumEventType::Insert,
            OperationType::Update => EnumEventType::Update,
        };
        let has_triggers = has_triggers(&self.share, event);
        if has_triggers {
            enable_fields_temporary_nullability(&mut cx.tables[self.id]);
        }
        let filled = self.fill_and_invoke(cx, (optype, event), info, values);
        if has_triggers {
            check_field_nulls(cx.thd, &mut cx.tables[self.id], optype == OperationType::Insert)?;
        }
        filled
    }

    fn fill_and_invoke(
        &self,
        cx: &mut EvalContext,
        (optype, event): (OperationType, EnumEventType),
        info: &CopyInfo,
        values: &[ItemId],
    ) -> Result<bool, Reported> {
        fill_record(cx, self.id, &self.share, &info.changed_columns, values, true)?;
        let table = &cx.tables[self.id];
        let changed = optype == OperationType::Insert
            || !records_are_comparable(table)
            || compare_records(table, self.fixed_length);
        if changed && info.function_defaults_apply_on_columns(&table.write_set) {
            info.set_function_defaults(cx, self.id)?;
        }
        if !has_triggers(&self.share, event) {
            return Ok(changed);
        }
        let table = &mut cx.tables[self.id];
        if optype == OperationType::Insert {
            // `call_before_insert_triggers`: a column without a value or a default is NULL for them.
            let is_given = |f: &Field| {
                let given = table.fields_set_during_insert.as_ref();
                given.is_none_or(|set| set.is_set(f.field_index.into()))
            };
            let unset = self
                .share
                .fields
                .iter()
                .filter(|f| f.flags & NO_DEFAULT_VALUE_FLAG != 0);
            for field in unset.filter(|f| !f.is_nullable() && !is_given(f)).collect::<Vec<_>>() {
                field.set_null(cx.thd, &mut table.record[0]);
            }
        }
        process_triggers(cx.thd, table, event, EnumActionTiming::Before, true)?;
        Ok(optype == OperationType::Insert
            || !records_are_comparable(table)
            || compare_records(table, self.fixed_length))
    }

    /// Of `fill_record_n_invoke_before_triggers`, for a row whose columns have their values.
    pub fn invoke_before_insert_triggers(&self, cx: &mut EvalContext) -> Result<(), Reported> {
        let (event, before) = (EnumEventType::Insert, EnumActionTiming::Before);
        let table = &mut cx.tables[self.id];
        if !has_triggers(&self.share, event) {
            return Ok(());
        }
        enable_fields_temporary_nullability(table);
        let done = process_triggers(cx.thd, table, event, before, true);
        check_field_nulls(cx.thd, table, true)?;
        done
    }

    /// `write_record`
    fn write_record(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let prev_insert_id = cx.tables[self.id].state.next_insert_id;
        self.info.stats.records += 1;
        let result = match self.info.handle_duplicates {
            Duplicates::Error => {
                let table = &mut cx.tables[self.id];
                match table.ha_write_row(cx.thd) {
                    Ok(()) => self.row_is_written(cx),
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
    fn row_is_written(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        self.info.stats.copied += 1;
        let id = cx.tables[self.id].state.insert_id_for_cur_row;
        cx.thd.record_first_successful_insert_id_in_cur_stmt(id);
        let (event, after) = (EnumEventType::Insert, EnumActionTiming::After);
        process_triggers(cx.thd, &mut cx.tables[self.id], event, after, true)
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
            if let Some(filter) = self.view.replace_filter {
                // Whether the view shows the row that would go
                table.record.swap(0, 1);
                let shown = cx.val_int(filter);
                cx.tables[self.id].record.swap(0, 1);
                if shown?.unwrap_or(0) == 0 {
                    return Err(cx.thd.my_error(ER_REPLACE_INACCESSIBLE_ROWS, &[]));
                }
            }
            let table = &mut cx.tables[self.id];
            let deletes = EnumEventType::Delete;
            if last_uniq_key(table, key_nr)
                && !is_referenced_by_foreign_key(&self.share)
                && !has_triggers(&self.share, deletes)
            {
                match table.ha_update_row(cx.thd) {
                    Ok(()) => self.info.stats.deleted += 1,
                    Err(HaError::RECORD_IS_THE_SAME) => {}
                    Err(error) => return Err(table.print_error(cx.thd, error)),
                }
                return self.row_is_written(cx);
            }
            process_triggers(cx.thd, table, deletes, EnumActionTiming::Before, true)?;
            if check_all_child_fk_ref(cx.thd, table, FkDmlType::DeleteReplace).is_err() {
                return cx.thd.check_error();
            }
            if let Err(error) = table.ha_delete_row(cx.thd, 1) {
                return Err(table.print_error(cx.thd, error));
            }
            self.info.stats.deleted += 1;
            if !has_transactions {
                cx.thd.cannot_safely_rollback_stmt = true;
            }
            process_triggers(cx.thd, table, deletes, EnumActionTiming::After, true)?;
        }
        let table = &mut cx.tables[self.id];
        if table.state.insert_id_for_cur_row == 0 {
            table.state.insert_id_for_cur_row = insert_id_for_cur_row;
        }
        self.row_is_written(cx)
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
        let (updates, after) = (EnumEventType::Update, EnumActionTiming::After);
        if !changed {
            return process_triggers(cx.thd, table, updates, after, true);
        }
        if !view_check_option(cx, self.view.check_option.as_ref())?
            || !check_constraints(cx.thd, &mut cx.tables[self.id], false)?
        {
            return Ok(());
        }
        let table = &mut cx.tables[self.id];
        let update = FkDmlType::Update;
        let kept = check_all_child_fk_ref(cx.thd, table, update);
        if kept
            .and_then(|()| check_all_parent_fk_ref(cx.thd, table, update))
            .is_err()
        {
            return cx.thd.check_error();
        }
        match table.ha_update_row(cx.thd) {
            Ok(()) => self.info.stats.updated += 1,
            Err(HaError::RECORD_IS_THE_SAME) => {}
            Err(error) => return print_error(cx.thd, table, Err(error)),
        }
        table.state.insert_id_for_cur_row = 0;
        self.info.stats.copied += 1;
        process_triggers(cx.thd, table, updates, after, true)
    }

    /// After the last row, or the one with an error.
    pub fn end(&mut self, cx: &mut EvalContext, written: Result<(), Reported>) -> Result<(), Reported> {
        let table = &mut cx.tables[self.id];
        table.ha_release_auto_increment();
        let ended = table.ha_end_bulk_insert(cx.thd);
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
            Some(_) if self.info.stats.copied > 0 && self.autoinc_value_of_last_inserted_row.is_some() => {
                self.autoinc_value_of_last_inserted_row.unwrap_or(0)
            }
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
        } else if self.autoinc_value_of_last_inserted_row.is_some() {
            stats.deleted + stats.updated
        } else {
            stats.deleted + updated
        };
        let warnings = thd.da().current_statement_cond_count;
        let text = text_in(ER_INSERT_INFO, thd.message_language);
        let args = [stats.records.into(), duplicates.into(), warnings.into()];
        thd.my_ok(affected, id, &format(text, &args));
    }
}
