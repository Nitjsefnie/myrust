// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_base.cc (open_tables, lock_tables, close_thread_tables, unique_table), sql/lock.cc.

//! The tables of a statement: all opened before it is resolved, locked before it runs, and given back after it.

use crate::lock_tables;
use crate::sql_base::{OpenedTable, TemporaryTables, close_table, find_temporary_table, open_base_table, open_table};
use crate::sql_view::open_view;
use crate::system_tables;
use crate::table::TableName;
use errors::{
    ER_CANT_REOPEN_TABLE, ER_CANT_UPDATE_USED_TABLE_IN_SF_OR_TRG, ER_LOCK_ABORTED, ER_LOCK_DEADLOCK,
    ER_LOCK_WAIT_TIMEOUT, ER_NO_SYSTEM_TABLE_ACCESS, ER_UPDATE_TABLE_USED,
};
use handler::{ExternalLock, MdlType, ThrLockResult, ThrLockType, TmpTableType, thr_multi_lock};
use item::{OpenTables, QueryBlockId, TableId};
use query::{Lex, Resolver, ViewErrorHandler};
use session::{Reported, Slot, Sqlcom, Thd};

/// The base tables that the statement names, in its order.
fn base_tables(lex: &Lex) -> Vec<TableId> {
    lex.query_tables
        .iter()
        .copied()
        .filter(|&t| is_wanted(lex, t))
        .collect()
}

fn is_wanted(lex: &Lex, t: TableId) -> bool {
    lex[t].is_base_table() && lex[t].common_table_expr.is_none()
}

/// A table that the view needs and that is not there makes the view invalid, whose name alone is told.
fn open_table_of_view(
    resolver: &mut Resolver,
    view: TableId,
    name: &TableName,
    mdl_type: MdlType,
) -> Result<OpenedTable, Reported> {
    let handler = ViewErrorHandler::new(resolver.thd, resolver.lex, view);
    let thd = &mut *resolver.thd;
    if resolver.lex.sql_command != Sqlcom::ShowCreate {
        thd.push_internal_handler(handler);
        let opened = open_base_table(thd, name, mdl_type);
        thd.pop_internal_handler();
        return opened;
    }
    open_base_table(thd, name, mdl_type)
}

/// `open_tables_for_query`. What is open is in `resolver.tables` also after an error.
pub fn open_tables(resolver: &mut Resolver) -> Result<(), Reported> {
    let mut next = 0;
    // A view puts its tables behind it.
    while let Some(&t) = resolver.lex.query_tables.get(next) {
        next += 1;
        let count = resolver.lex.table_refs.len();
        resolver.tables.tables.resize_with(count, || None);
        if !is_wanted(resolver.lex, t) {
            continue;
        }
        let table = &mut resolver.lex[t];
        (table.updatable, table.insertable) = (true, true);
        let text = |name: &[u8]| String::from_utf8_lossy(name).into_owned();
        let name = TableName {
            db: text(&table.db),
            table_name: text(&table.table_name),
        };
        let (mdl_type, place) = (table.mdl_type, t.0 as usize);
        let (alias, is_write) = (table.alias.clone(), table.lock_type >= ThrLockType::WriteAllowWrite);
        // Only a view of the server may read the tables of the dictionary.
        let is_of_system_view = |view: TableId| resolver.lex[view].view.as_ref().is_some_and(|v| v.is_system_view);
        let is_allowed = resolver.lex[t].referencing_view.is_some_and(is_of_system_view)
            || resolver.thd.is_bootstrap_system_thread();
        if system_tables::is_dd_table(&name.db, &name.table_name) && !is_allowed {
            let args = [
                "data dictionary table".into(),
                (&name.db).into(),
                (&name.table_name).into(),
            ];
            return Err(resolver.thd.my_error(ER_NO_SYSTEM_TABLE_ACCESS, &args));
        }
        // `ER_CANT_UPDATE_USED_TABLE_IN_SF_OR_TRG`
        note_used_table(resolver.thd, &name, is_write)?;
        let is_own = system_tables::find(&name.db, &name.table_name).is_some()
            || name.db == dd::bootstrapper::INFORMATION_SCHEMA_NAME;
        // LOCK TABLES leaves the server's own tables open to everybody.
        if !is_own && let Some(table) = lock_tables::take(resolver.thd, &name, &alias, is_write, place)? {
            resolver.tables.tables[place] = Some(table);
            continue;
        }
        if resolver.lex[t].belong_to_view.is_none() && is_temporary_in_use(resolver.thd, &name) {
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
            let user = others.find(is_same).copied().unwrap_or(t);
            let alias = resolver.lex[user].alias.clone();
            return Err(resolver.thd.my_error(ER_CANT_REOPEN_TABLE, &[(&alias[..]).into()]));
        }
        let opened = match resolver.lex[t].belong_to_view {
            Some(view) => open_table_of_view(resolver, view, &name, mdl_type),
            None => open_table(resolver.thd, &name, mdl_type),
        };
        match opened? {
            OpenedTable::Table(table) => resolver.tables.tables[t.0 as usize] = Some(table),
            OpenedTable::View(view) => open_view(resolver, t, &view)?,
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
struct UsedTables(Vec<(u32, String, String)>);

impl Slot for UsedTables {}

/// A function or trigger does not change a table that a statement around it uses.
fn note_used_table(thd: &mut Thd, name: &TableName, changes: bool) -> Result<(), Reported> {
    let level = thd.in_sub_stmt;
    let used = &mut thd.slot::<UsedTables>().0;
    let is_used = |(of, db, table): &(u32, String, String)| *of < level && db == &name.db && table == &name.table_name;
    if changes && used.iter().any(is_used) {
        let args = [(&name.table_name).into()];
        return Err(thd.my_error(ER_CANT_UPDATE_USED_TABLE_IN_SF_OR_TRG, &args));
    }
    used.push((level, name.db.clone(), name.table_name.clone()));
    Ok(())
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
fn lock_external(resolver: &mut Resolver) -> Result<(), Reported> {
    let wanted = base_tables(resolver.lex);
    for &t in &wanted {
        if lock_tables::is_locked(resolver.thd, t.0 as usize) {
            if resolver.lex[t].lock_type >= ThrLockType::WriteAllowWrite {
                lock_tables::check_lock(resolver.thd, t.0 as usize, &resolver.lex[t].alias)?;
            }
            let lock_type = lock_type_of(resolver.thd, resolver.lex[t].lock_type);
            let table = &mut resolver.tables[t];
            if let Err(error) = table.ha_start_stmt(resolver.thd, lock_type) {
                return Err(table.print_error(resolver.thd, error));
            }
            continue;
        }
        let lock_type = lock_type_of(resolver.thd, resolver.lex[t].lock_type);
        let how = if lock_type >= ThrLockType::WriteAllowWrite {
            ExternalLock::Write
        } else {
            ExternalLock::Read
        };
        let action = resolver.lex[t].locked_row_action;
        let table = &mut resolver.tables[t];
        table.lock_type = lock_type;
        // An engine that locks rows hears what the statement wants before the statement begins (`get_lock_data`).
        table.file.set_locked_row_action(action);
        table.file.store_lock(resolver.thd, lock_type);
        if let Err(error) = table.ha_external_lock(resolver.thd, how) {
            return Err(table.print_error(resolver.thd, error));
        }
    }
    Ok(())
}

/// `lock_tables`, `mysql_lock_tables`
pub fn lock_tables(resolver: &mut Resolver) -> Result<(), Reported> {
    let begun = lock_external(resolver);
    // The locks of all tables are taken together.
    let mut data = Vec::new();
    for (i, table) in resolver.tables.tables.iter_mut().enumerate() {
        let Some(table) = table else { continue };
        if !lock_tables::is_locked(resolver.thd, i) {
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
        ThrLockResult::Success => Ok(()),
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
    let level = thd.in_sub_stmt;
    thd.slot::<UsedTables>().0.retain(|(of, ..)| *of < level);
    for (i, table) in tables.tables.drain(..).enumerate() {
        let Some(mut table) = table.and_then(|table| lock_tables::give_back(thd, i, table)) else {
            continue;
        };
        if let Some(lock) = table.file.store_lock(thd, ThrLockType::Ignore) {
            lock.unlock();
        }
        if table.state.lock_type != ExternalLock::Unlock {
            let _ = table.ha_external_lock(thd, ExternalLock::Unlock);
        }
        // Temporary tables of the execution are nobody else's.
        match table.share.db.is_empty() {
            true => drop(table),
            false => close_table(thd, table),
        }
    }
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
