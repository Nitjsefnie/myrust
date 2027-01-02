// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_base.cc (open_tables, lock_tables, close_thread_tables, unique_table), sql/lock.cc.

//! The tables of a statement: all opened before it is resolved, locked before it runs, and given back after it.

use crate::auth::precheck;
use crate::decide_logging_format::decide_logging_format;
use crate::global_read_lock;
use crate::lock::check_readonly;
use crate::lock_tables;
use crate::prelocking::{self, Prelocked};
use crate::sql_base::{OpenedTable, TemporaryTables, close_table, find_temporary_table, open_base_table, open_table};
use crate::sql_foreign_key_constraint::close_fk_tables;
use crate::sql_handler::{alias_of, mysql_ha_flush};
use crate::sql_trigger::{TRG_DELETE, TRG_INSERT, TRG_UPDATE};
use crate::sql_view::open_view;
use crate::system_tables;
use crate::table::TableName;
use crate::xa::check_xa_idle;
use errors::{
    ER_CANT_LOCK_LOG_TABLE, ER_CANT_REOPEN_TABLE, ER_CANT_UPDATE_USED_TABLE_IN_SF_OR_TRG, ER_LOCK_ABORTED,
    ER_LOCK_DEADLOCK, ER_LOCK_WAIT_TIMEOUT, ER_NO_SYSTEM_TABLE_ACCESS, ER_PARTITION_CLAUSE_ON_NONPARTITIONED,
    ER_UNKNOWN_PARTITION, ER_UPDATE_TABLE_USED, ER_WRONG_LOCK_OF_SYSTEM_TABLE, ER_WRONG_OBJECT,
};
use handler::{ExternalLock, MdlType, Table, TableCategory, ThrLockResult, ThrLockType, TmpTableType, thr_multi_lock};
use item::{OpenTables, QueryBlockId, TableId};
use query::{Lex, Resolver, TableRef, view_error_handler};
use session::{GLOBAL, Reported, Slot, Sqlcom, Thd};

/// The base tables that the statement names, in its order.
fn base_tables(lex: &Lex) -> Vec<TableId> {
    lex.query_tables
        .iter()
        .copied()
        .filter(|&t| is_wanted(lex, t))
        .collect()
}

pub fn is_wanted(lex: &Lex, t: TableId) -> bool {
    lex[t].is_base_table() && lex[t].common_table_expr.is_none()
}

/// A table that the view needs and that is not there makes the view invalid, whose name alone is told.
fn open_table_of_view(
    resolver: &mut Resolver,
    view: TableId,
    name: &TableName,
    mdl_type: MdlType,
) -> Result<OpenedTable, Reported> {
    let handler = view_error_handler(resolver.thd, resolver.lex, view);
    let thd = &mut *resolver.thd;
    if resolver.lex.sql_command != Sqlcom::ShowCreate {
        thd.push_internal_handler(handler);
        let opened = open_base_table(thd, name, mdl_type);
        thd.pop_internal_handler();
        return opened;
    }
    open_base_table(thd, name, mdl_type)
}

/// `deny_updates_if_read_only_option`: a statement that may change a table is refused, whether it would change a row or not.
fn deny_updates_if_read_only(r: &mut Resolver) -> Result<(), Reported> {
    use Sqlcom::{Delete, DeleteMulti, Insert, InsertSelect, Load, Replace, ReplaceSelect, Update};
    let changes = [
        Insert,
        InsertSelect,
        Replace,
        ReplaceSelect,
        Update,
        Delete,
        DeleteMulti,
        Load,
    ];
    if !GLOBAL.read_only.get() || !changes.contains(&r.lex.sql_command) {
        return Ok(());
    }
    for t in r.lex.query_tables.clone() {
        let text = |name: &[u8]| String::from_utf8_lossy(name).into_owned();
        let (db, name) = (text(&r.lex[t].db), text(&r.lex[t].table_name));
        let is_written = r.lex[t].lock_type >= ThrLockType::WriteAllowWrite;
        if is_written && find_temporary_table(r.thd, &db, &name).is_none() {
            check_readonly(r.thd)?;
        }
    }
    Ok(())
}

/// A statement that reads one table and changes another asks for the lock that `FLUSH TABLES WITH READ LOCK` keeps back before it has any
/// of them open, since that one waits for open tables: MySQL finds the circle, closes the tables and opens them again.
fn protect_first(r: &mut Resolver) -> Result<(), Reported> {
    if r.lex.query_tables.len() < 2 || r.thd.under_lock_tables || r.thd.tx_read_only {
        return Ok(());
    }
    for &t in &r.lex.query_tables {
        let table = &r.lex[t];
        if table.mdl_type < MdlType::SharedWrite || table.mdl_type == MdlType::SharedReadOnly || !is_wanted(r.lex, t) {
            continue;
        }
        let text = |name: &[u8]| String::from_utf8_lossy(name).into_owned();
        if find_temporary_table(r.thd, &text(&table.db), &text(&table.table_name)).is_none() {
            return global_read_lock::acquire_protection(r.thd);
        }
    }
    Ok(())
}

/// `open_tables_for_query`. What is open is in `resolver.tables` also after an error.
pub fn open_tables(resolver: &mut Resolver) -> Result<(), Reported> {
    check_xa_idle(resolver.thd)?;
    mysql_ha_flush(resolver.thd);
    deny_updates_if_read_only(resolver)?;
    precheck::check_statement(resolver)?;
    protect_first(resolver)?;
    let mut next = 0;
    // A view puts its tables behind it.
    while let Some(&t) = resolver.lex.query_tables.get(next) {
        next += 1;
        open_one(resolver, t)?;
        set_partition_bitmaps(resolver, t)?;
    }
    prelocking::prelock(resolver)
}

/// `opt_use_partition` of a statement, for `TableRef::partition_names`
pub fn partition_names(list: Option<Vec<parser::LexString>>) -> Option<Vec<Box<[u8]>>> {
    list.map(|list| list.iter().map(|name| name.as_bytes().into()).collect())
}

/// `partition_info::set_partition_bitmaps`: the partitions that the statement names.
fn set_partition_bitmaps(r: &mut Resolver, t: TableId) -> Result<(), Reported> {
    let Some(names) = r.lex[t].partition_names.as_ref().filter(|names| !names.is_empty()) else {
        return Ok(());
    };
    let names: Vec<String> = names
        .iter()
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect();
    let part_info = r.tables.tables[t.0 as usize].as_mut().map(|table| &mut table.part_info);
    let Some(Some(part_info)) = part_info else {
        return Err(r.thd.my_error(ER_PARTITION_CLAUSE_ON_NONPARTITIONED, &[]));
    };
    match part_info.set_read_partitions(&names) {
        Ok(()) => {
            part_info.lock_partitions = part_info.read_partitions.clone();
            Ok(())
        }
        Err(name) => {
            let alias = r.lex[t].alias.clone();
            Err(r
                .thd
                .my_error(ER_UNKNOWN_PARTITION, &[name.into(), (&alias[..]).into()]))
        }
    }
}

/// `LEX::set_trg_event_type_for_tables`: what the statement does to the tables that it changes.
pub fn statement_events(lex: &Lex) -> u8 {
    let updates = if lex.on_duplicate_update { TRG_UPDATE } else { 0 };
    let replaces = if lex.replaces { TRG_DELETE } else { 0 };
    match lex.sql_command {
        Sqlcom::Insert | Sqlcom::InsertSelect | Sqlcom::Load | Sqlcom::CreateTable => TRG_INSERT | updates | replaces,
        Sqlcom::Replace | Sqlcom::ReplaceSelect => TRG_INSERT | TRG_DELETE,
        Sqlcom::Update | Sqlcom::UpdateMulti => TRG_UPDATE,
        Sqlcom::Delete | Sqlcom::DeleteMulti => TRG_DELETE,
        // The statements that follow may do all of it.
        Sqlcom::LockTables => TRG_INSERT | TRG_UPDATE | TRG_DELETE,
        _ => 0,
    }
}

/// `open_and_process_table`
pub fn open_one(resolver: &mut Resolver, t: TableId) -> Result<(), Reported> {
    let count = resolver.lex.table_refs.len();
    resolver.tables.tables.resize_with(count, || None);
    if !is_wanted(resolver.lex, t) {
        return Ok(());
    }
    let table = &mut resolver.lex[t];
    (table.updatable, table.insertable) = (true, true);
    let text = |name: &[u8]| String::from_utf8_lossy(name).into_owned();
    let name = TableName {
        db: text(&table.db),
        table_name: text(&table.table_name),
    };
    let (mdl_type, lock_type, place) = (table.mdl_type, table.lock_type, t.0 as usize);
    let (alias, is_write) = (table.alias.clone(), table.lock_type >= ThrLockType::WriteAllowWrite);
    // Only a view of the server may read the tables of the dictionary.
    let is_of_system_view = |view: TableId| resolver.lex[view].view.as_ref().is_some_and(|v| v.is_system_view);
    // SHOW CREATE has such a view as its statement.
    let is_allowed = match resolver.lex[t].referencing_view {
        Some(view) => is_of_system_view(view),
        None => resolver.lex.parsing_system_view,
    } || resolver.thd.is_bootstrap_system_thread();
    if system_tables::is_dd_table(&name.db, &name.table_name) && !is_allowed {
        let args = [
            "data dictionary table".into(),
            (&name.db).into(),
            (&name.table_name).into(),
        ];
        return Err(resolver.thd.my_error(ER_NO_SYSTEM_TABLE_ACCESS, &args));
    }
    let is_own = system_tables::is_dd_table(&name.db, &name.table_name)
        || system_tables::find(&name.db, &name.table_name).is_some()
        || name.db == dd::bootstrapper::INFORMATION_SCHEMA_NAME;
    if let Some(table) = prelocking::take(resolver.thd, &name, &alias, lock_type) {
        resolver.tables.tables[place] = Some(table);
        return Ok(());
    }
    // LOCK TABLES leaves the server's own tables open to everybody.
    if !is_own && let Some(table) = lock_tables::take(resolver.thd, &name, &alias, is_write)? {
        resolver.tables.tables[place] = Some(table);
        return Ok(());
    }
    let is_base_table = resolver.lex[t].is_base_table;
    let is_base_only =
        is_base_table || resolver.lex[t].belong_to_view.is_some() || resolver.lex[t].open_for_fk_name.is_some();
    if !is_base_only && is_temporary_in_use(resolver.thd, &name) {
        let open = &resolver.tables.tables;
        let is_same = |&&o: &&TableId| {
            let (o, t) = (&resolver.lex[o], &resolver.lex[t]);
            (&o.db, &o.table_name) == (&t.db, &t.table_name)
        };
        let mut others = resolver
            .lex
            .query_tables
            .iter()
            .filter(|t| open[t.0 as usize].is_some());
        let user = others.find(is_same).copied();
        let alias = match user {
            Some(user) => resolver.lex[user].alias.to_vec(),
            None => alias_of(resolver.thd, &name).unwrap_or(alias.to_vec()),
        };
        return Err(resolver.thd.my_error(ER_CANT_REOPEN_TABLE, &[(&alias[..]).into()]));
    }
    let opened = match &resolver.lex[t] {
        // `OT_BASE_ONLY`
        TableRef {
            open_for_fk_name: Some(_),
            ..
        }
        | TableRef {
            is_base_table: true, ..
        } => open_base_table(resolver.thd, &name, mdl_type),
        TableRef {
            belong_to_view: Some(view),
            ..
        } => open_table_of_view(resolver, *view, &name, mdl_type),
        _ => open_table(resolver.thd, &name, mdl_type),
    };
    match opened? {
        OpenedTable::Table(table) => resolver.tables.tables[t.0 as usize] = Some(table),
        OpenedTable::View(_) if is_base_table => {
            let args = [(&name.db).into(), (&name.table_name).into(), "BASE TABLE".into()];
            return Err(resolver.thd.my_error(ER_WRONG_OBJECT, &args));
        }
        OpenedTable::View(view) => {
            open_view(resolver, t, &view)?;
            precheck::check_view(resolver, t)?;
        }
    }
    Ok(())
}

/// A temporary table that the statement, or one around it, has open already.
fn is_temporary_in_use(thd: &mut Thd, name: &TableName) -> bool {
    let place = find_temporary_table(thd, &name.db, &name.table_name);
    place.is_some_and(|i| thd.slot::<TemporaryTables>().tables[i].table.is_none())
}

/// The tables that the statement of the client and those of its functions and triggers have open.
#[derive(Default)]
struct UsedTables(Vec<(u32, Box<[u8]>, Box<[u8]>)>);

impl Slot for UsedTables {}

/// The tables stay open after the statement: no later one uses them yet.
pub fn forget_used_tables(thd: &mut Thd) {
    thd.slot::<UsedTables>().0.clear();
}

/// Whether a statement around this one uses the table.
pub fn is_used_outside(thd: &mut Thd, db: &[u8], table_name: &[u8]) -> bool {
    let level = thd.in_sub_stmt;
    let used = &thd.slot::<UsedTables>().0;
    used.iter()
        .any(|(of, d, t)| *of < level && **d == *db && **t == *table_name)
}

pub fn note_used_table(thd: &mut Thd, db: &[u8], table_name: &[u8]) {
    let level = thd.in_sub_stmt;
    let used = &mut thd.slot::<UsedTables>().0;
    if !used
        .iter()
        .any(|(of, d, t)| *of == level && **d == *db && **t == *table_name)
    {
        used.push((level, db.into(), table_name.into()));
    }
}

/// What `open_tables` makes of the lock that the statement asks for.
fn lock_type_of(thd: &Thd, lock_type: ThrLockType) -> ThrLockType {
    match (lock_type, thd.variables.low_priority_updates) {
        (ThrLockType::WriteDefault | ThrLockType::WriteConcurrentDefault, true) => ThrLockType::WriteLowPriority,
        (ThrLockType::WriteDefault, false) => ThrLockType::Write,
        (ThrLockType::WriteConcurrentDefault, false) => ThrLockType::WriteConcurrentInsert,
        // `read_lock_type_for_table`: the binary log has rows.
        (ThrLockType::ReadDefault, _) => ThrLockType::Read,
        (lock_type, _) => lock_type,
    }
}

/// `get_lock_data`, `lock_external`: each engine hears what the statement does with its tables.
fn lock_external(resolver: &mut Resolver, prelocked: &mut Prelocked) -> Result<(), Reported> {
    let thd = &mut *resolver.thd;
    let (mut count, mut system_count) = (0, 0);
    let mut note = |table: &Table, lock_type: ThrLockType| {
        count += 1;
        system_count +=
            usize::from(lock_type >= ThrLockType::WriteAllowWrite && table.share.category == TableCategory::System);
    };
    for t in base_tables(resolver.lex) {
        let (lock_type, is_temporary) = {
            let table = &resolver.tables[t];
            let is_temporary = table.share.tmp_table != TmpTableType::NoTmpTable;
            (lock_type_of(thd, resolver.lex[t].lock_type), is_temporary)
        };
        // Without prelocking no function or trigger runs in the statement.
        if !is_temporary && (thd.prelocked || thd.in_sub_stmt != 0) {
            let TableRef { db, table_name, .. } = &resolver.lex[t];
            // A function or trigger does not change a table that a statement around it uses.
            if lock_type >= ThrLockType::WriteAllowWrite && is_used_outside(thd, db, table_name) {
                return Err(thd.my_error(ER_CANT_UPDATE_USED_TABLE_IN_SF_OR_TRG, &[table_name[..].into()]));
            }
            note_used_table(thd, db, table_name);
        }
        let table = &mut resolver.tables[t];
        let is_locked = lock_tables::is_locked(thd, table);
        if is_locked || prelocking::is_taken(thd, table) {
            if is_locked && lock_type >= ThrLockType::WriteAllowWrite {
                lock_tables::check_lock(thd, table, &resolver.lex[t].alias)?;
            }
            if let Err(error) = table.ha_start_stmt(thd, lock_type) {
                return Err(table.print_error(thd, error));
            }
            continue;
        }
        // `lock_tables_check`: who held the tables of the logs would stop every session.
        if table.share.category == TableCategory::Log
            && (lock_type >= ThrLockType::ReadNoInsert || resolver.lex.sql_command == Sqlcom::LockTables)
        {
            return Err(thd.my_error(ER_CANT_LOCK_LOG_TABLE, &[]));
        }
        note(table, lock_type);
        table.file.set_locked_row_action(resolver.lex[t].locked_row_action);
        lock_one(thd, table, lock_type)?;
    }
    for (lock_type, table) in prelocking::tables_to_lock(prelocked) {
        let lock_type = lock_type_of(thd, lock_type);
        if lock_tables::is_locked(thd, table) {
            if lock_type >= ThrLockType::WriteAllowWrite {
                let name = table.share.table_name.clone();
                lock_tables::check_lock(thd, table, name.as_bytes())?;
            }
            continue;
        }
        note(table, lock_type);
        lock_one(thd, table, lock_type)?;
    }
    // Who waits for the tables of the server while others wait for its own ones would stop everybody.
    if system_count > 0 && system_count < count {
        return Err(thd.my_error(ER_WRONG_LOCK_OF_SYSTEM_TABLE, &[]));
    }
    Ok(())
}

fn lock_one(thd: &mut Thd, table: &mut Table, lock_type: ThrLockType) -> Result<(), Reported> {
    let how = if lock_type >= ThrLockType::WriteAllowWrite {
        ExternalLock::Write
    } else {
        ExternalLock::Read
    };
    table.lock_type = lock_type;
    // An engine that locks rows hears what the statement wants before the statement begins (`get_lock_data`).
    table.file.store_lock(thd, lock_type);
    table
        .ha_external_lock(thd, how)
        .map_err(|error| table.print_lock_error(thd, error))
}

/// `lock_tables`, `mysql_lock_tables`
pub fn lock_tables(resolver: &mut Resolver) -> Result<(), Reported> {
    // Those of a statement around it are locked already.
    if resolver.thd.in_sub_stmt != 0 || !resolver.thd.prelocked {
        return lock_with(resolver, &mut Prelocked::default());
    }
    let mut prelocked = resolver.thd.take_slot::<Prelocked>();
    let done = lock_with(resolver, &mut prelocked);
    resolver.thd.put_slot(prelocked);
    done
}

fn lock_with(resolver: &mut Resolver, prelocked: &mut Prelocked) -> Result<(), Reported> {
    let begun = lock_external(resolver, prelocked);
    // The locks of all tables are taken together.
    let mut data = Vec::new();
    let own = resolver.tables.tables.iter_mut().flatten();
    for table in own.chain(prelocking::tables_to_lock(prelocked).map(|(_, table)| table)) {
        // One that the query makes is not open yet.
        let is_made = table.share.tmp_table == TmpTableType::Internal;
        if !is_made && !lock_tables::is_locked(resolver.thd, table) && !prelocking::is_taken(resolver.thd, table) {
            data.extend(table.file.store_lock(resolver.thd, ThrLockType::Ignore));
        }
    }
    if begun.is_err() {
        // They were named, but nobody has them.
        data.iter_mut().for_each(|d| d.lock_type = ThrLockType::Unlock);
        return begun;
    }
    let timeout = resolver.thd.variables.lock_wait_timeout;
    let result = thr_multi_lock(resolver.thd, &mut data, timeout);
    if result != ThrLockResult::Success {
        // Nothing is held now, whatever was asked for.
        data.iter_mut().for_each(|d| d.lock_type = ThrLockType::Unlock);
    }
    match result {
        ThrLockResult::Success => decide_logging_format(resolver, prelocked),
        ThrLockResult::Aborted => {
            resolver.thd.check_killed()?;
            Err(resolver.thd.my_error(ER_LOCK_ABORTED, &[]))
        }
        ThrLockResult::WaitTimeout => Err(resolver.thd.my_error(ER_LOCK_WAIT_TIMEOUT, &[])),
        ThrLockResult::Deadlock => Err(resolver.thd.my_error(ER_LOCK_DEADLOCK, &[])),
    }
}

/// `close_thread_tables`
pub fn close_thread_tables(thd: &mut Thd, tables: &mut OpenTables) {
    if thd.prelocked || thd.in_sub_stmt != 0 {
        let level = thd.in_sub_stmt;
        thd.slot::<UsedTables>().0.retain(|(of, ..)| *of < level);
    }
    close_fk_tables(thd);
    query::close_tmp_tables(thd, tables);
    for table in tables.tables.drain(..).flatten() {
        let table = prelocking::give_back(thd, table).and_then(|table| lock_tables::give_back(thd, table));
        if let Some(table) = table {
            close_table_of_statement(thd, table);
        }
    }
    prelocking::close(thd);
}

/// Unlocks and closes a table that nothing keeps for the next statement.
pub fn close_table_of_statement(thd: &mut Thd, mut table: Box<Table>) {
    if let Some(lock) = table.file.store_lock(thd, ThrLockType::Ignore) {
        lock.unlock();
    }
    if table.state.lock_type != ExternalLock::Unlock {
        let _ = table.ha_external_lock(thd, ExternalLock::Unlock);
    }
    close_table(thd, table);
}

/// `unique_table`: another mention of the table among `others`, with `check_alias` only one by the same alias.
pub fn unique_table(r: &Resolver, table: TableId, others: &[TableId], check_alias: bool) -> Option<TableId> {
    let is_temporary = |t: TableId| {
        let open = r.tables.tables[t.0 as usize].as_ref();
        open.is_some_and(|t| t.share.tmp_table != TmpTableType::NoTmpTable)
    };
    if is_temporary(table) {
        return None;
    }
    let t = &r.lex[table];
    let same = |&&other: &&TableId| {
        let o = &r.lex[other];
        other != table
            && !is_temporary(other)
            && (&o.db, &o.table_name) == (&t.db, &t.table_name)
            && (!check_alias || o.alias == t.alias)
            && o.query_block
                .is_some_and(|b| !r.lex[b].exclude_from_table_unique_test && !is_materialized(r, b))
    };
    others.iter().find(same).copied()
}

/// The query fills a derived table before anything is changed.
fn is_materialized(r: &Resolver, block: QueryBlockId) -> bool {
    let mut block = Some(block);
    while let Some(b) = block {
        let unit = r.lex[b].master.expect("it is part of a query");
        if r.lex[unit].derived_table.is_some() {
            return true;
        }
        block = r.lex[unit].outer_query_block;
    }
    false
}

/// `update_non_unique_table_error`, but for views.
pub fn update_non_unique_table_error(r: &mut Resolver, update: TableId) -> Reported {
    let alias = r.lex[r.lex.top_table(update)].alias.clone();
    r.thd.my_error(ER_UPDATE_TABLE_USED, &[(&alias[..]).into()])
}
