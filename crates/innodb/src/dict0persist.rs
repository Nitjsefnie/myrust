// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/dict/dict0dict.cc (dict_persist_t, DDTableBuffer, AutoIncPersister,
// dict_table_autoinc_log, dict_persist_to_dd_table_buffer), storage/innobase/srv/srv0start.cc (srv_dict_recover_on_restart).
//! What changes of a table without a change of the dictionary: how far its AUTO_INCREMENT went. Every new greatest value is logged with
//! the row that has it, and written to the table `mysql.innodb_dynamic_metadata` before a checkpoint leaves the log behind.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering::Relaxed;

use crate::btr0cur::*;
use crate::data0data::*;
use crate::data0type::*;
use crate::db0err::*;
use crate::dict0dict::*;
use crate::dict0mem::*;
use crate::log0log::*;
use crate::log0recv::PersistentTableMetadata;
use crate::mach0data::*;
use crate::mtr0mtr::*;
use crate::mtr0types::MLOG_TABLE_DYNAMIC_META;
use crate::page0cur::*;
use crate::page0page::*;
use crate::rem0rec::*;
use crate::row0row::*;
use crate::row0sel::*;
use crate::row0upd::upd_t;
use crate::srv0srv::*;
use crate::univ::*;

/// The number of `mysql.innodb_dynamic_metadata`: it is the second table of the dictionary.
const DYNAMIC_METADATA_ID: table_id_t = 2;
const PM_TABLE_AUTO_INC: u8 = 2;

#[derive(Default)]
struct Persist {
    /// Version and counter of tables whose rows of the table are older
    dirty: HashMap<table_id_t, (u64, u64)>,
    /// The same that the table and the log had at the start, or a table that left the cache, for who opens it next
    loaded: HashMap<table_id_t, (u64, u64)>,
}

static PERSIST: std::sync::LazyLock<parking_lot::Mutex<Persist>> = std::sync::LazyLock::new(Default::default);

/// `row_get_autoinc_counter`: the value of the column in an entry of the clustered index
pub(crate) fn row_get_autoinc_counter(index: &dict_index_t, entry: &dtuple_t) -> Option<u64> {
    let col = index.table.autoinc_col?;
    let pos = index.get_col_pos(col, false, false)?;
    let typ = &index.table.cols[col].typ;
    counter_of(entry.field(pos)?, typ)
}

/// `row_upd_get_new_autoinc_counter`: the new value of the column in an update of the clustered index
pub(crate) fn row_upd_get_new_autoinc_counter(index: &dict_index_t, update: &upd_t) -> Option<u64> {
    let col = index.table.autoinc_col?;
    let pos = index.get_col_pos(col, false, false)?;
    let n = update.fields.iter().position(|f| f.field_no == pos)?;
    counter_of(update.vals.field(n)?, &index.table.cols[col].typ)
}

fn counter_of(v: &[u8], typ: &dtype_t) -> Option<u64> {
    Some(match typ.mtype {
        DATA_INT => {
            let n = v.iter().fold(0, |n, b| n << 8 | u64::from(*b));
            // Of a signed number the first bit is the other way round: what is below it is negative.
            let bias = if typ.prtype & DATA_UNSIGNED != 0 {
                0
            } else {
                1 << (8 * v.len() - 1)
            };
            n.saturating_sub(bias)
        }
        _ if v.len() == 4 => f32::from_le_bytes(v.try_into().ok()?) as u64,
        _ => f64::from_le_bytes(v.try_into().ok()?) as u64,
    })
}

/// `dict_table_autoinc_log`: the row comes with the mini-transaction.
pub(crate) fn dict_table_autoinc_log(mtr: &mut mtr_t, table: &dict_table_def, value: u64) {
    if value == 0 || table.is_temporary() || table.state.autoinc_persisted.fetch_max(value, Relaxed) >= value {
        return;
    }
    let mut p = PERSIST.lock();
    let known = p.dirty.entry(table.id).or_default();
    *known = (*known).max((table.version, value));
    drop(p);
    let mut b = Vec::new();
    mach_u64_write_much_compressed(&mut b, table.id);
    mach_u64_write_much_compressed(&mut b, table.version);
    b.extend(metadata(value));
    if mtr.log.is_on() {
        mtr.log.buf.push(MLOG_TABLE_DYNAMIC_META);
        mtr.log.buf.extend(b);
        mtr.log.n_recs += 1;
    }
}

/// `AutoIncPersister::write`
fn metadata(autoinc: u64) -> Vec<u8> {
    let mut b = vec![PM_TABLE_AUTO_INC];
    mach_u64_write_much_compressed(&mut b, autoinc);
    b
}

/// `DDTableBuffer::replace`, and without metadata `remove`. The table has no undo logs and no locks.
fn replace(table: &dict_table_t, id: table_id_t, new: Option<(u64, &[u8])>) -> DbResult<()> {
    let index = table.first_index();
    let flags = BTR_NO_LOCKING_FLAG | BTR_KEEP_SYS_FLAG | BTR_NO_UNDO_LOG_FLAG;
    let id = id.to_be_bytes();
    let mut row = dtuple_t::default();
    row_init(&mut row, table);
    row.set_field(0, Some(&id));
    row.set_field(table.sys_col_no(DATA_TRX_ID), Some(&[0; 6]));
    row.set_field(table.sys_col_no(DATA_ROLL_PTR), Some(&[0; 7]));
    if let Some((version, data)) = new {
        row.set_field(1, Some(&version.to_be_bytes()));
        row.set_field(2, Some(data));
    }
    let mut entry = dtuple_t::default();
    row_build_index_entry(&mut entry, &row, None, index)?;
    let mut mtr = mtr_t::start();
    let mut cursor = btr_cur_t::default();
    btr_cur_search_to_nth_level(&mut mtr, index, 0, &entry, PAGE_CUR_LE, BTR_MODIFY_TREE, &mut cursor)?;
    if cursor.low_match >= 1 && page_rec_is_user_rec(cursor.rec) {
        btr_cur_pessimistic_delete(&mut mtr, false, index, &mut cursor, flags, false)?;
    }
    if new.is_none() {
        return Ok(());
    }
    // A crash in between loses nothing: the log still has it.
    mtr.restart();
    let mut offsets = Offsets::new();
    let mut cursor = btr_cur_t::default();
    btr_cur_search_to_nth_level(&mut mtr, index, 0, &entry, PAGE_CUR_LE, BTR_MODIFY_TREE, &mut cursor)?;
    match btr_cur_optimistic_insert(&mut mtr, flags, index, &mut cursor, &mut offsets, &mut entry, None) {
        Err(dberr_t::DB_FAIL) => {
            btr_cur_pessimistic_insert(&mut mtr, flags, index, &mut cursor, &mut offsets, &mut entry, None).map(|_| ())
        }
        r => r.map(|_| ()),
    }
}

/// `dict_persist_to_dd_table_buffer`. No record of the log before the result is needed for a counter any more.
pub(crate) fn dict_persist_to_dd_table_buffer() -> lsn_t {
    if srv_read_only_mode() {
        return log_sys().get_lsn();
    }
    static ONE: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    let _one = ONE.lock();
    let mut p = PERSIST.lock();
    let lsn = log_sys().get_lsn();
    let dirty = std::mem::take(&mut p.dirty);
    drop(p);
    if dirty.is_empty() {
        return lsn;
    }
    let table = dict_sys().get(DYNAMIC_METADATA_ID);
    let mut left = Vec::new();
    for (id, (version, value)) in dirty {
        let done = table
            .as_ref()
            .map(|t| replace(t, id, Some((version, &metadata(value)))));
        if !matches!(done, Some(Ok(()))) {
            left.push((id, (version, value)));
        }
    }
    if left.is_empty() {
        return lsn;
    }
    // The dictionary is not there yet: the log has to stay.
    PERSIST.lock().dirty.extend(left);
    log_sys().last_checkpoint_lsn()
}

/// A table is gone, and its number does not come again.
pub(crate) fn dict_persist_remove(id: table_id_t) {
    let mut p = PERSIST.lock();
    p.dirty.remove(&id);
    p.loaded.remove(&id);
    drop(p);
    if let Some(t) = dict_sys().get(DYNAMIC_METADATA_ID) {
        // A row too many does no harm.
        let _ = replace(&t, id, None);
    }
}

/// `srv_dict_recover_on_restart`, `dict_table_load_dynamic_metadata`: reads the table, and adds what recovery found in the log.
pub fn dict_persist_load(recovered: &BTreeMap<table_id_t, PersistentTableMetadata>) -> DbResult<()> {
    let table = dict_sys().get(DYNAMIC_METADATA_ID).ok_or(dberr_t::DB_TABLE_NOT_FOUND)?;
    let index = table.first_index();
    let mut found: HashMap<table_id_t, (u64, u64)> = HashMap::new();
    row_scan_index(&crate::buf0buf::buf_pool(), index, |p, rec, offsets| {
        let field = |n: usize| rec_get_nth_field(p, rec, offsets, index, n).unwrap_or_default();
        let (id, version) = (mach_read_from_8(field(0), 0), mach_read_from_8(field(3), 0));
        let mut r = Reader::new(field(4));
        // A damaged index may be named first: 1, how many, tablespace and number of each.
        let mut kind = r.u8();
        if kind == Some(1) {
            for _ in 0..r.u8().unwrap_or(0) {
                let _ = (r.u32(), r.u64());
            }
            kind = r.u8();
        }
        if kind == Some(PM_TABLE_AUTO_INC)
            && let Some(autoinc) = r.much_compressed()
        {
            found.insert(id, (version, autoinc));
        }
        Ok(true)
    })?;
    let mut p = PERSIST.lock();
    for (&id, m) in recovered.iter().filter(|(_, m)| m.autoinc > 0) {
        let known = found.entry(id).or_default();
        if m.version > known.0 || m.version == known.0 && m.autoinc > known.1 {
            *known = (m.version, m.autoinc);
            p.dirty.insert(id, *known);
        }
    }
    p.loaded = found;
    Ok(())
}

/// The greatest AUTO_INCREMENT that the table is known to have had: `said` in the dictionary, or later. What an older version of the table
/// had does not count: the statement that changed it has said where to go on.
pub fn dict_table_autoinc_loaded(table: &dict_table_t, said: u64) -> u64 {
    let loaded = PERSIST.lock().loaded.remove(&table.id);
    let value = loaded.filter(|l| l.0 >= table.version).map_or(said, |l| l.1.max(said));
    table.state.autoinc_persisted.fetch_max(value, Relaxed);
    value
}

/// Removes a table from the cache that the dictionary may still have as it is: its counter is kept.
pub fn dict_persist_evict(id: table_id_t) {
    if let Some(table) = dict_sys().get(id) {
        let next = *table.state.autoinc.enter();
        if next > 0 {
            let mut p = PERSIST.lock();
            let known = p.loaded.entry(id).or_default();
            *known = (*known).max((table.version, next - 1));
        }
    }
    dict_sys().evict(id);
}

pub(crate) fn dict_persist_close() {
    *PERSIST.lock() = Persist::default();
}
