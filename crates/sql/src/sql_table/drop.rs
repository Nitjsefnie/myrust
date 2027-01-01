// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_table.cc (mysql_rm_table and what it calls).

//! DROP TABLE.

use super::{FN_IS_TMP, build_table_filename};
use crate::dd_sql_view::mark_referencing_views_invalid;
use crate::handler::{cannot_drop, ha_delete_table, table_storage_engine};
use crate::lock::{lock_fk_tables, lock_table_names};
use crate::sql_base::{LogTable, TemporaryTable, TemporaryTables, find_temporary_table, log_table};
use crate::table::{TableName, same_name, table_name};
use dd::{AbstractTable, DictionaryClient, Kind, Table, TableHidden};
use errors::*;
use handler::HTON_SUPPORTS_ATOMIC_DDL;
use parser::TableIdent;
use session::query_options::OPTION_NO_FOREIGN_KEY_CHECKS;
use session::{InternalErrorHandler, Reported, Severity, SqlCondition, Thd};
use std::sync::Arc;

/// How tables are dropped. A whole database takes the views along.
#[derive(Clone, Copy, Debug, Default)]
pub struct DropTables {
    pub if_exists: bool,
    /// DROP TEMPORARY TABLE
    pub drop_temporary: bool,
    pub drop_database: bool,
}

/// `Drop_table_error_handler`: what is wrong with a table that goes away does not matter.
struct DropTableErrorHandler;

impl InternalErrorHandler for DropTableErrorHandler {
    fn handle_condition(&mut self, condition: &mut SqlCondition) -> bool {
        matches!(condition.mysql_errno, ER_UNKNOWN_COLLATION | ER_PLUGIN_IS_NOT_LOADED)
    }
    fn as_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

/// DROP TABLE: `mysql_rm_table`.
pub fn mysql_rm_table(thd: &mut Thd, tables: &[TableIdent], how: DropTables) -> Result<(), Reported> {
    let mut names: Vec<TableName> = Vec::with_capacity(tables.len());
    for ident in tables {
        let name = table_name(thd, ident)?;
        if names.iter().any(|n| n.is(&name.db, &name.table_name)) {
            return Err(thd.my_error(ER_NONUNIQ_TABLE, &[(&name.table_name).into()]));
        }
        names.push(name);
    }
    if names.iter().filter_map(log_table).any(LogTable::is_enabled) {
        return Err(thd.my_error(ER_BAD_LOG_STATEMENT, &["DROP".into()]));
    }
    if !how.drop_temporary {
        let mut is_base = |t: &&TableName| find_temporary_table(thd, &t.db, &t.table_name).is_none();
        let base: Vec<TableName> = names.iter().filter(|t| is_base(t)).cloned().collect();
        lock_table_names(thd, &base, false, false)?;
        lock_fk_tables(thd, &base, Vec::new())?;
    }
    thd.push_internal_handler(Box::new(DropTableErrorHandler));
    let dropped = mysql_rm_table_no_locks(thd, &names, how);
    thd.pop_internal_handler();
    match dropped.and_then(|()| DictionaryClient::commit_modified_objects(thd)) {
        Ok(()) => thd.my_ok(0, 0, b""),
        Err(reported) => {
            DictionaryClient::rollback_modified_objects(thd);
            return Err(reported);
        }
    }
    Ok(())
}

/// `Drop_tables_ctx`: the tables by what is to be done with them.
#[derive(Default)]
struct DropTablesCtx {
    base_atomic: Vec<(TableName, Arc<Table>)>,
    base_non_atomic: Vec<(TableName, Arc<Table>)>,
    temporary: Vec<TableName>,
    nonexistent: Vec<TableName>,
    views: Vec<(TableName, u64)>,
}

/// `rm_table_sort_into_groups`
fn rm_table_sort_into_groups(thd: &mut Thd, tables: &[TableName], how: DropTables) -> Result<DropTablesCtx, Reported> {
    let mut ctx = DropTablesCtx::default();
    for table in tables {
        thd.check_killed()?;
        if !how.drop_database {
            if let Some(place) = find_temporary_table(thd, &table.db, &table.table_name) {
                // A statement around this one uses it.
                if thd.slot::<TemporaryTables>().tables[place].table.is_none() {
                    return Err(thd.my_error(ER_CANT_REOPEN_TABLE, &[(&table.table_name).into()]));
                }
                ctx.temporary.push(table.clone());
                continue;
            }
            if how.drop_temporary {
                ctx.nonexistent.push(table.clone());
                continue;
            }
        }
        match DictionaryClient::acquire_abstract_table(thd, &table.db, &table.table_name)? {
            Some(AbstractTable::Table(def)) => {
                let hton = table_storage_engine(thd, &def)?;
                if hton.flags() & HTON_SUPPORTS_ATOMIC_DDL != 0 {
                    ctx.base_atomic.push((table.clone(), def));
                } else {
                    ctx.base_non_atomic.push((table.clone(), def));
                }
            }
            Some(AbstractTable::View(view)) if how.drop_database => ctx.views.push((table.clone(), view.id)),
            _ => ctx.nonexistent.push(table.clone()),
        }
    }
    Ok(ctx)
}

/// `rm_table_check_fks`: no other table refers to one that goes away.
fn rm_table_check_fks(thd: &mut Thd, ctx: &DropTablesCtx, how: DropTables) -> Result<(), Reported> {
    if thd.variables.option_bits & OPTION_NO_FOREIGN_KEY_CHECKS != 0 {
        return Ok(());
    }
    for (table, _) in &ctx.base_atomic {
        for fk in DictionaryClient::fetch_foreign_key_parents(thd, &table.db, &table.table_name)? {
            let goes_too = if how.drop_database {
                same_name(&fk.child_schema_name, &table.db)
            } else {
                let mut dropped = ctx.base_atomic.iter();
                dropped.any(|(t, _)| t.is(&fk.child_schema_name, &fk.child_table_name))
            };
            if !goes_too {
                let args = [
                    (&table.table_name).into(),
                    (&fk.fk_name).into(),
                    (&fk.child_table_name).into(),
                ];
                return Err(thd.my_error(ER_FK_CANNOT_DROP_PARENT, &args));
            }
        }
    }
    Ok(())
}

/// `adjust_fk_children_for_parent_drop`: their foreign keys stay, without a parent key.
fn adjust_fk_children_for_parent_drop(thd: &mut Thd, table: &TableName) -> Result<(), Reported> {
    for parent in DictionaryClient::fetch_foreign_key_parents(thd, &table.db, &table.table_name)? {
        if table.is(&parent.child_schema_name, &parent.child_table_name) {
            continue;
        }
        let child = DictionaryClient::acquire_table(thd, &parent.child_schema_name, &parent.child_table_name)?;
        let Some(child) = child else {
            continue;
        };
        let mut child = Table::clone(&child);
        child.sort_constraints();
        for fk in &mut child.foreign_keys {
            if table.is(&fk.referenced_table_schema_name, &fk.referenced_table_name) {
                fk.unique_constraint_name.clear();
            }
        }
        DictionaryClient::update(thd, Arc::new(child));
    }
    Ok(())
}

/// `drop_base_table`
fn drop_base_table(thd: &mut Thd, table: &TableName, def: &Table, how: DropTables) -> Result<(), Reported> {
    thd.check_killed()?;
    if def.hidden == TableHidden::HiddenSe {
        let args = [(&table.db).into(), (&table.table_name).into()];
        return Err(thd.my_error(ER_NO_SUCH_TABLE, &args));
    }
    let hton = table_storage_engine(thd, def)?;
    let is_step = def.hidden == TableHidden::HiddenDdl;
    let flags = if is_step { FN_IS_TMP } else { 0 };
    let path = build_table_filename(&table.db, &table.table_name, "", flags);
    let deleted = ha_delete_table(thd, &hton, &path, &table.db, &table.table_name, def, !how.drop_database);
    match deleted {
        Err(HaError(libc::ENOENT) | HaError::NO_SUCH_TABLE) if how.if_exists => thd.da().reset_status(),
        Err(e) => return Err(cannot_drop(thd, e, &table.text())),
        Ok(()) => {}
    }
    adjust_fk_children_for_parent_drop(thd, table)?;
    DictionaryClient::drop(thd, Kind::AbstractTable, def.id);
    mark_referencing_views_invalid(thd, table, how.drop_database.then_some(&table.db))
}

/// `mysql_rm_table_no_locks`. The tables of engines whose changes cannot be taken back go first, each with a commit of
/// its own; the caller commits the others.
pub fn mysql_rm_table_no_locks(thd: &mut Thd, tables: &[TableName], how: DropTables) -> Result<(), Reported> {
    let ctx = rm_table_sort_into_groups(thd, tables, how)?;
    if !how.if_exists && !ctx.nonexistent.is_empty() {
        let names: Vec<String> = ctx.nonexistent.iter().map(TableName::text).collect();
        return Err(thd.my_error(ER_BAD_TABLE_ERROR, &[(&names.join(",")).into()]));
    }
    rm_table_check_fks(thd, &ctx, how)?;
    for table in &ctx.nonexistent {
        thd.push_warning(Severity::Note, ER_BAD_TABLE_ERROR, &[(&table.text()).into()]);
    }
    for (table, def) in &ctx.base_non_atomic {
        drop_base_table(thd, table, def, how)?;
        DictionaryClient::commit_modified_objects(thd)?;
    }
    for (table, def) in &ctx.base_atomic {
        drop_base_table(thd, table, def, how)?;
    }
    for (view, id) in &ctx.views {
        DictionaryClient::drop(thd, Kind::AbstractTable, *id);
        mark_referencing_views_invalid(thd, view, Some(&view.db))?;
    }
    for table in &ctx.temporary {
        drop_temporary_table(thd, table);
    }
    Ok(())
}

/// `close_temporary_tables`: the session ends, or begins anew.
pub fn close_temporary_tables(thd: &mut Thd) {
    while let Some(table) = thd.slot::<TemporaryTables>().tables.first() {
        let name = TableName {
            db: table.share.db.clone(),
            table_name: table.share.table_name.clone(),
        };
        drop_temporary_table(thd, &name);
    }
}

/// `drop_temporary_table`, `close_temporary`: a session's own table, which no dictionary knows.
pub(super) fn drop_temporary_table(thd: &mut Thd, table: &TableName) {
    let Some(place) = find_temporary_table(thd, &table.db, &table.table_name) else {
        return;
    };
    let temporary = thd.slot::<TemporaryTables>().tables.remove(place);
    delete_temporary_table(thd, temporary);
}

/// `close_temporary_table` of one that is in no list, with `delete_table`
pub(super) fn delete_temporary_table(thd: &mut Thd, mut temporary: TemporaryTable) {
    if let Some(open) = &mut temporary.table {
        let _ = open.close();
    }
    let share = temporary.share;
    let hton = share.db_type.clone();
    if hton
        .delete_table(thd, &share.normalized_path, &temporary.tmp_table_def)
        .is_err()
    {
        let error = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        let path = share.normalized_path.as_str();
        error_log::log_err!(error_log::WARNING_LEVEL, ER_FAILED_TO_REMOVE_TEMP_TABLE, path, error);
    }
}
