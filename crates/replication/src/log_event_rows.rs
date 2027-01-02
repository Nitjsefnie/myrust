// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/log_event.cc (Table_map_log_event, Rows_log_event::do_apply_event, do_index_scan_and_update, do_table_scan_and_update,
// slave_rows_error_report), sql/rpl_utility.cc.

//! Applying the events of rows: the table is opened with the first of a statement, and closed with its last.

use crate::rpl_applier::{Applied, Applier, Failed, statement_error};
use crate::rpl_record::*;
use binlog::session_log;
use binlog_event::rows_event::*;
use binlog_event::*;
use errors::*;
use handler::*;
use session::query_options::*;
use session::{GLOBAL, MODE_NO_AUTO_VALUE_ON_ZERO, Reported, Thd};
use sql::rpl_sys_table_access::{close_tables, open_tables};
use std::collections::HashMap;

/// `REPLICA_EXEC_MODE_IDEMPOTENT`
const IDEMPOTENT: u64 = 1;

/// A table of the source, by the number it has in the events
struct Mapped {
    db: Vec<u8>,
    table: Vec<u8>,
    columns: Vec<ColumnDef>,
    /// A filter says that its rows are not applied.
    filtered: bool,
}

/// `m_table_map`
#[derive(Default)]
pub struct TableMaps(HashMap<u64, Mapped>);

impl TableMaps {
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

/// The tables of the statement whose rows come in
#[derive(Default)]
pub struct RowsApplier {
    tables: HashMap<u64, Box<Table>>,
}

/// How the row is found that is to be changed: `decide_row_lookup_algorithm_and_key`
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lookup {
    /// The key names one row.
    Unique(u32),
    Index(u32),
    Scan,
}

fn decide_lookup(share: &TableShare, present: &[bool]) -> Lookup {
    let has_all = |key: &Key| {
        key.key_part
            .iter()
            .all(|p| present.get(usize::from(p.field_index)).is_some_and(|p| *p))
    };
    let is_whole = |key: &Key| {
        key.key_part
            .iter()
            .all(|p| u32::from(p.length) >= share.fields[usize::from(p.field_index)].key_length())
    };
    // HA_FULLTEXT, HA_SPATIAL, HA_MULTI_VALUED_KEY
    let is_plain = |key: &Key| key.flags & (128 | 1024 | 1 << 19) == 0 && key.is_visible;
    if share.has_primary_key() && has_all(&share.keys[share.primary_key as usize]) {
        let key = &share.keys[share.primary_key as usize];
        return match is_whole(key) {
            true => Lookup::Unique(share.primary_key),
            false => Lookup::Index(share.primary_key),
        };
    }
    let nullable = |key: &Key| {
        key.key_part
            .iter()
            .any(|p| share.fields[usize::from(p.field_index)].is_nullable())
    };
    let usable = || {
        let keys = share.keys.iter().enumerate();
        keys.filter(|(_, key)| is_plain(key) && has_all(key))
    };
    if let Some((i, key)) = usable().find(|(_, key)| key.flags & 1 != 0 && !nullable(key)) {
        return match is_whole(key) {
            true => Lookup::Unique(i as u32),
            false => Lookup::Index(i as u32),
        };
    }
    match usable().next() {
        Some((i, _)) => Lookup::Index(i as u32),
        None => Lookup::Scan,
    }
}

/// `record_compare`: whether `record[0]` has the values of `record[1]` in the columns that the event has.
fn is_wanted(table: &Table, present: &[bool]) -> bool {
    let share = &table.share;
    let (row, wanted) = (&table.record[0], &table.record[1]);
    let fields = share.fields.iter().zip(present);
    fields.filter(|(f, p)| **p && !f.is_virtual_gcol()).all(|(field, _)| {
        match (field.is_null(row), field.is_null(wanted)) {
            (true, true) => true,
            (false, false) => field.cmp_binary(row, wanted, u32::MAX).is_eq(),
            _ => false,
        }
    })
}

/// The row that the image before in `record[0]` tells of comes into `record[0]`, where the engine can change it.
fn find_row(thd: &mut Thd, table: &mut Table, present: &[bool]) -> HaResult<()> {
    let lookup = decide_lookup(&table.share, present);
    table.store_record();
    let index = match lookup {
        Lookup::Unique(i) | Lookup::Index(i) => i,
        Lookup::Scan => {
            table.ha_rnd_init(thd, true)?;
            loop {
                match table.ha_rnd_next(thd) {
                    Ok(()) if is_wanted(table, present) => return Ok(()),
                    Ok(()) | Err(HaError::RECORD_DELETED) => {}
                    Err(e) => return Err(e),
                }
            }
        }
    };
    let share = table.share.clone();
    let key = &share.keys[index as usize];
    let length = key.key_part.iter().map(|p| u32::from(p.store_length)).sum();
    let mut image = vec![0; length as usize];
    key_copy(&mut image, &table.record[1], &share.fields, key, length);
    table.ha_index_init(thd, index, false)?;
    let range = KeyRange {
        key: &image,
        keypart_map: (1 << key.key_part.len()) - 1,
        flag: RkeyFunction::ReadKeyExact,
    };
    let mut read = table.ha_index_read(thd, range);
    loop {
        read?;
        if lookup == Lookup::Unique(index) || is_wanted(table, present) {
            return Ok(());
        }
        read = table.ha_index_next_same(thd, &image);
    }
}

/// The name of an engine's error, as the message has it
fn handler_error(e: HaError) -> String {
    let name = match e.0 {
        120 => "HA_ERR_KEY_NOT_FOUND",
        121 => "HA_ERR_FOUND_DUPP_KEY",
        134 => "HA_ERR_RECORD_DELETED",
        135 => "HA_ERR_RECORD_FILE_FULL",
        137 => "HA_ERR_END_OF_FILE",
        141 => "HA_ERR_FOUND_DUPP_UNIQUE",
        146 => "HA_ERR_LOCK_WAIT_TIMEOUT",
        149 => "HA_ERR_LOCK_DEADLOCK",
        151 => "HA_ERR_NO_REFERENCED_ROW",
        152 => "HA_ERR_ROW_IS_REFERENCED",
        160 => "HA_ERR_TABLE_READONLY",
        171 => "HA_ERR_CORRUPT_EVENT",
        other => return format!("<unknown> ({other})"),
    };
    name.to_owned()
}

impl RowsApplier {
    /// The statement is over, or the transaction cannot go on.
    pub fn close(&mut self, thd: &mut Thd, good: bool) -> Option<Reported> {
        if self.tables.is_empty() {
            return None;
        }
        let tables = std::mem::take(&mut self.tables).into_values().collect();
        let ended = match good {
            true => session_log::statement_ends(thd).and_then(|()| sql::transaction::trans_commit_stmt(thd)),
            false => {
                let _ = session_log::statement_ends(thd);
                sql::transaction::trans_rollback_stmt(thd);
                Ok(())
            }
        };
        close_tables(thd, tables);
        ended.err()
    }
}

impl Applier<'_> {
    /// `Table_map_log_event::do_apply_event`
    pub(crate) fn apply_table_map(&mut self, map: &TableMapEvent) -> Applied {
        let rli = self.channel.rli.lock();
        let db = rli.filter.rewrite(&map.db).to_vec();
        let allowed =
            rli.filter.db_ok(Some(&db), false) && (!rli.filter.is_on() || rli.filter.tables_ok(&[(&db, &map.table)]));
        drop(rli);
        let Some(columns) = columns_of(map) else {
            return Err(Failed::Error {
                number: ER_REPLICA_CORRUPT_EVENT,
                text: error!(ER_REPLICA_CORRUPT_EVENT),
            });
        };
        let mapped = Mapped {
            db,
            table: map.table.clone(),
            columns,
            filtered: !allowed,
        };
        self.maps.0.insert(map.table_id, mapped);
        Ok(())
    }

    /// The tables that the statement names are opened and locked, all of them with the first event of rows.
    fn open_mapped(&mut self) -> Applied {
        let wanted: Vec<(u64, String, String)> = {
            let maps = self.maps.0.iter().filter(|(_, m)| !m.filtered);
            let text = |t: &[u8]| String::from_utf8_lossy(t).into_owned();
            maps.map(|(id, m)| (*id, text(&m.db), text(&m.table))).collect()
        };
        let names: Vec<_> = wanted
            .iter()
            .map(|(_, db, table)| (db.as_str(), table.as_str()))
            .collect();
        let tables = open_tables(self.thd, &names).map_err(|r| self.failed(r, None))?;
        let shares = tables.iter().map(|t| {
            let trans = t.state.cached_table_flags & HA_NO_TRANSACTIONS == 0;
            (t.share.clone(), trans)
        });
        let shares = shares.collect();
        session_log::log_rows_of(self.thd, shares);
        for ((id, db, name), mut table) in wanted.into_iter().zip(tables) {
            let bad = incompatible_column(&self.maps.0[&id].columns, &table.share);
            table.use_all_columns();
            table.next_number_field = table.share.found_next_number_field;
            self.rows.tables.insert(id, table);
            if let Some((i, from, to)) = bad {
                let text = error!(ER_SERVER_REPLICA_CONVERSION_FAILED, i as u32, &db, &name, &from, &to);
                return Err(Failed::Error {
                    number: ER_SERVER_REPLICA_CONVERSION_FAILED,
                    text,
                });
            }
        }
        Ok(())
    }

    /// `Rows_log_event::do_apply_event`
    pub(crate) fn apply_rows(&mut self, event: &RowsEvent, header: &Header) -> Applied {
        let ends = event.flags & STMT_END_F != 0;
        let Some(mapped) = self.maps.0.get(&event.table_id) else {
            // The event of a statement without a change only ends it.
            return Ok(());
        };
        let filtered = mapped.filtered;
        if !filtered {
            if self.rows.tables.is_empty() {
                self.open_mapped()?;
            }
            let option = |bits: &mut u64, flag: u16, option: u64| match event.flags & flag {
                0 => *bits &= !option,
                _ => *bits |= option,
            };
            let bits = &mut self.thd.variables.option_bits;
            option(bits, NO_FOREIGN_KEY_CHECKS_F, OPTION_NO_FOREIGN_KEY_CHECKS);
            option(bits, RELAXED_UNIQUE_CHECKS_F, OPTION_RELAXED_UNIQUE_CHECKS);
            let mode = self.thd.variables.sql_mode;
            self.thd.variables.sql_mode = MODE_NO_AUTO_VALUE_ON_ZERO;
            let applied = self.apply_each_row(event, header);
            self.thd.variables.sql_mode = mode;
            applied?;
        }
        if ends {
            if let Some(r) = self.rows.close(self.thd, true) {
                return Err(self.failed(r, None));
            }
            self.maps.clear();
        }
        Ok(())
    }

    fn apply_each_row(&mut self, event: &RowsEvent, header: &Header) -> Applied {
        let mapped = &self.maps.0[&event.table_id];
        let Some(table) = self.rows.tables.get_mut(&event.table_id) else {
            return Ok(());
        };
        let share = table.share.clone();
        // Which columns of this table the image before tells of
        let mut present = vec![false; share.fields.len()];
        let fields = logged_fields(&share).map(|f| usize::from(f.field_index));
        for (i, field) in fields.enumerate().take(mapped.columns.len()) {
            present[field] = is_set(&event.columns_before, i);
        }
        let thd = &mut *self.thd;
        let mut rest = &event.rows[..];
        let (writes, deletes) = (
            event.type_code == LogEventType::WRITE_ROWS_EVENT,
            event.type_code == LogEventType::DELETE_ROWS_EVENT,
        );
        let idempotent = GLOBAL.replica_exec_mode.get() == IDEMPOTENT;
        let mut failed = None;
        while !rest.is_empty() && failed.is_none() {
            if self.channel.sql.is_killed(&thd.shared) {
                return Err(Failed::Stopped);
            }
            thd.set_query(None);
            let after = |image| match event.type_code {
                LogEventType::PARTIAL_UPDATE_ROWS_EVENT => image,
                _ => Image::Plain,
            };
            let mut unpack = |thd: &mut Thd, table: &mut Table, bits: &[u8], image: Image| {
                let row = &mut table.record[0];
                let unpacked = unpack_row(thd, &share, row, &mapped.columns, bits, rest, image);
                match unpacked {
                    Ok(Some(length)) => {
                        rest = &rest[length..];
                        Ok(())
                    }
                    _ => Err(HaError::CORRUPT_EVENT),
                }
            };
            table.restore_default_values();
            let done = if writes {
                unpack(thd, table, &event.columns_after, Image::Plain).and_then(|()| {
                    table.autoinc_field_has_explicit_non_null_value.set(true);
                    match table.ha_write_row(thd) {
                        Err(HaError::FOUND_DUPP_KEY | HaError::FOUND_DUPP_UNIQUE) if idempotent => {
                            replace_row(thd, table)
                        }
                        done => done,
                    }
                })
            } else {
                let before = unpack(thd, table, &event.columns_before, Image::Plain);
                let found = before.and_then(|()| find_row(thd, table, &present));
                let changed = match (found, deletes) {
                    (Err(e), deletes) => {
                        // The image after is passed over.
                        let skipped = if deletes {
                            Ok(())
                        } else {
                            unpack(thd, table, &event.columns_after, after(Image::PassedOver))
                        };
                        skipped.and(Err(e))
                    }
                    (Ok(()), true) => table.ha_delete_row(thd, 0),
                    (Ok(()), false) => {
                        table.store_record();
                        unpack(thd, table, &event.columns_after, after(Image::Partial)).and_then(|()| {
                            match table.ha_update_row(thd) {
                                Err(HaError::RECORD_IS_THE_SAME) => Ok(()),
                                done => done,
                            }
                        })
                    }
                };
                let _ = table.ha_index_or_rnd_end();
                changed
            };
            failed = match done {
                Err(HaError::END_OF_FILE) => Some(HaError::KEY_NOT_FOUND),
                Err(e) => Some(e),
                Ok(()) => None,
            };
            if idempotent && matches!(failed, Some(HaError::KEY_NOT_FOUND | HaError::RECORD_DELETED)) {
                failed = None;
            }
            if let Some(e) = failed
                && crate::is_skipped_error(mysql_errno_of(thd, table, e))
            {
                thd.da().reset_status();
                thd.da().reset_conditions();
                failed = None;
            }
        }
        let Some(e) = failed else { return Ok(()) };
        if !self.thd.da().is_error() {
            let table = self.rows.tables.get_mut(&event.table_id).expect("used above");
            let _ = table.print_error(self.thd, e);
        }
        Err(self.rows_error(event, header, e))
    }

    /// `slave_rows_error_report`
    fn rows_error(&mut self, event: &RowsEvent, header: &Header, e: HaError) -> Failed {
        let (number, message) = statement_error(self.thd);
        let mapped = &self.maps.0[&event.table_id];
        let log = if self.source_log.is_empty() {
            "FIRST"
        } else {
            &self.source_log
        };
        let text = format!(
            "Could not execute {} event on table {}.{}; {}, Error_code: {number}; handler error {}; the event's source log {log}, end_log_pos {}",
            event.type_code.name(),
            String::from_utf8_lossy(&mapped.db),
            String::from_utf8_lossy(&mapped.table),
            String::from_utf8_lossy(&message),
            handler_error(e),
            header.log_pos
        );
        Failed::Error {
            number,
            text: text.into_bytes(),
        }
    }
}

/// The number that a client gets for the engine's error
fn mysql_errno_of(thd: &mut Thd, table: &mut Table, e: HaError) -> u32 {
    if !thd.da().is_error() {
        let _ = table.print_error(thd, e);
    }
    statement_error(thd).0
}

/// `Write_rows_log_event::write_row` in the mode IDEMPOTENT: each row that is in the way goes, then the new one comes.
fn replace_row(thd: &mut Thd, table: &mut Table) -> HaResult<()> {
    let share = table.share.clone();
    loop {
        let Some(index) = table.get_dup_key(thd, HaError::FOUND_DUPP_KEY) else {
            return Err(HaError::FOUND_DUPP_KEY);
        };
        table.store_record();
        let key = &share.keys[index as usize];
        let length = key.key_part.iter().map(|p| u32::from(p.store_length)).sum();
        let mut image = vec![0; length as usize];
        key_copy(&mut image, &table.record[1], &share.fields, key, length);
        let range = KeyRange {
            key: &image,
            keypart_map: (1 << key.key_part.len()) - 1,
            flag: RkeyFunction::ReadKeyExact,
        };
        table.ha_index_read_idx(thd, 0, index, range)?;
        table.ha_delete_row(thd, 0)?;
        let [row, new] = &mut table.record;
        row.copy_from(new);
        match table.ha_write_row(thd) {
            Err(HaError::FOUND_DUPP_KEY | HaError::FOUND_DUPP_UNIQUE) => {}
            done => return done,
        }
    }
}
