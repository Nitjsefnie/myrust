// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_gtid_persist.cc, sql/rpl_table_access.cc.

//! `mysql.gtid_executed`: the transactions this server has that no binary log tells of.
//!
//! MySQL writes them while the transaction of the session waits (an attachable transaction), and InnoDB keeps a GTID with the transaction in its undo log
//! until a thread writes it down. Here the table is written by a session of its own, or for a GTID of a transaction without a log by this transaction itself.

use crate::auth::{get_field, put_field, put_number};
use crate::locked_tables::{close_locked_tables, open_and_lock_tables};
use crate::mdl::MdlContext;
use crate::table::TableName;
use crate::transaction::{trans_commit_implicit, trans_commit_stmt, trans_rollback_implicit, trans_rollback_stmt};
use binlog::rpl_gtid_state::GtidTablePersistor;
use binlog_event::gtid::{Gtid, GtidSet, Interval, Tsid, Uuid};
use error_log::{WARNING_LEVEL, log_err};
use errors::{ER_GTID_ALREADY_ADDED_BY_USER, HaError};
use handler::{KeyRange, RkeyFunction, Table, ha_close_connection, ha_commit_low, key_copy};
use parking_lot::Mutex;
use session::{Reported, Thd, ThdShared, ThreadType};
use std::sync::Arc;

pub struct Persistor;

/// `LOCK_reset_gtid_table`
static LOCK_RESET_GTID_TABLE: Mutex<()> = Mutex::new(());

// The columns of the table
const SOURCE_UUID: usize = 0;
const INTERVAL_START: usize = 1;
const INTERVAL_END: usize = 2;
const GTID_TAG: usize = 3;

fn fields_of(thd: &mut Thd, table: &mut Table, tsid: &Tsid, iv: Interval) {
    put_field(thd, table, SOURCE_UUID, tsid.uuid.to_string().as_bytes());
    put_number(thd, table, INTERVAL_START, Some(iv.start as u64));
    put_number(thd, table, INTERVAL_END, Some(iv.end as u64 - 1));
    put_field(thd, table, GTID_TAG, tsid.tag.as_bytes());
}

/// `write_row`
fn write_row(thd: &mut Thd, table: &mut Table, tsid: &Tsid, iv: Interval) -> Result<(), Reported> {
    table.restore_default_values();
    fields_of(thd, table, tsid, iv);
    match table.ha_write_row(thd) {
        Ok(()) => Ok(()),
        Err(HaError::FOUND_DUPP_KEY) => {
            log_err!(WARNING_LEVEL, ER_GTID_ALREADY_ADDED_BY_USER, "gtid_executed");
            Ok(())
        }
        Err(e) => Err(table.print_error(thd, e)),
    }
}

/// `get_gtid_interval`
fn get_gtid_interval(thd: &mut Thd, table: &Table) -> Result<(Tsid, Interval), Reported> {
    let uuid = Uuid::parse(&get_field(thd, table, SOURCE_UUID)?).unwrap_or_default();
    let tag = String::from_utf8_lossy(&get_field(thd, table, GTID_TAG)?).into_owned();
    let mut number = |field: usize| table.share.fields[field].val_int(thd, &table.record[0]);
    let (start, last) = (number(INTERVAL_START)?, number(INTERVAL_END)?);
    Ok((Tsid { uuid, tag }, Interval { start, end: last + 1 }))
}

fn with_table<T>(
    thd: &mut Thd,
    write: bool,
    work: impl FnOnce(&mut Thd, &mut Table) -> Result<T, Reported>,
) -> Result<T, Reported> {
    let name = TableName {
        db: "mysql".into(),
        table_name: "gtid_executed".into(),
    };
    let ignored = std::mem::replace(&mut thd.ignore_global_read_lock, true);
    let tables = open_and_lock_tables(thd, &[name], write);
    thd.ignore_global_read_lock = ignored;
    let mut tables = tables?;
    let result = work(thd, &mut tables[0]);
    close_locked_tables(thd, tables);
    result
}

/// `Gtid_table_access_context`: a session of the server's own, and its transaction
fn in_own_transaction<T>(
    write: bool,
    work: impl FnOnce(&mut Thd, &mut Table) -> Result<T, Reported>,
) -> Result<T, Reported> {
    let mut thd = Thd::from_shared(Arc::new(ThdShared::new_system(error_log::thread_id())));
    let thd = &mut thd;
    thd.system_thread = ThreadType::Background;
    thd.skip_readonly_check = true;
    thd.ignore_global_read_lock = true;
    thd.variables.option_bits &= !session::query_options::OPTION_BIN_LOG;
    thd.variables.sql_mode = 0;
    thd.tx_read_only = false;
    thd.set_time();
    let result = with_table(thd, write, work);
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

impl GtidTablePersistor for Persistor {
    fn save(&self, gtid_set: &GtidSet) -> Result<(), Reported> {
        if gtid_set.is_empty() {
            return Ok(());
        }
        in_own_transaction(true, |thd, table| {
            for (tsid, list) in gtid_set.iter() {
                for iv in list {
                    write_row(thd, table, tsid, *iv)?;
                }
            }
            Ok(())
        })
    }

    fn save_owned(&self, thd: &mut Thd, gtid: &Gtid) -> Result<(), Reported> {
        let read_only = std::mem::replace(&mut thd.tx_read_only, false);
        let skipped = std::mem::replace(&mut thd.skip_readonly_check, true);
        let iv = Interval {
            start: gtid.gno,
            end: gtid.gno + 1,
        };
        let result = with_table(thd, true, |thd, table| write_row(thd, table, &gtid.tsid, iv));
        // The row becomes one of the transaction, if there is one of more than a statement.
        let result = result.and_then(|()| ha_commit_low(thd, false));
        thd.tx_read_only = read_only;
        thd.skip_readonly_check = skipped;
        result
    }

    fn reset(&self) -> Result<(), Reported> {
        let _one = LOCK_RESET_GTID_TABLE.lock();
        in_own_transaction(true, |thd, table| {
            let run = |thd: &mut Thd, table: &mut Table| {
                table.ha_rnd_init(thd, true)?;
                loop {
                    match table.ha_rnd_next(thd) {
                        Ok(()) => table.ha_delete_row(thd, 0)?,
                        Err(HaError::END_OF_FILE) => return Ok(()),
                        Err(HaError::RECORD_DELETED) => {}
                        Err(e) => return Err(e),
                    }
                }
            };
            let result = run(thd, table);
            let _ = table.ha_index_or_rnd_end();
            result.map_err(|e| table.print_error(thd, e))
        })
    }

    fn fetch_gtids(&self) -> Result<GtidSet, Reported> {
        in_own_transaction(false, |thd, table| {
            let mut set = GtidSet::default();
            let mut read = table.ha_rnd_init(thd, true).and_then(|()| table.ha_rnd_next(thd));
            loop {
                match read {
                    Ok(()) => {
                        let (tsid, iv) = get_gtid_interval(thd, table)?;
                        set.add_interval(&tsid, iv);
                    }
                    Err(HaError::END_OF_FILE) => break,
                    Err(HaError::RECORD_DELETED) => {}
                    Err(e) => {
                        let _ = table.ha_index_or_rnd_end();
                        return Err(table.print_error(thd, e));
                    }
                }
                read = table.ha_rnd_next(thd);
            }
            let _ = table.ha_index_or_rnd_end();
            Ok(set)
        })
    }

    /// `compress`: intervals that follow each other become one, each run of them in a transaction of its own.
    fn compress(&self) -> Result<(), Reported> {
        loop {
            let _one = LOCK_RESET_GTID_TABLE.lock();
            if in_own_transaction(true, compress_first_consecutive_range)? {
                return Ok(());
            }
        }
    }
}

/// `compress_first_consecutive_range`: `true` when it came to the end of the table.
fn compress_first_consecutive_range(thd: &mut Thd, table: &mut Table) -> Result<bool, Reported> {
    let mut run: Option<(Tsid, Interval)> = None;
    let mut found = false;
    let mut complete = false;
    let mut read = table
        .ha_index_init(thd, 0, true)
        .and_then(|()| table.ha_index_first(thd));
    let mut failed = None;
    loop {
        match read {
            Ok(()) => {}
            Err(HaError::END_OF_FILE) => {
                complete = true;
                break;
            }
            Err(e) => {
                failed = Some(e);
                break;
            }
        }
        let (tsid, iv) = get_gtid_interval(thd, table)?;
        match &mut run {
            Some((of, whole)) if *of == tsid && whole.end == iv.start => {
                found = true;
                whole.end = iv.end;
                if let Err(e) = table.ha_delete_row(thd, 0) {
                    failed = Some(e);
                    break;
                }
            }
            _ if found => break,
            _ => run = Some((tsid, iv)),
        }
        read = table.ha_index_next(thd);
    }
    let _ = table.ha_index_or_rnd_end();
    if let Some(e) = failed {
        return Err(table.print_error(thd, e));
    }
    if let Some((tsid, iv)) = run.filter(|_| found) {
        update_row(thd, table, &tsid, iv)?;
    }
    Ok(complete)
}

/// `update_row`: the row that begins the interval ends with it.
fn update_row(thd: &mut Thd, table: &mut Table, tsid: &Tsid, iv: Interval) -> Result<(), Reported> {
    table.restore_default_values();
    fields_of(thd, table, tsid, iv);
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
    let updated = table.ha_index_read_idx(thd, 0, 0, range).and_then(|()| {
        table.store_record();
        put_number(thd, table, INTERVAL_END, Some(iv.end as u64 - 1));
        table.ha_update_row(thd)
    });
    updated.map_err(|e| table.print_error(thd, e))
}
