// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/log/log0ddl.cc, storage/innobase/include/log0ddl.h.
//! The DDL log, `mysql.innodb_ddl_log`: what is to be done to files and trees when a statement of DDL has ended, well or not.
//!
//! Who makes a file first writes a record, in a transaction of its own, that it is to be deleted, and takes the record back in the
//! transaction of the dictionary. Who drops a file writes that record in the transaction of the dictionary. So whatever is left once
//! that has ended has to be done: [`replay_by_thread_id`], or after a crash [`recover`].

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::btr0btr::btr_free_if_exists;
use crate::db0err::*;
use crate::dict0dict::*;
use crate::dict0mem::*;
use crate::dict0persist::{dict_persist_evict, dict_persist_remove};
use crate::dict0sdi::DICT_SDI_TABLE_ID_BASE;
use crate::fil0fil::*;
use crate::fsp0types::fsp_is_undo_tablespace;
use crate::log0log::log_sys;
use crate::mach0data::*;
use crate::row0sys::*;
use crate::srv0srv::*;
use crate::trx0trx::*;
use crate::undo::*;
use crate::univ::*;

/// `dict_sys->ddl_log`
const DDL_LOG_ID: table_id_t = 5;

/// `Log_Type`
pub const FREE_TREE_LOG: u32 = 1;
pub const DELETE_SPACE_LOG: u32 = 2;
pub const RENAME_SPACE_LOG: u32 = 3;
pub const DROP_LOG: u32 = 4;
pub const RENAME_TABLE_LOG: u32 = 5;
pub const REMOVE_CACHE_LOG: u32 = 6;
pub const DELETE_SCHEMA_DIRECTORY_LOG: u32 = 9;

/// `DDL_Record`. A renaming has the name that there is now as the old one, and the name to go back to as the new one.
#[derive(Clone, Debug, Default)]
pub struct DDL_Record {
    pub id: u64,
    pub thread_id: u64,
    pub typ: u32,
    pub space_id: Option<space_id_t>,
    pub page_no: Option<page_no_t>,
    pub index_id: Option<index_id_t>,
    pub table_id: Option<table_id_t>,
    pub old_file_path: Option<String>,
    pub new_file_path: Option<String>,
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// `Log_DDL::next_id`
pub fn ddl_log_next_id() -> u64 {
    NEXT_ID.fetch_add(1, Relaxed)
}

/// `None` while the dictionary is being made.
pub fn ddl_log_table() -> Option<Arc<dict_table_t>> {
    dict_sys().get(DDL_LOG_ID)
}

/// `DDL_Log_Table::insert`
pub fn ddl_log_insert(rec: &DDL_Record, trx: &mut trx_t) -> DbResult<()> {
    let Some(table) = ddl_log_table() else { return Ok(()) };
    let four = |v: Option<u32>| v.map(|v| v.to_be_bytes());
    let eight = |v: Option<u64>| v.map(|v| v.to_be_bytes());
    let (id, thread_id, typ) = (eight(Some(rec.id)), eight(Some(rec.thread_id)), four(Some(rec.typ)));
    let (space_id, page_no) = (four(rec.space_id), four(rec.page_no));
    let (index_id, table_id) = (eight(rec.index_id), eight(rec.table_id));
    let text = |v: &'_ Option<String>| v.as_ref().map(|s| s.clone().into_bytes());
    let (old, new) = (text(&rec.old_file_path), text(&rec.new_file_path));
    let row = [
        id.as_ref().map(|b| &b[..]),
        thread_id.as_ref().map(|b| &b[..]),
        typ.as_ref().map(|b| &b[..]),
        space_id.as_ref().map(|b| &b[..]),
        page_no.as_ref().map(|b| &b[..]),
        index_id.as_ref().map(|b| &b[..]),
        table_id.as_ref().map(|b| &b[..]),
        old.as_deref(),
        new.as_deref(),
    ];
    sys_insert(&table, &row, trx)
}

/// Writes the record so that it is there whatever becomes of the statement.
pub fn ddl_log_insert_committed(rec: &DDL_Record) -> DbResult<()> {
    in_own_trx(|trx| ddl_log_insert(rec, trx))
}

fn in_own_trx(f: impl FnOnce(&mut trx_t) -> DbResult<()>) -> DbResult<()> {
    let mut trx = trx_t::new();
    let done = f(&mut trx);
    if done.is_err() {
        trx.rollback()?;
        return done;
    }
    trx.commit_low()?;
    log_sys().write_up_to(trx.commit_lsn, true);
    Ok(())
}

/// `Log_DDL::delete_by_id`
pub fn ddl_log_delete(id: u64, trx: &mut trx_t) -> DbResult<()> {
    let Some(table) = ddl_log_table() else { return Ok(()) };
    sys_delete(&table, &[&id.to_be_bytes()], trx)
}

/// `DDL_Log_Table::search_all`, `convert_to_ddl_record`: the newest first
fn search_all() -> DbResult<Vec<DDL_Record>> {
    let mut found = Vec::new();
    let Some(table) = ddl_log_table() else { return Ok(found) };
    sys_select(&table, &[], |row| {
        let four = |n: usize| row[n].as_ref().map(|v| mach_read_from_4(v, 0));
        let eight = |n: usize| row[n].as_ref().map(|v| mach_read_from_8(v, 0));
        let text = |n: usize| row[n].as_ref().map(|v| String::from_utf8_lossy(v).into_owned());
        found.push(DDL_Record {
            id: eight(0).unwrap_or(0),
            thread_id: eight(1).unwrap_or(0),
            typ: four(2).unwrap_or(0),
            space_id: four(3),
            page_no: four(4),
            index_id: eight(5),
            table_id: eight(6),
            old_file_path: text(7),
            new_file_path: text(8),
        });
    })?;
    found.reverse();
    Ok(found)
}

/// `Log_DDL::replay`. `rm_dir` deletes the directory of a database.
fn replay(rec: &DDL_Record, rm_dir: &mut dyn FnMut(&str)) -> DbResult<()> {
    let space = rec.space_id.unwrap_or(SPACE_UNKNOWN);
    match rec.typ {
        FREE_TREE_LOG => {
            if fil_space_get(space).is_some() {
                let page = page_id_t::new(space, rec.page_no.unwrap_or(FIL_NULL));
                btr_free_if_exists(page, rec.index_id.unwrap_or(0), true)?;
            }
        }
        DELETE_SPACE_LOG => {
            dict_sys().remove(DICT_SDI_TABLE_ID_BASE | space as u64);
            let path = rec.old_file_path.as_deref().unwrap_or_default();
            let delete = || {
                let is_there =
                    fil_space_get(space).is_some() || fil_ibd_open(space, &fil_path_to_space_name(path), path).is_ok();
                if is_there { fil_delete_tablespace(space) } else { Ok(()) }
            };
            match space != TRX_SYS_SPACE && fsp_is_undo_tablespace(space) {
                true => undo_spaces().delete_file(space, delete)?,
                false => delete()?,
            }
        }
        RENAME_SPACE_LOG => {
            // `fil_op_replay_rename_for_ddl`
            let (Some(from), Some(to)) = (&rec.old_file_path, &rec.new_file_path) else {
                return Ok(());
            };
            if fil_space_get(space).is_none() && fil_ibd_open(space, &fil_path_to_space_name(from), from).is_err() {
                return Ok(());
            }
            let _ = fil_rename_tablespace(space, &fil_path_to_space_name(to), to);
        }
        DELETE_SCHEMA_DIRECTORY_LOG => rm_dir(rec.old_file_path.as_deref().unwrap_or_default()),
        DROP_LOG => dict_persist_remove(rec.table_id.unwrap_or(0)),
        // The cache is filled anew from the dictionary.
        RENAME_TABLE_LOG | REMOVE_CACHE_LOG => dict_persist_evict(rec.table_id.unwrap_or(0)),
        _ => (),
    }
    Ok(())
}

fn replay_all(records: Vec<DDL_Record>, rm_dir: &mut dyn FnMut(&str)) -> DbResult<()> {
    if records.is_empty() {
        return Ok(());
    }
    {
        let _no_purge = dict_sys().operation_lock.write();
        records.iter().try_for_each(|r| replay(r, rm_dir))?;
    }
    // `delete_by_ids`
    in_own_trx(|trx| records.iter().try_for_each(|r| ddl_log_delete(r.id, trx)))
}

/// `Log_DDL::replay_by_thread_id`: the statement of a session has ended.
pub fn replay_by_thread_id(thread_id: u64, rm_dir: &mut dyn FnMut(&str)) -> DbResult<()> {
    if srv_read_only_mode() || srv_force_recovery() > 0 {
        return Ok(());
    }
    let all = search_all()?.into_iter().filter(|r| r.thread_id == thread_id);
    replay_all(all.collect(), rm_dir)
}

/// `Log_DDL::recover`: after a crash, once the dictionary is right again
pub fn recover(rm_dir: &mut dyn FnMut(&str)) -> DbResult<()> {
    if srv_read_only_mode() || srv_force_recovery() >= SRV_FORCE_NO_TRX_UNDO {
        return Ok(());
    }
    let all = search_all()?;
    NEXT_ID.fetch_max(all.first().map_or(0, |r| r.id) + 1, Relaxed);
    replay_all(all, rm_dir)
}
