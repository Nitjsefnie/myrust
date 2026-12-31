// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_base.cc (open_tables, open_and_lock_tables, close_thread_tables), sql/lock.cc.

//! The tables of a statement: all opened and locked before it runs, and given back after it.

use crate::sql_base::{OpenedTable, close_table, open_table};
use crate::table::TableName;
use errors::{ER_LOCK_ABORTED, ER_LOCK_DEADLOCK, ER_LOCK_WAIT_TIMEOUT};
use handler::{ExternalLock, ThrLockResult, ThrLockType, thr_multi_lock};
use item::OpenTables;
use query::Resolver;
use session::{Reported, Thd};

/// `open_tables_for_query`, `lock_tables`: those that the statement names, in its order. What is open is in `resolver.tables` also after an error.
pub fn open_and_lock_tables(resolver: &mut Resolver) -> Result<(), Reported> {
    let count = resolver.lex.table_refs.len();
    resolver.tables.tables.resize_with(count, || None);
    let wanted = resolver.lex.query_tables.clone();
    let wanted: Vec<_> = wanted
        .into_iter()
        .filter(|&t| resolver.lex[t].is_base_table() && resolver.lex[t].common_table_expr.is_none())
        .collect();
    for &t in &wanted {
        let table = &resolver.lex[t];
        let text = |name: &[u8]| String::from_utf8_lossy(name).into_owned();
        let name = TableName {
            db: text(&table.db),
            table_name: text(&table.table_name),
        };
        let mdl_type = table.mdl_type;
        match open_table(resolver.thd, &name, mdl_type)? {
            OpenedTable::Table(table) => resolver.tables.tables[t.0 as usize] = Some(table),
            OpenedTable::View(_) => return Err(resolver.not_supported("views")),
        }
    }
    for &t in &wanted {
        let how = if resolver.lex[t].updating {
            ExternalLock::Write
        } else {
            ExternalLock::Read
        };
        let table = &mut resolver.tables[t];
        if let Err(error) = table.ha_external_lock(resolver.thd, how) {
            return Err(table.print_error(resolver.thd, error));
        }
    }
    // The locks of all tables are taken together.
    let mut data = Vec::new();
    for (table, reference) in resolver.tables.tables.iter_mut().zip(&resolver.lex.table_refs) {
        if let Some(table) = table {
            data.extend(table.file.store_lock(resolver.thd, reference.lock_type));
        }
    }
    let timeout = resolver.thd.variables.lock_wait_timeout;
    match thr_multi_lock(resolver.thd, &mut data, timeout) {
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
    for mut table in tables.tables.drain(..).flatten() {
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
