// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_base.cc (open_and_lock_tables), sql/lock.cc (mysql_lock_tables), for tables that no query names.

//! Tables that the server opens for itself, outside of a query: those of accounts, and one that CHECKSUM TABLE reads.

use crate::mdl::MdlType;
use crate::sql_base::{OpenedTable, close_table, open_log_table, open_table_with};
use crate::table::TableName;
use errors::{ER_LOCK_ABORTED, ER_WRONG_OBJECT};
use handler::{ExternalLock, Table, ThrLockResult, ThrLockType, thr_multi_lock};
use session::sys_vars::LONG_TIMEOUT;
use session::{Reported, Thd};

/// In the boxes in which the cache of open tables has them, so that none is copied.
#[allow(clippy::vec_box)]
pub type LockedTables = Vec<Box<Table>>;

/// `open_and_lock_tables` of base tables. One that is missing is an error.
pub fn open_and_lock_tables(thd: &mut Thd, names: &[TableName], write: bool) -> Result<LockedTables, Reported> {
    open_and_lock_tables_with(thd, names, write, 0)
}

/// The same with flags for the engine (`HA_OPEN_FOR_REPAIR`).
pub fn open_and_lock_tables_with(
    thd: &mut Thd,
    names: &[TableName],
    write: bool,
    flags: u32,
) -> Result<LockedTables, Reported> {
    let (mdl_type, lock, how) = match write {
        true => (MdlType::SharedWrite, ThrLockType::Write, ExternalLock::Write),
        false => (MdlType::SharedRead, ThrLockType::Read, ExternalLock::Read),
    };
    let mut tables = Vec::with_capacity(names.len());
    let mut opened = Ok(());
    for name in names {
        match open_table_with(thd, name, mdl_type, flags) {
            Ok(OpenedTable::Table(table)) => tables.push(table),
            Ok(OpenedTable::View(_)) => {
                let args = [(&name.db).into(), (&name.table_name).into(), "BASE TABLE".into()];
                opened = Err(thd.my_error(ER_WRONG_OBJECT, &args));
            }
            Err(e) => opened = Err(e),
        }
        if opened.is_err() {
            break;
        }
    }
    let opened = opened.and_then(|()| lock_all(thd, &mut tables, lock, how));
    match opened {
        Ok(()) => Ok(tables),
        Err(e) => {
            close_locked_tables(thd, tables);
            Err(e)
        }
    }
}

/// The same for a table of the query logs: rows come at its end while others read it.
pub fn open_and_lock_log_table(thd: &mut Thd, name: &TableName) -> Result<LockedTables, Reported> {
    let OpenedTable::Table(table) = open_log_table(thd, name)? else {
        let args = [(&name.db).into(), (&name.table_name).into(), "BASE TABLE".into()];
        return Err(thd.my_error(ER_WRONG_OBJECT, &args));
    };
    let mut tables = vec![table];
    match lock_all(
        thd,
        &mut tables,
        ThrLockType::WriteConcurrentInsert,
        ExternalLock::Write,
    ) {
        Ok(()) => Ok(tables),
        Err(e) => {
            close_locked_tables(thd, tables);
            Err(e)
        }
    }
}

fn lock_all(thd: &mut Thd, tables: &mut [Box<Table>], lock: ThrLockType, how: ExternalLock) -> Result<(), Reported> {
    for table in tables.iter_mut() {
        table.lock_type = lock;
        // An engine that locks rows hears what is wanted before the statement begins (`get_lock_data`).
        table.file.store_lock(thd, lock);
        if let Err(error) = table.ha_external_lock(thd, how) {
            return Err(table.print_lock_error(thd, error));
        }
        table.use_all_columns();
    }
    let mut data: Vec<_> = tables
        .iter_mut()
        .filter_map(|t| t.file.store_lock(thd, ThrLockType::Ignore))
        .collect();
    // `MYSQL_LOCK_IGNORE_TIMEOUT`
    match thr_multi_lock(thd, &mut data, LONG_TIMEOUT) {
        ThrLockResult::Success => Ok(()),
        _ => {
            data.iter_mut().for_each(|d| d.lock_type = ThrLockType::Unlock);
            thd.check_killed()?;
            Err(thd.my_error(ER_LOCK_ABORTED, &[]))
        }
    }
}

pub fn close_locked_tables(thd: &mut Thd, tables: LockedTables) {
    for mut table in tables {
        let _ = table.ha_index_or_rnd_end();
        if table.state.lock_type != ExternalLock::Unlock {
            if let Some(lock) = table.file.store_lock(thd, ThrLockType::Ignore) {
                lock.unlock();
            }
            let _ = table.ha_external_lock(thd, ExternalLock::Unlock);
        }
        close_table(thd, table);
    }
}
