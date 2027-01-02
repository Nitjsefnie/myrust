// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/log/log0ddl.cc (Log_DDL::write_…).

//! What the statements of DDL of each session have yet to write into the DDL log (`innodb::log0ddl`): that goes along with the
//! transaction of the dictionary, which is made only when the statement ends.

use handler::{register_ddl, rm_dir_w_symlink};
use innodb::db0err::*;
use innodb::dict0crea::dict_drop_table_log;
use innodb::dict0mem::*;
use innodb::fil0fil::*;
use innodb::log0ddl::*;
use innodb::trx0trx::trx_t;
use innodb::univ::*;
use parking_lot::Mutex;
use session::Thd;
use std::collections::HashMap;
use std::sync::LazyLock;

/// Of one session
#[derive(Default)]
struct Pending {
    /// Records that are there and hold only if the statement fails
    delete: Vec<u64>,
    insert: Vec<DDL_Record>,
}

static PENDING: LazyLock<Mutex<HashMap<u64, Pending>>> = LazyLock::new(Mutex::default);

fn with_pending<T>(thd: &mut Thd, f: impl FnOnce(u64, &mut Pending) -> T) -> T {
    register_ddl(thd);
    let id = thd.shared.thread_id.into();
    f(id, PENDING.lock().entry(id).or_default())
}

/// A record of what is to be undone if the statement fails
fn write_undo(thd: &mut Thd, rec: DDL_Record) -> DbResult<()> {
    let id = ddl_log_next_id();
    let thread_id = with_pending(thd, |thread_id, p| {
        p.delete.push(id);
        thread_id
    });
    ddl_log_insert_committed(&DDL_Record { id, thread_id, ..rec })
}

/// `write_delete_space_log` before a file is made
pub fn write_delete_space_log(thd: &mut Thd, space: space_id_t, path: &str) -> DbResult<()> {
    let rec = DDL_Record {
        typ: DELETE_SPACE_LOG,
        space_id: Some(space),
        old_file_path: Some(path.into()),
        ..Default::default()
    };
    write_undo(thd, rec)
}

/// The same for a file that goes with the statement
pub fn drop_space_log(thd: &mut Thd, space: space_id_t, path: String) {
    let rec = DDL_Record {
        typ: DELETE_SPACE_LOG,
        space_id: Some(space),
        old_file_path: Some(path),
        ..Default::default()
    };
    write_later(thd, rec);
}

/// `write_delete_schema_directory_log`: the directory goes with the statement, or if the statement that makes it fails. `false`: there is no log yet.
pub fn write_delete_schema_directory_log(thd: &mut Thd, path: &str, is_drop: bool) -> DbResult<bool> {
    if ddl_log_table().is_none() {
        return Ok(false);
    }
    let rec = DDL_Record {
        typ: DELETE_SCHEMA_DIRECTORY_LOG,
        old_file_path: Some(path.into()),
        ..Default::default()
    };
    match is_drop {
        true => write_later(thd, rec),
        false => write_undo(thd, rec)?,
    }
    Ok(true)
}

/// `write_rename_space_log`, `write_rename_table_log`, before the file gets its new name
pub fn write_rename_log(thd: &mut Thd, table: &dict_table_t, new_path: &str) -> DbResult<()> {
    let old = fil_space_get(table.space)
        .ok_or(dberr_t::DB_TABLESPACE_NOT_FOUND)?
        .path();
    let rec = DDL_Record {
        typ: RENAME_SPACE_LOG,
        space_id: Some(table.space),
        old_file_path: Some(new_path.into()),
        new_file_path: Some(old.clone()),
        ..Default::default()
    };
    write_undo(thd, rec)?;
    let rec = DDL_Record {
        typ: RENAME_TABLE_LOG,
        table_id: Some(table.id),
        old_file_path: Some(fil_path_to_space_name(new_path)),
        new_file_path: Some(fil_path_to_space_name(&old)),
        ..Default::default()
    };
    write_undo(thd, rec)
}

/// `write_free_tree_log` for a tree that was made just now
pub fn write_free_tree_log(thd: &mut Thd, space: space_id_t, page: page_no_t, index: index_id_t) -> DbResult<()> {
    write_undo(thd, free_tree(space, page, index))
}

fn free_tree(space: space_id_t, page: page_no_t, index: index_id_t) -> DDL_Record {
    DDL_Record {
        typ: FREE_TREE_LOG,
        space_id: Some(space),
        page_no: Some(page),
        index_id: Some(index),
        ..Default::default()
    }
}

fn write_later(thd: &mut Thd, rec: DDL_Record) {
    with_pending(thd, |thread_id, p| {
        p.insert.push(DDL_Record {
            id: ddl_log_next_id(),
            thread_id,
            ..rec
        });
    });
}

/// The same for a tree that goes with the statement
pub fn drop_tree_log(thd: &mut Thd, space: space_id_t, page: page_no_t, index: index_id_t) {
    write_later(thd, free_tree(space, page, index));
}

/// `write_remove_cache_log`: what was cached while the dictionary had not decided yet is forgotten, whatever it decides.
pub fn write_remove_cache_log(thd: &mut Thd, table: table_id_t) {
    let rec = DDL_Record {
        typ: REMOVE_CACHE_LOG,
        table_id: Some(table),
        ..Default::default()
    };
    write_later(thd, rec);
}

/// The number of a transaction that everybody who begins from now on sees
pub fn new_trx_id() -> DbResult<trx_id_t> {
    let mut trx = trx_t::new();
    trx.start_if_not_started(true)?;
    let id = trx.id;
    trx.commit()?;
    Ok(id)
}

/// `write_drop_log` and the others of `row_drop_table_for_mysql`: the table goes when the dictionary has forgotten it.
pub fn write_drop_log(thd: &mut Thd, table: &dict_table_t) {
    let records = dict_drop_table_log(table);
    with_pending(thd, |thread_id, p| {
        p.insert.extend(records.into_iter().map(|r| DDL_Record {
            id: ddl_log_next_id(),
            thread_id,
            ..r
        }));
    });
}

/// The file of a table that the statement has dropped is still there: another one that wants its name gets it.
pub fn make_way(thd: &mut Thd, path: &str) -> DbResult<()> {
    let is_it = |r: &&mut DDL_Record| r.typ == DELETE_SPACE_LOG && r.old_file_path.as_deref() == Some(path);
    let space = with_pending(thd, |_, p| p.insert.iter_mut().find(is_it).and_then(|r| r.space_id));
    let Some(space) = space else { return Ok(()) };
    // `dict_mem_create_temporary_tablename`
    let dir = path.rsplit_once('/').map_or(".", |(dir, _)| dir);
    let new_path = format!("{dir}/#sql-ib{space}-{}.ibd", ddl_log_next_id());
    let rec = DDL_Record {
        typ: RENAME_SPACE_LOG,
        space_id: Some(space),
        old_file_path: Some(new_path.clone()),
        new_file_path: Some(path.into()),
        ..Default::default()
    };
    write_undo(thd, rec)?;
    fil_rename_tablespace(space, &fil_path_to_space_name(&new_path), &new_path)?;
    with_pending(thd, |_, p| {
        if let Some(r) = p.insert.iter_mut().find(is_it) {
            r.old_file_path = Some(new_path);
        }
    });
    Ok(())
}

/// The dictionary's transaction takes along what goes with it.
pub fn write_pending(trx: &mut trx_t, of: u64) -> DbResult<()> {
    let Some(pending) = PENDING.lock().remove(&of) else {
        return Ok(());
    };
    pending.delete.iter().try_for_each(|&id| ddl_log_delete(id, trx))?;
    pending.insert.iter().try_for_each(|r| ddl_log_insert(r, trx))
}

/// `Log_DDL::post_ddl`
pub fn post_ddl(thd: &mut Thd, committed: bool) -> DbResult<()> {
    let thread_id = thd.shared.thread_id.into();
    let left = PENDING.lock().remove(&thread_id);
    if let Some(left) = left.filter(|_| committed) {
        // There was nothing for the dictionary to write.
        let mut trx = trx_t::new();
        PENDING.lock().insert(thread_id, left);
        write_pending(&mut trx, thread_id)?;
        trx.commit()?;
    }
    replay_by_thread_id(thread_id, &mut |path| rm_dir_w_symlink(Some(&mut *thd), path))
}
