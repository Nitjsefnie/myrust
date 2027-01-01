// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_base.cc (Locked_tables_list, open_table under LOCK TABLES), sql/sql_parse.cc
// (SQLCOM_LOCK_TABLES, SQLCOM_UNLOCK_TABLES), sql/sql_yacc.yy (table_lock).

//! LOCK TABLES: the tables stay open and locked between the statements, which may use no others.

use crate::lock::table_lock;
use crate::mdl::{MdlContext, MdlDuration, MdlKey};
use crate::prelocking::{self, address_of};
use crate::sql_base::{close_table, find_temporary_table, get_table_category, tdc_remove_table};
use crate::sql_insert::lock_type;
use crate::sql_parse::Command;
use crate::table::{TableName, table_name};
use crate::thread_tables::{close_thread_tables, forget_used_tables, lock_tables, open_tables};
use errors::*;
use handler::{ExternalLock, HA_CAN_EXPORT, HaExtra, MdlType, Table, TableCategory, ThrLockType};
use item::{Items, OpenTables};
use parser::{LockOption, Statement, TableIdent, TableLock};
use query::{Lex, NewTable, Resolver, same_table_name};
use session::query_options::OPTION_TABLE_LOCK;
use session::{Reported, Slot, Sqlcom, Thd};
use std::sync::Arc;

/// A table of the list. It is closed, with its lock, when the list is.
struct LockedTable {
    name: TableName,
    alias: Arc<[u8]>,
    ident: TableIdent,
    option: LockOption,
    key: MdlKey,
    is_write: bool,
    /// While a statement has it, its address.
    table: Result<Box<Table>, usize>,
}

/// `Locked_tables_list`
#[derive(Default)]
pub struct LockedTables {
    tables: Vec<LockedTable>,
    /// The names of views, whose tables are in the list.
    views: Vec<MdlKey>,
    /// More tables are being locked: these are opened as without the mode.
    in_lock_tables: bool,
}

impl Slot for LockedTables {}

/// `locked_tables_mode == LTM_LOCK_TABLES`
pub fn is_under_lock_tables(thd: &mut Thd) -> bool {
    let locked = thd.slot::<LockedTables>();
    !(locked.tables.is_empty() && locked.views.is_empty())
}

/// `open_table` under LOCK TABLES: the table that was locked under this alias. `None`:
/// there is no such mode, or it does not matter for this table.
pub fn take(thd: &mut Thd, name: &TableName, alias: &[u8], is_write: bool) -> Result<Option<Box<Table>>, Reported> {
    let in_lock_tables = thd.slot::<LockedTables>().in_lock_tables;
    if !is_under_lock_tables(thd) || in_lock_tables || find_temporary_table(thd, &name.db, &name.table_name).is_some() {
        return Ok(None);
    }
    let category = get_table_category(&name.db, &name.table_name);
    if matches!(category, TableCategory::Information | TableCategory::Performance) {
        return Ok(None);
    }
    let tables = &mut thd.slot::<LockedTables>().tables;
    let fits = |t: &&mut LockedTable| {
        let is_it = t.name.db == name.db && t.name.table_name == name.table_name;
        is_it && same_table_name(&t.alias, alias) && t.table.is_ok()
    };
    // The lock that comes nearest to what is wanted.
    let mut fitting: Vec<_> = tables.iter_mut().filter(fits).collect();
    fitting.sort_by_key(|t| t.is_write != is_write);
    match fitting.first_mut() {
        Some(t) => {
            let user = t.table.as_ref().map_or(0, |table| address_of(table));
            Ok(std::mem::replace(&mut t.table, Err(user)).ok())
        }
        None => {
            // A view that was locked is opened anew; its tables are in the list.
            let key = table_lock(&name.db, &name.table_name, MdlType::Shared, MdlDuration::Explicit).key;
            match thd.slot::<LockedTables>().views.contains(&key) {
                true => Ok(None),
                false => Err(thd.my_error(ER_TABLE_NOT_LOCKED, &[alias.into()])),
            }
        }
    }
}

/// A table whose definition alone is read has to be among those that LOCK TABLES has locked, if there are any.
pub fn check_is_locked(thd: &mut Thd, name: &TableName) -> Result<(), Reported> {
    let mut locked = thd.slot::<LockedTables>().tables.iter();
    let is_it = locked.any(|t| t.name.db == name.db && t.name.table_name == name.table_name);
    // `close_for_ddl` has emptied the list of what the statement changes, maybe of all.
    match is_it || !thd.under_lock_tables {
        true => Ok(()),
        false => Err(thd.my_error(ER_TABLE_NOT_LOCKED, &[(&name.table_name).into()])),
    }
}

/// `check_lock_and_start_stmt`: a table that the statement changes has to be locked for that.
pub fn check_lock(thd: &mut Thd, table: &Table, alias: &[u8]) -> Result<(), Reported> {
    let user = address_of(table);
    let tables = &thd.slot::<LockedTables>().tables;
    let is_it = |t: &&LockedTable| matches!(t.table, Err(taken) if taken == user);
    match tables.iter().find(is_it) {
        Some(t) if !t.is_write => Err(thd.my_error(ER_TABLE_NOT_LOCKED_FOR_WRITE, &[alias.into()])),
        _ => Ok(()),
    }
}

/// Whether a table of the statement is one that LOCK TABLES has locked already.
pub fn is_locked(thd: &mut Thd, table: &Table) -> bool {
    if !thd.under_lock_tables {
        return false;
    }
    let user = address_of(table);
    let tables = &thd.slot::<LockedTables>().tables;
    tables.iter().any(|t| matches!(t.table, Err(taken) if taken == user))
}

/// The statement is done with the table. Gives it back if it is none of the list.
pub fn give_back(thd: &mut Thd, mut table: Box<Table>) -> Option<Box<Table>> {
    if !thd.under_lock_tables {
        return Some(table);
    }
    let user = address_of(&table);
    let tables = &mut thd.slot::<LockedTables>().tables;
    let Some(locked) = tables
        .iter_mut()
        .find(|t| matches!(t.table, Err(taken) if taken == user))
    else {
        return Some(table);
    };
    let _ = table.ha_reset();
    table.reset();
    locked.table = Ok(table);
    None
}

/// Unlocks and closes a table, and lets go of its name.
fn close(thd: &mut Thd, locked: LockedTable) {
    if let Ok(mut table) = locked.table {
        if let Some(lock) = table.file.store_lock(thd, ThrLockType::Ignore) {
            lock.unlock();
        }
        let _ = table.ha_external_lock(thd, ExternalLock::Unlock);
        close_table(thd, table);
    }
    MdlContext::release_explicit_lock(thd, &locked.key);
}

/// `unlock_locked_tables`
pub fn unlock_locked_tables(thd: &mut Thd) {
    for table in std::mem::take(&mut thd.slot::<LockedTables>().tables) {
        close(thd, table);
    }
    for view in std::mem::take(&mut thd.slot::<LockedTables>().views) {
        MdlContext::release_explicit_lock(thd, &view);
    }
    thd.under_lock_tables = false;
    thd.variables.option_bits &= !OPTION_TABLE_LOCK;
}

fn mdl_type(option: LockOption) -> MdlType {
    match option {
        LockOption::Read => MdlType::SharedRead,
        LockOption::ReadNoInsert => MdlType::SharedReadOnly,
        _ => MdlType::SharedNoReadWrite,
    }
}

/// LOCK TABLES. The caller has committed.
pub fn execute(command: Command, tables: Vec<TableLock>) -> Result<(), Reported> {
    let thd = command.thd;
    lock(thd, tables, true, false)?;
    thd.variables.option_bits |= OPTION_TABLE_LOCK;
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// UNLOCK TABLES. The caller has committed if tables were locked.
pub fn unlock(command: Command) -> Result<(), Reported> {
    unlock_locked_tables(command.thd);
    crate::global_read_lock::unlock_global_read_lock(command.thd);
    command.thd.my_ok(0, 0, b"");
    Ok(())
}

/// `flush_tables_with_read_lock`: the tables are written out, opened anew, and locked as LOCK TABLES ... READ does it.
pub fn flush_and_lock(thd: &mut Thd, tables: &[TableIdent]) -> Result<(), Reported> {
    for ident in tables {
        let name = table_name(thd, ident)?;
        tdc_remove_table(&name.db, &name.table_name);
    }
    lock_for_reading(thd, tables)
}

fn lock_for_reading(thd: &mut Thd, tables: &[TableIdent]) -> Result<(), Reported> {
    let lock_one = |ident: &TableIdent| TableLock {
        table_ident: ident.clone(),
        opt_table_alias: None,
        lock_option: LockOption::ReadNoInsert,
    };
    lock(thd, tables.iter().map(lock_one).collect(), true, true)?;
    thd.variables.option_bits |= OPTION_TABLE_LOCK;
    Ok(())
}

/// `flush_tables_for_export`
pub fn flush_tables_for_export(thd: &mut Thd, tables: &[TableIdent]) -> Result<(), Reported> {
    lock_for_reading(thd, tables)?;
    let mut locked = std::mem::take(&mut thd.slot::<LockedTables>().tables);
    let mut done = Ok(());
    let can_export = |thd: &Thd, t: &Table| t.file.table_flags(thd) & HA_CAN_EXPORT != 0;
    for table in locked.iter_mut().filter_map(|t| t.table.as_mut().ok()) {
        if !can_export(thd, table) {
            done = Err(thd.my_error(ER_ILLEGAL_HA, &[(&table.share.table_name).into()]));
            break;
        }
    }
    for table in locked.iter_mut().filter_map(|t| t.table.as_mut().ok()) {
        if done.is_ok()
            && let Err(e) = table.file.extra(HaExtra::Export)
        {
            done = Err(table.print_error(thd, e));
        }
    }
    thd.slot::<LockedTables>().tables = locked;
    if done.is_err() {
        unlock_locked_tables(thd);
    }
    done
}

/// `lock_tables_open_and_lock_tables`: adds tables to the list. `is_base_table`: neither a view nor a temporary table is meant.
fn lock(thd: &mut Thd, tables: Vec<TableLock>, unlocks: bool, is_base_table: bool) -> Result<(), Reported> {
    let (mut items, mut open) = (Items::default(), OpenTables::default());
    let mut lex = Lex {
        sql_command: Sqlcom::LockTables,
        ..Default::default()
    };
    let mut r = Resolver {
        thd,
        items: &mut items,
        tables: &mut open,
        lex: &mut lex,
    };
    let block = r.new_top_level_query()?;
    let mut wanted = Vec::new();
    for lock in tables {
        let name = table_name(r.thd, &lock.table_ident)?;
        let alias = lock.opt_table_alias.as_ref().map(|a| a.as_bytes().into());
        let is_write = !matches!(lock.lock_option, LockOption::Read | LockOption::ReadNoInsert);
        let new = NewTable {
            name: Some(lock.table_ident.clone()),
            alias,
            lock_type: lock_type(lock.lock_option),
            mdl_type: mdl_type(lock.lock_option),
            updating: is_write,
            ..Default::default()
        };
        let id = r.add_table_to_list(block, new)?;
        r.lex[id].is_base_table = is_base_table;
        let alias = r.lex[id].alias.clone();
        wanted.push((name, alias, lock, is_write));
    }
    if unlocks {
        unlock_locked_tables(r.thd);
    }
    r.thd.slot::<LockedTables>().in_lock_tables = true;
    let mut keys = Vec::new();
    let done = lock_names(&mut r, &wanted, &mut keys)
        .and_then(|()| open_tables(&mut r))
        .and_then(|()| lock_tables(&mut r));
    r.thd.slot::<LockedTables>().in_lock_tables = false;
    if done.is_err() {
        close_thread_tables(r.thd, r.tables);
        for key in &keys {
            MdlContext::release_explicit_lock(r.thd, key);
        }
        return done;
    }
    // The tables that were named, those of the views among them, and what the triggers and functions of all of them use.
    let mut open = Vec::new();
    for &t in &r.lex.query_tables {
        let Some(table) = r.tables.tables[t.0 as usize].take() else {
            continue;
        };
        let t = &r.lex[t];
        let text = |name: &[u8]| String::from_utf8_lossy(name).into_owned();
        let name = TableName {
            db: text(&t.db),
            table_name: text(&t.table_name),
        };
        open.push((
            name,
            t.alias.clone(),
            t.lock_type >= ThrLockType::WriteAllowWrite,
            table,
        ));
    }
    forget_used_tables(r.thd);
    open.extend(prelocking::take_all(r.thd));
    let mut keys: Vec<_> = wanted.iter().zip(keys).collect();
    for (name, alias, is_write, table) in open {
        let same = |((of, as_, ..), _): &(&Wanted, MdlKey)| {
            (&of.db, &of.table_name, as_) == (&name.db, &name.table_name, &alias)
        };
        let (option, key) = match keys.iter().position(same) {
            Some(i) => {
                let ((.., lock, _), key) = keys.remove(i);
                (lock.lock_option, key)
            }
            None => {
                let option = match is_write {
                    true => LockOption::WriteDefault,
                    false => LockOption::Read,
                };
                let type_ = mdl_type(option);
                let request = table_lock(&name.db, &name.table_name, type_, MdlDuration::Explicit);
                // The statement holds the name already.
                MdlContext::acquire_lock(r.thd, &request)?;
                (option, request.key.clone())
            }
        };
        let ident = TableIdent {
            db: Some(name.db.as_str().into()),
            table: name.table_name.as_str().into(),
        };
        r.thd.slot::<LockedTables>().tables.push(LockedTable {
            name,
            alias,
            ident,
            option,
            key,
            is_write,
            table: Ok(table),
        });
    }
    r.thd.under_lock_tables = true;
    let views = keys.into_iter().map(|(_, key)| key);
    r.thd.slot::<LockedTables>().views.extend(views);
    Ok(())
}

type Wanted = (TableName, Arc<[u8]>, TableLock, bool);

/// The names are locked for longer than a transaction.
fn lock_names(r: &mut Resolver, wanted: &[Wanted], keys: &mut Vec<MdlKey>) -> Result<(), Reported> {
    for (name, _, lock, _) in wanted {
        let request = table_lock(
            &name.db,
            &name.table_name,
            mdl_type(lock.lock_option),
            MdlDuration::Explicit,
        );
        MdlContext::acquire_lock(r.thd, &request)?;
        keys.push(request.key.clone());
    }
    Ok(())
}

/// The tables that a statement of DDL makes, changes or drops.
pub fn tables_of_ddl(statement: &Statement) -> Vec<TableIdent> {
    match statement {
        Statement::CreateTable(s) if s.table_type != parser::TableType::Temporary => vec![s.table_name.clone()],
        Statement::AlterTable(s) => vec![s.table_name.clone()],
        Statement::CreateIndex(s) => vec![s.table_ident.clone()],
        Statement::DropIndex(s) => vec![s.table_ident.clone()],
        Statement::TruncateTable(table) => vec![(**table).clone()],
        Statement::DropTable {
            tables,
            drop_temporary: false,
            ..
        } => tables.clone(),
        Statement::RenameTable(pairs) => pairs.iter().map(|(from, _)| from.clone()).collect(),
        _ => Vec::new(),
    }
}

/// `is_dd_table_access_allowed` for DDL: nobody but the server makes, changes or drops its tables; ALTER TABLE may have InnoDB's own.
pub fn check_dd_tables(thd: &mut Thd, statement: &Statement) -> Result<(), Reported> {
    if thd.is_bootstrap_system_thread() {
        return Ok(());
    }
    for ident in tables_of_ddl(statement) {
        let name = table_name(thd, &ident)?;
        let is_own =
            name.db == dd::bootstrapper::MYSQL_SCHEMA_NAME && dd::tables::find_table(&name.table_name).is_some();
        let is_dictionary = crate::system_tables::is_dd_table(&name.db, &name.table_name);
        if is_own && (is_dictionary || !matches!(statement, Statement::AlterTable(_))) {
            let kind = if is_dictionary {
                "data dictionary table"
            } else {
                "system table"
            };
            let args = [kind.into(), (&name.db).into(), (&name.table_name).into()];
            return Err(thd.my_error(ER_NO_SYSTEM_TABLE_ACCESS, &args));
        }
    }
    Ok(())
}

/// What DDL finds under LOCK TABLES: the tables have to be locked for writing. They are closed for it; `reopen` gets them again.
pub fn before_ddl(thd: &mut Thd, statement: &Statement) -> Result<Vec<TableLock>, Reported> {
    if !is_under_lock_tables(thd) {
        return Ok(Vec::new());
    }
    if matches!(statement, Statement::DropDatabase { .. }) {
        return Err(thd.my_error(ER_LOCK_OR_ACTIVE_TRANSACTION, &[]));
    }
    let tables = tables_of_ddl(statement);
    let names: Result<Vec<_>, _> = tables.iter().map(|ident| table_name(thd, ident)).collect();
    close_for_ddl(thd, names?)
}

/// The tables of the list, if each is locked for writing.
pub fn all_locked_for_write(thd: &mut Thd) -> Result<Vec<TableName>, Reported> {
    let tables = &thd.slot::<LockedTables>().tables;
    if let Some(t) = tables.iter().rev().find(|t| !t.is_write) {
        let name = t.name.table_name.clone();
        return Err(thd.my_error(ER_TABLE_NOT_LOCKED_FOR_WRITE, &[(&name).into()]));
    }
    Ok(tables.iter().map(|t| t.name.clone()).collect())
}

/// `find_table_for_mdl_upgrade` and `close_all_tables_for_name`, for the tables that DDL changes.
pub fn close_for_ddl(thd: &mut Thd, tables: Vec<TableName>) -> Result<Vec<TableLock>, Reported> {
    if !is_under_lock_tables(thd) {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    for name in tables {
        if find_temporary_table(thd, &name.db, &name.table_name).is_some() {
            continue;
        }
        let same = |t: &LockedTable| t.name.db == name.db && t.name.table_name == name.table_name;
        let locked = &thd.slot::<LockedTables>().tables;
        let code = match locked.iter().find(|t| same(t)) {
            None => ER_TABLE_NOT_LOCKED,
            Some(t) if !t.is_write => ER_TABLE_NOT_LOCKED_FOR_WRITE,
            Some(_) => {
                names.push(name);
                continue;
            }
        };
        return Err(thd.my_error(code, &[(&name.table_name).into()]));
    }
    // While the table is still locked: who waits for it with a HANDLER of its own on it is a deadlock then, and gives way.
    let exclusive = |name: &TableName| {
        let (x, transaction) = (MdlType::Exclusive, MdlDuration::Transaction);
        table_lock(&name.db, &name.table_name, x, transaction)
    };
    MdlContext::acquire_locks(thd, names.iter().map(exclusive).collect())?;
    let mut closed = Vec::new();
    for name in names {
        let tables = &mut thd.slot::<LockedTables>().tables;
        let is_it = |t: &mut LockedTable| t.name.db == name.db && t.name.table_name == name.table_name;
        for table in tables.extract_if(.., is_it).collect::<Vec<_>>() {
            closed.push(TableLock {
                table_ident: table.ident.clone(),
                opt_table_alias: Some(parser::LexString::new(&table.alias)),
                lock_option: table.option,
            });
            close(thd, table);
        }
    }
    Ok(closed)
}

/// `reopen_tables`: those that are still there. Their errors are not those of the statement.
pub fn reopen(thd: &mut Thd, closed: Vec<TableLock>, renamed: &[(TableIdent, TableIdent)]) {
    for mut lock_ in closed {
        let new_name = renamed.iter().find(|(from, _)| from.table == lock_.table_ident.table);
        if let Some((from, to)) = new_name {
            if lock_.opt_table_alias.as_ref() == Some(&from.table) {
                lock_.opt_table_alias = Some(to.table.clone());
            }
            lock_.table_ident = to.clone();
        }
        let Ok(name) = table_name(thd, &lock_.table_ident) else {
            continue;
        };
        if crate::sql_table::table_exists(thd, &name, false).unwrap_or(false) {
            let _ = lock(thd, vec![lock_], false, false);
        }
    }
}
