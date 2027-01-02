// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_table.cc (mysql_rm_table and what it calls).

//! DROP TABLE.

use super::{FN_IS_TMP, build_table_filename};
use crate::dd_sql_view::mark_referencing_views_invalid;
use crate::handler::{cannot_drop, ha_delete_table, table_storage_engine};
use crate::lock::{lock_fk_tables, lock_table_names};
use crate::sql_base::{LogTable, TemporaryTable, TemporaryTables, find_temporary_table, log_table};
use crate::statement_log::{DropQuery, logs_temporary, write_drop, write_drop_at_end};
use crate::table::{TableName, same_name, table_name};
use crate::transaction::{commit_dictionary, commit_log, trans_commit_implicit, trans_commit_stmt};
use binlog::rpl_gtid_state;
use binlog_event::gtid::GtidSpecification;
use dd::{AbstractTable, DictionaryClient, Kind, Table, TableHidden};
use errors::*;
use handler::{HTON_SUPPORTS_ATOMIC_DDL, TmpTableType};
use parser::TableIdent;
use session::query_options::OPTION_NO_FOREIGN_KEY_CHECKS;
use session::{DROPPED_TEMP_TABLE, InternalErrorHandler, Reported, Severity, SqlCondition, Thd};
use std::sync::Arc;

/// How tables are dropped. A whole database takes the views along.
#[derive(Clone, Copy, Debug, Default)]
pub struct DropTables<'a> {
    pub if_exists: bool,
    /// DROP TEMPORARY TABLE
    pub drop_temporary: bool,
    pub drop_database: bool,
    /// The database whose directory goes, too
    pub directory_of: Option<&'a str>,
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
    crate::xa::check_xa_idle(thd)?;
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
    thd.thread_specific_used |= how.drop_temporary;
    if !how.drop_temporary {
        let mut is_base = |t: &&TableName| find_temporary_table(thd, &t.db, &t.table_name).is_none();
        let base: Vec<TableName> = names.iter().filter(|t| is_base(t)).cloned().collect();
        lock_table_names(thd, &base, false, false)?;
        lock_fk_tables(thd, &base, Vec::new())?;
    }
    thd.push_internal_handler(Box::new(DropTableErrorHandler));
    let dropped = mysql_rm_table_no_locks(thd, &names, how).map(|_| ());
    thd.pop_internal_handler();
    match dropped.and_then(|()| commit_dictionary(thd)) {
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
    /// Those of engines without transactions, and those of engines with them; each with whether the log hears of it
    temporary: [Vec<(TableName, bool)>; 2],
    nonexistent: Vec<TableName>,
    views: Vec<(TableName, u64)>,
}

impl DropTablesCtx {
    fn temporary_to_binlog(&self, trans: bool) -> Vec<&TableName> {
        let tables = self.temporary[usize::from(trans)].iter();
        tables.filter(|(_, logged)| *logged).map(|(table, _)| table).collect()
    }

    /// `rm_table_eval_gtid_and_table_groups_state`, `GTID_MANY_TABLE_GROUPS`: one GTID is given for what would stand in the log as several statements. Then
    /// one tells of all, at the end.
    fn has_gtid_many_table_groups(&self, thd: &mut Thd, how: DropTables) -> Result<bool, Reported> {
        if !matches!(thd.gtid_next, GtidSpecification::Assigned(_)) {
            return Ok(false);
        }
        let others = !self.base_atomic.is_empty() || !self.nonexistent.is_empty();
        if how.drop_database {
            return Ok(!self.base_non_atomic.is_empty());
        }
        let has_base = !how.drop_temporary && (others || !self.base_non_atomic.is_empty());
        let groups = [false, true].map(|trans| !self.temporary_to_binlog(trans).is_empty());
        if usize::from(has_base) + groups.iter().filter(|g| **g).count() > 1 {
            return Err(thd.my_error(ER_GTID_UNSAFE_BINLOG_SPLITTABLE_STATEMENT_AND_ASSIGNED_GTID, &[]));
        }
        Ok(self.base_non_atomic.len() + usize::from(others) > 1)
    }
}

/// `rm_table_sort_into_groups`
fn rm_table_sort_into_groups(thd: &mut Thd, tables: &[TableName], how: DropTables) -> Result<DropTablesCtx, Reported> {
    let mut ctx = DropTablesCtx::default();
    for table in tables {
        thd.check_killed()?;
        if !how.drop_database {
            if let Some(place) = find_temporary_table(thd, &table.db, &table.table_name) {
                // A statement around this one uses it.
                let found = &thd.slot::<TemporaryTables>().tables[place];
                if found.table.is_none() {
                    return Err(thd.my_error(ER_CANT_REOPEN_TABLE, &[(&table.table_name).into()]));
                }
                let trans = found.share.tmp_table == TmpTableType::Transactional;
                ctx.temporary[usize::from(trans)].push((table.clone(), found.binlog_drop));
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

/// `mysql_rm_table_no_locks`. The tables of engines whose changes cannot be taken back go first, each with a commit and a
/// statement in the log of its own; the caller commits the others. Tells whether an engine sees to the directory of the database.
pub fn mysql_rm_table_no_locks(thd: &mut Thd, tables: &[TableName], how: DropTables) -> Result<bool, Reported> {
    let ctx = rm_table_sort_into_groups(thd, tables, how)?;
    if !how.if_exists && !ctx.nonexistent.is_empty() {
        let names: Vec<String> = ctx.nonexistent.iter().map(TableName::text).collect();
        return Err(thd.my_error(ER_BAD_TABLE_ERROR, &[(&names.join(",")).into()]));
    }
    rm_table_check_fks(thd, &ctx, how)?;
    for table in &ctx.nonexistent {
        thd.push_warning(Severity::Note, ER_BAD_TABLE_ERROR, &[(&table.text()).into()]);
    }
    let at_end = ctx.has_gtid_many_table_groups(thd, how)?;
    let single = ctx.base_non_atomic.len() == 1 && ctx.base_atomic.is_empty() && ctx.nonexistent.is_empty();
    let query = DropQuery {
        if_exists: how.if_exists,
        ..DropQuery::default()
    };
    for (i, (table, def)) in ctx.base_non_atomic.iter().enumerate() {
        if let Err(reported) = drop_base_table(thd, table, def, how) {
            if at_end && !how.drop_database && i > 0 {
                // What is gone is gone, and the GTID stands for it.
                let gone: Vec<_> = ctx.base_non_atomic[..i].iter().map(|(table, _)| table).collect();
                let _ = write_drop(thd, query, &gone).and_then(|()| commit_log(thd));
            }
            return Err(reported);
        }
        DictionaryClient::commit_modified_objects(thd)?;
        if at_end {
            continue;
        }
        let of_database = how.drop_database.then_some(&table.db[..]);
        write_drop(thd, DropQuery { of_database, ..query }, &[table])?;
        if !single || how.drop_database {
            commit_log(thd)?;
        }
    }
    // Behind the commits above, which are not the last, and before the tables, whose files have to go first.
    let is_logged = match how.directory_of {
        Some(db) => crate::sql_db::ha_log_ddl_schema(thd, db, true)?,
        None => false,
    };
    for (table, def) in &ctx.base_atomic {
        drop_base_table(thd, table, def, how)?;
    }
    if !how.drop_database && !how.drop_temporary {
        let mut tables = Vec::new();
        if at_end {
            tables.extend(ctx.base_non_atomic.iter().map(|(table, _)| table));
        }
        tables.extend(ctx.base_atomic.iter().map(|(table, _)| table));
        tables.extend(&ctx.nonexistent);
        if !tables.is_empty() {
            let using_trans = !ctx.base_atomic.is_empty();
            write_drop(thd, DropQuery { using_trans, ..query }, &tables)?;
            if !at_end && ctx.temporary.iter().any(|t| !t.is_empty()) {
                // What is said of temporary tables stands behind it, as statements of their own.
                trans_commit_stmt(thd)?;
                trans_commit_implicit(thd)?;
            }
        }
    }
    for (view, id) in &ctx.views {
        DictionaryClient::drop(thd, Kind::AbstractTable, *id);
        mark_referencing_views_invalid(thd, view, Some(&view.db))?;
    }
    for trans in [false, true] {
        drop_temporary_tables(thd, &ctx, trans, how)?;
    }
    Ok(is_logged)
}

/// Temporary tables go last, since that cannot fail; those of each kind with a statement in the log.
fn drop_temporary_tables(thd: &mut Thd, ctx: &DropTablesCtx, trans: bool, how: DropTables) -> Result<(), Reported> {
    for (table, _) in &ctx.temporary[usize::from(trans)] {
        drop_temporary_table(thd, table);
        thd.temp_tables_stmt |= DROPPED_TEMP_TABLE;
    }
    let mut tables = ctx.temporary_to_binlog(trans);
    if how.drop_temporary && logs_temporary(thd) && (trans == ctx.temporary[0].is_empty()) {
        tables.extend(&ctx.nonexistent);
    }
    if tables.is_empty() {
        return Ok(());
    }
    let no_db = match thd.db().cloned().filter(|_| how.if_exists) {
        Some(db) => DictionaryClient::acquire_schema(thd, &String::from_utf8_lossy(&db))?.is_none(),
        None => false,
    };
    let query = DropQuery {
        temporary: true,
        if_exists: how.if_exists,
        using_trans: trans && how.drop_temporary,
        no_db,
        of_database: None,
    };
    write_drop(thd, query, &tables)?;
    if matches!(thd.gtid_next, GtidSpecification::Assigned(_)) || thd.in_active_multi_stmt_transaction() {
        return Ok(());
    }
    commit_log(thd)
}

/// `close_temporary_tables`: the session ends, or begins anew.
pub fn close_temporary_tables(thd: &mut Thd) {
    // Each run of tables of one database is told of together, those of engines with transactions first.
    let mut runs: Vec<(String, [Vec<String>; 2])> = Vec::new();
    for table in &thd.slot::<TemporaryTables>().tables {
        if runs.last().is_none_or(|(db, _)| *db != table.share.db) {
            runs.push((table.share.db.clone(), Default::default()));
        }
        if let (true, Some((_, logged))) = (table.binlog_drop, runs.last_mut()) {
            let kind = usize::from(table.share.tmp_table != TmpTableType::Transactional);
            logged[kind].push(table.share.table_name.clone());
        }
    }
    while let Some(table) = thd.slot::<TemporaryTables>().tables.first() {
        let name = TableName {
            db: table.share.db.clone(),
            table_name: table.share.table_name.clone(),
        };
        drop_temporary_table(thd, &name);
    }
    for (db, logged) in runs {
        for tables in logged.iter().filter(|tables| !tables.is_empty()) {
            rpl_gtid_state::update_on_end(thd, false);
            thd.gtid_next = GtidSpecification::default();
            write_drop_at_end(thd, &db, tables);
        }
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
