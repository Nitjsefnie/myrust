// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_table_access.cc, sql/rpl_info_table.cc, sql/rpl_info_table_access.cc.

//! Tables of `mysql` in which replication keeps what it has to know after a restart: in a transaction of their own, or in that of the session.

use crate::auth::{get_field, put_field, put_number};
use crate::locked_tables::{close_locked_tables, open_and_lock_tables};
use crate::mdl::MdlContext;
use crate::table::TableName;
use crate::transaction::{trans_commit_implicit, trans_commit_stmt, trans_rollback_implicit, trans_rollback_stmt};
use errors::HaError;
use handler::{KeyRange, RkeyFunction, Table, ha_close_connection, key_copy};
use session::{Reported, SqlCondition, Thd, ThdShared, ThreadType};
use std::sync::Arc;

pub(crate) fn with_table<T>(
    thd: &mut Thd,
    table_name: &str,
    write: bool,
    work: impl FnOnce(&mut Thd, &mut Table) -> Result<T, Reported>,
) -> Result<T, Reported> {
    with_tables(thd, [table_name], write, |thd, [table]| work(thd, table))
}

fn with_tables<T, const N: usize>(
    thd: &mut Thd,
    names: [&str; N],
    write: bool,
    work: impl FnOnce(&mut Thd, [&mut Table; N]) -> Result<T, Reported>,
) -> Result<T, Reported> {
    let names = names.map(|table_name| TableName {
        db: "mysql".into(),
        table_name: table_name.into(),
    });
    let ignored = std::mem::replace(&mut thd.ignore_global_read_lock, true);
    let tables = open_and_lock_tables(thd, &names, write);
    thd.ignore_global_read_lock = ignored;
    let mut tables = tables?;
    let mut opened = tables.iter_mut();
    let result = work(
        thd,
        std::array::from_fn(|_| &mut **opened.next().expect("all were opened")),
    );
    close_locked_tables(thd, tables);
    result
}

/// `System_table_access`: a session of the server's own, and its transaction
pub(crate) fn in_own_transaction<T>(
    table_name: &str,
    write: bool,
    work: impl FnOnce(&mut Thd, &mut Table) -> Result<T, Reported>,
) -> Result<T, Reported> {
    in_own_transaction_with([table_name], write, |thd, [table]| work(thd, table))
}

/// The same, and what it has raised, for somebody who waits for it
pub(crate) fn in_own_transaction_telling<T>(
    table_name: &str,
    write: bool,
    work: impl FnOnce(&mut Thd, &mut Table) -> Result<T, Reported>,
) -> Result<T, Vec<SqlCondition>> {
    let mut thd = own_session();
    let done = run_in_own_transaction(&mut thd, [table_name], write, |thd, [table]| work(thd, table));
    done.map_err(|_| thd.raised())
}

/// The same with several tables
pub(crate) fn in_own_transaction_with<T, const N: usize>(
    names: [&str; N],
    write: bool,
    work: impl FnOnce(&mut Thd, [&mut Table; N]) -> Result<T, Reported>,
) -> Result<T, Reported> {
    run_in_own_transaction(&mut own_session(), names, write, work)
}

fn own_session() -> Thd {
    let mut thd = Thd::from_shared(Arc::new(ThdShared::new_system(error_log::thread_id())));
    thd.system_thread = ThreadType::Background;
    thd.skip_readonly_check = true;
    thd.ignore_global_read_lock = true;
    thd.variables.option_bits &= !session::query_options::OPTION_BIN_LOG;
    thd.variables.sql_mode = 0;
    thd.tx_read_only = false;
    thd.set_time();
    thd
}

fn run_in_own_transaction<T, const N: usize>(
    thd: &mut Thd,
    names: [&str; N],
    write: bool,
    work: impl FnOnce(&mut Thd, [&mut Table; N]) -> Result<T, Reported>,
) -> Result<T, Reported> {
    let result = with_tables(thd, names, write, work);
    let result = match result {
        Ok(done) => trans_commit_stmt(thd)
            .and_then(|()| trans_commit_implicit(thd))
            .map(|()| done),
        Err(e) => {
            trans_rollback_stmt(thd);
            let _ = trans_rollback_implicit(thd);
            Err(e)
        }
    };
    MdlContext::release_transactional_locks(thd);
    ha_close_connection(thd);
    result
}

/// `Rpl_info_values`: what stands in a column
#[derive(Clone, Debug, PartialEq)]
pub enum InfoValue {
    Text(Vec<u8>),
    Number(u64),
    Null,
}

impl InfoValue {
    pub fn text(&self) -> Option<String> {
        match self {
            InfoValue::Text(text) => Some(String::from_utf8_lossy(text).into_owned()),
            InfoValue::Number(n) => Some(n.to_string()),
            InfoValue::Null => None,
        }
    }

    /// A number, whichever way it is written; 0 for what is none
    pub fn number(&self) -> u64 {
        match self {
            InfoValue::Number(n) => *n,
            _ => self.text().and_then(|t| t.parse().ok()).unwrap_or(0),
        }
    }
}

/// `store_info_values`
pub(crate) fn store(thd: &mut Thd, table: &mut Table, row: &[InfoValue]) {
    for (i, value) in row.iter().enumerate() {
        match value {
            InfoValue::Text(text) => put_field(thd, table, i, text),
            InfoValue::Number(n) => put_number(thd, table, i, Some(*n)),
            InfoValue::Null => put_number(thd, table, i, None),
        }
    }
}

/// `load_info_values`
fn load(thd: &mut Thd, table: &Table) -> Result<Vec<InfoValue>, Reported> {
    let share = table.share.clone();
    let mut row = Vec::with_capacity(share.fields.len());
    for (i, field) in share.fields.iter().enumerate() {
        row.push(match field.is_null(&table.record[0]) {
            true => InfoValue::Null,
            false => InfoValue::Text(get_field(thd, table, i)?),
        });
    }
    Ok(row)
}

/// `find_info`: the row with the primary key of `row`, in `record[0]`
pub(crate) fn find(thd: &mut Thd, table: &mut Table, row: &[InfoValue]) -> Result<bool, Reported> {
    table.restore_default_values();
    store(thd, table, row);
    let share = table.share.clone();
    let index = &share.keys[0];
    let length = index.key_part.iter().map(|p| u32::from(p.store_length)).sum();
    let mut key = vec![0; length as usize];
    key_copy(&mut key, &table.record[0], &share.fields, index, length);
    let range = KeyRange {
        key: &key,
        keypart_map: (1 << index.key_part.len()) - 1,
        flag: RkeyFunction::ReadKeyExact,
    };
    match table.ha_index_read_idx(thd, 0, 0, range) {
        Ok(()) => Ok(true),
        Err(HaError::KEY_NOT_FOUND | HaError::END_OF_FILE) => Ok(false),
        Err(e) => Err(table.print_error(thd, e)),
    }
}

fn write(thd: &mut Thd, table: &mut Table, row: &[InfoValue]) -> Result<(), Reported> {
    let written = if find(thd, table, row)? {
        table.store_record();
        store(thd, table, row);
        match table.ha_update_row(thd) {
            Err(HaError::RECORD_IS_THE_SAME) => Ok(()),
            done => done,
        }
    } else {
        table.restore_default_values();
        store(thd, table, row);
        table.ha_write_row(thd)
    };
    written.map_err(|e| table.print_error(thd, e))
}

/// `do_flush_info`, in a transaction of its own: a row takes the place of the one with its primary key.
pub fn write_info(table_name: &str, row: &[InfoValue]) -> Result<(), Reported> {
    in_own_transaction(table_name, true, |thd, table| write(thd, table, row))
}

/// The same as a part of what the session commits
pub fn write_info_in_transaction(thd: &mut Thd, table_name: &str, row: &[InfoValue]) -> Result<(), Reported> {
    let read_only = std::mem::replace(&mut thd.tx_read_only, false);
    let skipped = std::mem::replace(&mut thd.skip_readonly_check, true);
    let mode = std::mem::replace(&mut thd.variables.sql_mode, 0);
    let result = with_table(thd, table_name, true, |thd, table| write(thd, table, row));
    (thd.tx_read_only, thd.skip_readonly_check, thd.variables.sql_mode) = (read_only, skipped, mode);
    result
}

/// All rows of the table, in the order of its primary key
pub fn read_info(table_name: &str) -> Result<Vec<Vec<InfoValue>>, Reported> {
    in_own_transaction(table_name, false, |thd, table| {
        let mut rows = Vec::new();
        let mut read = table
            .ha_index_init(thd, 0, true)
            .and_then(|()| table.ha_index_first(thd));
        let failed = loop {
            match read {
                Ok(()) => rows.push(load(thd, table)?),
                Err(HaError::END_OF_FILE | HaError::KEY_NOT_FOUND) => break None,
                Err(e) => break Some(e),
            }
            read = table.ha_index_next(thd);
        };
        let _ = table.ha_index_or_rnd_end();
        match failed {
            Some(e) => Err(table.print_error(thd, e)),
            None => Ok(rows),
        }
    })
}

/// `do_remove_info`, `do_reset_info`: the rows that `gone` names
pub fn delete_info(table_name: &str, gone: impl Fn(&[InfoValue]) -> bool) -> Result<(), Reported> {
    in_own_transaction(table_name, true, |thd, table| {
        let mut read = table.ha_rnd_init(thd, true).and_then(|()| table.ha_rnd_next(thd));
        let failed = loop {
            match read {
                Ok(()) => {
                    let row = load(thd, table)?;
                    if gone(&row)
                        && let Err(e) = table.ha_delete_row(thd, 0)
                    {
                        break Some(e);
                    }
                }
                Err(HaError::END_OF_FILE) => break None,
                Err(HaError::RECORD_DELETED) => {}
                Err(e) => break Some(e),
            }
            read = table.ha_rnd_next(thd);
        };
        let _ = table.ha_index_or_rnd_end();
        match failed {
            Some(e) => Err(table.print_error(thd, e)),
            None => Ok(()),
        }
    })
}

/// `open_and_lock_tables` of the tables whose rows a replica changes, in the order of their names
#[allow(clippy::vec_box)]
pub fn open_tables(thd: &mut Thd, names: &[(&str, &str)]) -> Result<Vec<Box<Table>>, Reported> {
    let names = names.iter().map(|(db, table_name)| TableName {
        db: (*db).into(),
        table_name: (*table_name).into(),
    });
    open_and_lock_tables(thd, &names.collect::<Vec<_>>(), true)
}

#[allow(clippy::vec_box)]
pub fn close_tables(thd: &mut Thd, tables: Vec<Box<Table>>) {
    close_locked_tables(thd, tables);
}
