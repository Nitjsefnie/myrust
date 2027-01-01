// Copyright (c) 1994, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/dict/dict0crea.cc, storage/innobase/btr/btr0btr.cc.
//! Making and removing what a table has on the disk: its tablespace and the trees of its indexes. What the dictionary
//! says of them is the server's.
//!
//! shortcut: no log of DDL (`mysql.innodb_ddl_log`): a server that stops in the middle leaves a file that nobody knows,
//! to be mended once the dictionary lies in `mysql.ibd`.

use crate::btr0btr::*;
use crate::db0err::*;
use crate::dict0dict::*;
use crate::dict0mem::*;
use crate::dict0persist::dict_persist_remove;
use crate::dict0sdi::{DICT_SDI_INDEX_ID, DICT_SDI_TABLE_ID_BASE};
use crate::fil0fil::*;
use crate::fsp0fsp::*;
use crate::fsp0types::*;
use crate::log0ddl::*;
use crate::mtr0mtr::*;
use crate::sync0rw::*;
use crate::univ::*;

/// `fsp_is_shared_tablespace`: the tablespaces which hold many tables
pub fn fsp_is_shared(space: space_id_t) -> bool {
    matches!(space, TRX_SYS_SPACE | DICT_SPACE_ID)
        || fil_space_get(space).is_some_and(|s| fsp_is_shared_tablespace(s.flags()))
}

/// `dict_tf_to_fsp_flags` for a tablespace of one table
pub fn dict_tf_to_fsp_flags(table_flags: u32) -> u32 {
    let atomic = table_flags >> DICT_TF_POS_ATOMIC_BLOBS & 1 != 0;
    let has_data_dir = table_flags >> DICT_TF_POS_DATA_DIR & 1 != 0;
    let mut page_size = page_size_t::uncompressed(srv_page_size());
    let zip_ssize = table_flags >> DICT_TF_POS_ZIP_SSIZE & 15;
    if zip_ssize != 0 {
        (page_size.physical, page_size.is_compressed) = (512 << zip_ssize, true);
    }
    fsp_flags_init(page_size, atomic, has_data_dir, false, false, false) | FSP_FLAGS_MASK_SDI
}

/// `btr_sdi_create_index`
pub fn btr_sdi_create_index(space: space_id_t) -> DbResult<()> {
    let mut mtr = mtr_t::start();
    let typ = DICT_CLUSTERED | DICT_UNIQUE | DICT_SDI;
    let of = fil_space_get(space).ok_or(dberr_t::DB_TABLESPACE_NOT_FOUND)?;
    let sdi = dict_sdi_create_idx_in_mem(space, of.flags(), FIL_NULL);
    let root = btr_create(&mut mtr, typ, space, DICT_SDI_INDEX_ID, true, Some(sdi.first_index()))?;
    let page0 = mtr.page_get(page_id_t::new(space, 0), RW_X_LATCH)?;
    fsp_sdi_write_root_to_page(&mut mtr, page0, of.page_size(), root);
    Ok(())
}

/// `dict_build_tablespace_for_table`: the file `path` for the table `name`
pub fn dict_build_tablespace_for_table(
    space: space_id_t,
    name: &str,
    path: &str,
    table_flags: u32,
    autoextend_size: u64,
) -> DbResult<()> {
    dict_build_tablespace(space, name, path, dict_tf_to_fsp_flags(table_flags), autoextend_size)
}

/// `dict_build_tablespace`: a tablespace with its file, which begins with as much as it grows by (`AUTOEXTEND_SIZE`, 0: not given)
pub fn dict_build_tablespace(
    space: space_id_t,
    name: &str,
    path: &str,
    flags: u32,
    autoextend_size: u64,
) -> DbResult<()> {
    let pages = autoextend_size / page_size_t::from_flags(flags).physical as u64;
    let size = FIL_IBD_FILE_INITIAL_SIZE.max(pages as page_no_t);
    let s = fil_create_tablespace(space, name, path, flags, size, FIL_TYPE_TABLESPACE)?;
    let mut mtr = mtr_t::start();
    fsp_header_init(&mut mtr, space, size)?;
    drop(mtr);
    s.autoextend_size_in_bytes
        .store(autoextend_size, std::sync::atomic::Ordering::Relaxed);
    btr_sdi_create_index(space)
}

/// `dict_create_index_tree_in_mem`
pub fn dict_create_index_tree(space: space_id_t, typ: u32, id: index_id_t, comp: bool) -> DbResult<page_no_t> {
    dict_create_index_tree_for(space, typ, id, comp, None)
}

/// The same for an index of a compressed table, which has to be known before its tree is made
pub fn dict_create_index_tree_for(
    space: space_id_t,
    typ: u32,
    id: index_id_t,
    comp: bool,
    index: Option<&dict_index_t>,
) -> DbResult<page_no_t> {
    crate::log0log::log_sys().free_check();
    let mut mtr = mtr_t::start_for(fsp_is_system_temporary(space));
    btr_create(&mut mtr, typ, space, id, comp, index)
}

/// `row_drop_table_for_mysql`: what is to be done once the dictionary has forgotten the table
pub fn dict_drop_table_log(table: &dict_table_t) -> Vec<DDL_Record> {
    let mut all = vec![DDL_Record {
        typ: DROP_LOG,
        table_id: Some(table.id),
        ..Default::default()
    }];
    all.push(DDL_Record {
        typ: REMOVE_CACHE_LOG,
        ..all[0].clone()
    });
    if let Some(space) = fil_space_get(table.space).filter(|_| !fsp_is_shared(table.space)) {
        all.push(DDL_Record {
            typ: DELETE_SPACE_LOG,
            space_id: Some(table.space),
            old_file_path: Some(space.path()),
            ..Default::default()
        });
        return all;
    }
    all.extend(table.indexes.iter().map(|i| DDL_Record {
        typ: FREE_TREE_LOG,
        space_id: Some(i.space),
        page_no: Some(i.page),
        index_id: Some(i.id),
        ..Default::default()
    }));
    all
}

/// The same at once: for a temporary table, and where the dictionary has not heard of the table.
pub fn dict_drop_table(table: &dict_table_t) -> DbResult<()> {
    let _no_purge = dict_sys().operation_lock.write();
    dict_sys().remove(table.id);
    if table.autoinc_col.is_some() {
        dict_persist_remove(table.id);
    }
    if !table.is_temporary() && !fsp_is_shared(table.space) {
        dict_sys().remove(DICT_SDI_TABLE_ID_BASE | table.space as u64);
        return fil_delete_tablespace(table.space);
    }
    dict_free_trees(table)
}

/// The trees of a table in a tablespace that stays
pub fn dict_free_trees(table: &dict_table_t) -> DbResult<()> {
    for i in &table.indexes {
        btr_free_if_exists(page_id_t::new(i.space, i.page), i.id, true)?;
    }
    Ok(())
}

/// `row_rename_table_for_mysql`: the file gets the name of the table.
pub fn dict_rename_table(table: &dict_table_t, new_name: &str, new_path: &str) -> DbResult<()> {
    let _no_purge = dict_sys().operation_lock.write();
    dict_sys().remove(table.id);
    if table.is_temporary() || fsp_is_shared(table.space) {
        return Ok(());
    }
    dict_sys().remove(DICT_SDI_TABLE_ID_BASE | table.space as u64);
    fil_rename_tablespace(table.space, new_name, new_path)
}
