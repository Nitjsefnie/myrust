// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/dict/dict0sdi.cc, storage/innobase/dict/dict0crea.cc,
// storage/innobase/include/dict0sdi-decompress.h.
//! Serialized dictionary information: a B-tree of its own in every tablespace, with one compressed JSON document for
//! every table and tablespace.

use crate::data0type::*;
use crate::db0err::*;
use crate::dict0dict::*;
use crate::dict0mem::*;
use crate::fil0fil::*;
use crate::fsp0fsp::*;
use crate::fsp0types::*;
use crate::mach0data::*;
use crate::page0cur::*;
use crate::rem0rec::Offsets;
use crate::row0ins::*;
use crate::row0mysql::*;
use crate::row0sel::*;
use crate::row0upd::*;
use crate::trx0trx::trx_t;
use crate::univ::*;
use std::sync::Arc;

/// Set in the upper half of a table number: the SDI table of the tablespace in the lower half.
pub const DICT_SDI_TABLE_ID_BASE: table_id_t = 0xFFFF_FFFF_0000_0000;
/// `dict_sdi_get_index_id`: the same in every tablespace
pub const DICT_SDI_INDEX_ID: index_id_t = index_id_t::MAX;
pub const SDI_TYPE_TABLE: u32 = 1;
pub const SDI_TYPE_TABLESPACE: u32 = 2;

/// `dict_sdi_create_idx_in_mem`
pub fn dict_sdi_create_idx_in_mem(space: space_id_t, fsp_flags: u32, root: page_no_t) -> dict_table_t {
    let mut flags = DICT_TF_COMPACT;
    if fsp_flags & FSP_FLAGS_MASK_ATOMIC_BLOBS != 0 {
        flags |= 1 << DICT_TF_POS_ATOMIC_BLOBS;
    }
    if fsp_is_shared_tablespace(fsp_flags) {
        flags |= 1 << DICT_TF_POS_SHARED_SPACE;
    }
    flags |= FSP_FLAGS_GET_ZIP_SSIZE(fsp_flags) << DICT_TF_POS_ZIP_SSIZE;
    let int = |name, len| dict_col_t::new(name, dtype_t::new(DATA_INT, DATA_NOT_NULL | DATA_UNSIGNED, len));
    let mut t = dict_table_def {
        id: DICT_SDI_TABLE_ID_BASE | space as u64,
        name: format!("SDI_{space}"),
        space,
        flags,
        cols: vec![
            int("type", 4),
            int("id", 8),
            int("uncompressed_len", 4),
            int("compressed_len", 4),
            dict_col_t::new("data", dtype_t::new(DATA_BLOB, DATA_NOT_NULL, 0)),
        ],
        initial_col_count: 5,
        current_col_count: 5,
        total_col_count: 5,
        ..Default::default()
    };
    dict_table_add_system_columns(&mut t);
    t.n_instant_cols = t.n_cols;
    let index = IndexSpec {
        id: DICT_SDI_INDEX_ID,
        name: "CLUST_IND_SDI".into(),
        typ: DICT_CLUSTERED | DICT_UNIQUE | DICT_SDI,
        space,
        page: root,
        key: vec![(0, false, 0, true), (1, false, 0, true)],
    };
    dict_table_build(t, &[index])
}

/// Every document of the tablespace, as (type, object number, JSON text). `None` if it has no SDI.
pub fn dict_sdi_read_all<S: PageSource>(src: &S, space: space_id_t) -> DbResult<Option<Vec<(u32, u64, Vec<u8>)>>> {
    let (flags, root) = src.with_page(page_id_t::new(space, 0), |p| {
        (fsp_header_get_flags(p), fsp_sdi_get_root_page_num(p))
    })?;
    let Some(root) = root else { return Ok(None) };
    let table = dict_sdi_create_idx_in_mem(space, flags, root);
    let index = table.first_index();
    let mut out = Vec::new();
    row_scan_index(src, index, |p, rec, offsets| {
        let mut data = Vec::new();
        let int = |n: usize| crate::rem0rec::rec_get_nth_field(p, rec, offsets, index, n).unwrap();
        let (typ, id) = (mach_read_from_4(int(0), 0), mach_read_from_8(int(1), 0));
        // After the key: DB_TRX_ID, DB_ROLL_PTR, then the columns in order.
        let (raw_len, comp_len) = (
            mach_read_from_4(int(4), 0) as usize,
            mach_read_from_4(int(5), 0) as usize,
        );
        row_sel_fetch_field(src, index, p, rec, offsets, 6, &mut data)?;
        if data.len() != comp_len {
            return Err(dberr_t::DB_CORRUPTION);
        }
        let json = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&data, raw_len)
            .map_err(|_| dberr_t::DB_CORRUPTION)?;
        out.push((typ, id, json));
        Ok(true)
    })?;
    Ok(Some(out))
}

/// `dict_sdi_get_table`: `None` for a tablespace that is gone.
pub fn dict_sdi_get_table(space: space_id_t) -> DbResult<Option<Arc<dict_table_t>>> {
    let id = DICT_SDI_TABLE_ID_BASE | space as u64;
    if let Some(t) = dict_sys().get(id) {
        return Ok(Some(t));
    }
    if !fil_space_ids().contains(&space) {
        let Some(path) = fil_system().get_scanned_filename_by_space_id(space) else {
            return Ok(None);
        };
        fil_ibd_open(space, &fil_path_to_space_name(&path), &path)?;
    }
    let (flags, root) = crate::buf0buf::buf_pool().with_page(page_id_t::new(space, 0), |p| {
        (fsp_header_get_flags(p), fsp_sdi_get_root_page_num(p))
    })?;
    let Some(root) = root else { return Ok(None) };
    dict_sys().add(Arc::new(dict_sdi_create_idx_in_mem(space, flags, root)));
    Ok(dict_sys().get(id))
}

struct Nowhere;

impl RowSink for Nowhere {
    fn store(&mut self, _: &dict_index_t, _: &[u8], _: usize, _: &Offsets) -> DbResult<()> {
        Ok(())
    }
}

/// `ib_sdi_set`, and without a text `ib_sdi_delete`: the document of an object in a tablespace, as a part of the transaction
pub fn dict_sdi_set(space: space_id_t, (typ, id): (u32, u64), json: Option<&[u8]>, trx: &mut trx_t) -> DbResult<()> {
    let table = dict_sdi_get_table(space)?.ok_or(dberr_t::DB_TABLESPACE_NOT_FOUND)?;
    let int = |i: usize| table.cols[i].typ;
    let (typ, id) = (typ.to_be_bytes(), id.to_be_bytes());
    let mut prebuilt = row_prebuilt_t::default();
    prebuilt.select_lock_type = crate::lock0lock::LOCK_X;
    prebuilt.need_to_access_clustered = true;
    prebuilt.sql_stat_start = true;
    prebuilt.search_tuple.push(int(0), Some(&typ));
    prebuilt.search_tuple.push(int(1), Some(&id));
    match prebuilt.row_search_mvcc(&table, trx, PAGE_CUR_GE, ROW_SEL_EXACT, ROW_SEL_FIRST, &mut Nowhere) {
        Ok(()) => {
            let mut node = upd_node_t::default();
            node.is_delete = true;
            row_update_for_mysql(&table, &mut prebuilt, &mut node, trx)?;
        }
        Err(dberr_t::DB_RECORD_NOT_FOUND | dberr_t::DB_END_OF_INDEX) => {}
        Err(e) => return Err(e),
    }
    let Some(json) = json else { return Ok(()) };
    let data = miniz_oxide::deflate::compress_to_vec_zlib(json, 6);
    let mut node = ins_node_t::default();
    node.reset(&table);
    node.row.set_field(0, Some(&typ));
    node.row.set_field(1, Some(&id));
    node.row.set_field(2, Some(&(json.len() as u32).to_be_bytes()));
    node.row.set_field(3, Some(&(data.len() as u32).to_be_bytes()));
    node.row.set_field(4, Some(&data));
    row_insert_for_mysql(&table, &mut prebuilt, &mut node, trx)
}
