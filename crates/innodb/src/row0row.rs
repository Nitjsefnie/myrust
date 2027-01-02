// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/row/row0row.cc, storage/innobase/row/row0ext.cc.
//! Between rows, index entries and records.

use std::sync::OnceLock;

use gis::rtree_support::*;
use gis::{Mbr, Srid};

use crate::btr0cur::*;
use crate::btr0pcur::*;
use crate::buf0buf::*;
use crate::data0data::*;
use crate::data0type::*;
use crate::db0err::*;
use crate::dict0dict::*;
use crate::dict0mem::*;
use crate::gis0sea::*;
use crate::lob0lob::*;
use crate::mach0data::*;
use crate::mtr0mtr::*;
use crate::page0cur::*;
use crate::rem0rec::*;
use crate::row0upd::*;
use crate::univ::*;

/// `row_rec_to_index_entry`: the record as a tuple of all fields of the index, whose values are copies.
pub fn row_rec_to_index_entry(tuple: &mut dtuple_t, p: &[u8], rec: usize, index: &dict_index_t, offsets: &Offsets) {
    let n = offsets.n_fields().min(index.n_fields);
    tuple.reset(n);
    dict_index_copy_types(tuple, index, n);
    for i in 0..n {
        match rec_get_nth_field(p, rec, offsets, index, i) {
            Some(v) if offsets.nth_extern(index, i) => tuple.set_ext_field(i, v),
            v => tuple.set_field(i, v),
        }
    }
    tuple.info_bits = rec_get_info_bits(p, rec, index.table.is_comp());
}

/// `row_ext_t`: the beginnings of the external values of a row in columns that indexes have
#[derive(Default)]
pub struct row_ext_t {
    /// Column number and the start of its value: empty if the value has not been written yet or is gone
    cols: Vec<(usize, Vec<u8>)>,
    /// Of a row from an undo record, with which the values themselves may be gone: column number and the rectangle that the record has
    pub mbrs: Option<Vec<(usize, [u8; MBR_LEN])>>,
}

/// `SRID_SIZE` and `WKB_HEADER_SIZE`
const GEO_DATA_HEADER_SIZE: usize = 9;

/// The rectangle around a value of a column with a spatial index, and its reference system. A value without geometry, as `INSERT IGNORE`
/// makes of NULL, has the rectangle of nothing.
pub(crate) fn rtr_mbr_of_value(index: &dict_index_t, value: &[u8], ext: bool) -> DbResult<(Srid, Mbr)> {
    let mut whole = Vec::new();
    let value = if ext {
        // `ROW_BUILD_FOR_UNDO`: a longer start of the value comes from an undo record than the row has; the LOB pages have all of it.
        let local = if index.table.has_atomic_blobs() {
            value.len() - BTR_EXTERN_FIELD_REF_SIZE
        } else {
            0
        };
        btr_copy_externally_stored_field(&buf_pool(), &value[local..], &mut whole)?;
        &whole
    } else {
        value
    };
    if value.len() <= GEO_DATA_HEADER_SIZE {
        let srid = value.first_chunk().map_or(0, |&b| Srid::from_le_bytes(b));
        return Ok((srid, Mbr::default()));
    }
    get_mbr_from_store(index.rtr_srs.as_deref(), value).ok_or(dberr_t::DB_CORRUPTION)
}

impl row_ext_t {
    /// `row_ext_create`
    pub fn fill(&mut self, table: &dict_table_def, row: &dtuple_t) -> DbResult<()> {
        self.cols.clear();
        let max_len = table.max_field_len();
        for (i, f) in row
            .fields
            .iter()
            .enumerate()
            .filter(|(i, f)| f.ext && table.cols[*i].ord_part)
        {
            // `row_ext_cache_fill`
            let v = row.value(f).expect("an external value");
            let (local, r) = v.split_at(v.len() - BTR_EXTERN_FIELD_REF_SIZE);
            let mut prefix = Vec::new();
            if *r != field_ref_zero {
                prefix.extend_from_slice(local);
                // An undo record has the start of the value already.
                if max_len != REC_VERSION_56_MAX_INDEX_COL_LEN || local.is_empty() {
                    let r = ref_t::parse(r);
                    lob_read(&buf_pool(), &r, max_len.saturating_sub(local.len()), &mut prefix)?;
                }
                prefix.truncate(max_len);
            }
            self.cols.push((i, prefix));
        }
        Ok(())
    }

    /// `row_ext_lookup`
    pub fn lookup(&self, col: usize) -> Option<&[u8]> {
        self.cols.iter().find(|c| c.0 == col).map(|c| &c.1[..])
    }
}

/// `innobase_get_computed_value`, by who knows the server's expressions: sets in a row all virtual columns that indexes have.
pub static computed_value: OnceLock<fn(&dict_table_def, &mut dtuple_t) -> DbResult<()>> = OnceLock::new();

pub fn row_compute_v_cols(row: &mut dtuple_t, table: &dict_table_def) -> DbResult<()> {
    row.init_v(table.v_cols.len());
    computed_value.get().ok_or(dberr_t::DB_UNSUPPORTED)?(table, row)
}

/// `dict_table_copy_types`: a row with every column NULL
pub fn row_init(row: &mut dtuple_t, table: &dict_table_def) {
    row.reset(table.n_cols);
    for (f, c) in row.fields.iter_mut().zip(&table.cols) {
        f.typ = c.typ;
    }
    if !table.v_cols.is_empty() {
        row.init_v(table.v_cols.len());
    }
}

/// `row_build`: the row of a record of the clustered index: its columns by number, without dropped ones
pub fn row_build(row: &mut dtuple_t, p: &[u8], rec: usize, index: &dict_index_t, offsets: &Offsets) {
    let table = &index.table;
    row_init(row, table);
    row.info_bits = rec_get_info_bits(p, rec, offsets.comp());
    for i in 0..offsets.n_fields().min(index.n_total_fields()) {
        let f = index.get_field(i);
        if f.prefix_len != 0 || f.col.is_instant_dropped() {
            continue;
        }
        let col = f.col.ind as usize;
        match rec_get_nth_field(p, rec, offsets, index, i) {
            Some(v) if offsets.nth_extern(index, i) => row.set_ext_field(col, v),
            v => row.set_field(col, v),
        }
    }
}

/// `row_build_index_entry_low`: the entry of an index for a row. `ext` has the starts of the row's external values; without
/// it they are taken to stand before the reference. False if a value that the index needs is missing: the row was
/// interrupted by a crash while it was written.
pub fn row_build_index_entry(
    entry: &mut dtuple_t,
    row: &dtuple_t,
    ext: Option<&row_ext_t>,
    index: &dict_index_t,
) -> DbResult<bool> {
    entry.reset(index.n_fields);
    entry.n_fields_cmp = index.n_unique_in_tree();
    if index.is_clustered() && index.table.has_indexed_v_cols() {
        entry.copy_v_fields(row);
    }
    for i in 0..index.n_fields {
        let f = index.get_field(i);
        let from = if f.col.is_virtual() { &row.v_fields } else { &row.fields };
        let v = &from[f.col.ind as usize];
        if v.typ.mtype == DATA_MISSING {
            return Ok(false);
        }
        let mut data = row.value(v);
        entry.fields[i].typ = v.typ;
        if index.is_spatial() && i == 0 {
            entry.fields[i].typ.prtype |= DATA_GIS_MBR;
            let Some(value) = data else { continue };
            let logged = ext.and_then(|e| e.mbrs.as_ref()).filter(|_| v.ext);
            let mbr = if let Some(logged) = logged {
                // `SPATIAL_NONE`: the index is newer than the undo record.
                let Some(m) = logged.iter().find(|m| m.0 == f.col.ind as usize) else {
                    return Ok(false);
                };
                m.1
            } else if v.ext && ref_t::parse(value).is_null_relaxed() {
                return Ok(false);
            } else {
                write_mbr(&rtr_mbr_of_value(index, value, v.ext)?.1)
            };
            entry.set_field(i, Some(&mbr));
            continue;
        }
        if !index.is_clustered() {
            entry.fields[i].typ.prtype &= !DATA_VIRTUAL;
        }
        let Some(value) = data else { continue };
        if f.prefix_len == 0 && (!v.ext || index.is_clustered()) {
            entry.set_field(i, data);
            entry.fields[i].ext = v.ext;
            continue;
        }
        let mut found = false;
        if let Some(e) = ext.filter(|_| !f.col.is_virtual())
            && let Some(start) = e.lookup(f.col.ind as usize)
        {
            if start.is_empty() {
                return Ok(false);
            }
            data = Some(start);
            found = true;
        }
        if v.ext && !found {
            data = Some(&value[..value.len() - BTR_EXTERN_FIELD_REF_SIZE]);
        }
        if f.prefix_len != 0 {
            let s = data.unwrap();
            data = Some(&s[..dtype_get_at_most_n_mbchars(&f.col.typ, f.prefix_len as usize, s)]);
        }
        entry.set_field(i, data);
    }
    Ok(true)
}

/// `row_build_row_ref`: the key of the row in the clustered index, from a record of a secondary one
pub fn row_build_row_ref(r: &mut dtuple_t, p: &[u8], rec: usize, index: &dict_index_t, offsets: &Offsets) {
    let clust = index.clust_index();
    r.reset(clust.n_uniq);
    dict_index_copy_types(r, clust, clust.n_uniq);
    for i in 0..clust.n_uniq {
        let f = clust.get_field(i);
        // `dict_index_get_nth_field_pos`
        let pos = index.fields.iter().position(|g| {
            g.col.ind == f.col.ind
                && !g.col.is_virtual()
                && (g.prefix_len == 0 || f.prefix_len != 0 && g.prefix_len >= f.prefix_len)
        });
        let pos = pos.expect("a secondary index has the fields of the primary key");
        let mut v = rec_get_nth_field(p, rec, offsets, index, pos);
        if f.prefix_len != 0
            && let Some(s) = v
        {
            v = Some(&s[..dtype_get_at_most_n_mbchars(&f.col.typ, f.prefix_len as usize, s)]);
        }
        r.set_field(i, v);
    }
}

/// `row_search_on_row_ref`: whether the clustered index has a record with that key. The cursor is on it then.
pub fn row_search_on_row_ref(
    mtr: &mut mtr_t,
    pcur: &mut btr_pcur_t,
    latch_mode: u32,
    clust: &dict_index_t,
    r: &dtuple_t,
) -> DbResult<bool> {
    debug_assert_eq!(r.n_fields(), clust.n_uniq);
    pcur.open(mtr, clust, r, PAGE_CUR_LE, latch_mode)?;
    Ok(pcur.is_on_user_rec() && pcur.btr_cur.low_match == r.n_fields())
}

/// `row_search_index_entry`: whether an index has the entry. `BTR_RTREE_DELETE_MARK`: in a spatial one only without the mark of deletion
pub fn row_search_index_entry(
    mtr: &mut mtr_t,
    pcur: &mut btr_pcur_t,
    latch_mode: u32,
    index: &dict_index_t,
    entry: &dtuple_t,
) -> DbResult<bool> {
    if index.is_spatial() {
        let skip_deleted = latch_mode & BTR_RTREE_DELETE_MARK != 0;
        let found = rtr_cur_locate(
            mtr,
            index,
            entry,
            latch_mode & BTR_MODIFY_TREE != 0,
            skip_deleted,
            &mut pcur.btr_cur,
        )?;
        return Ok(found == RTR_FOUND);
    }
    pcur.open(mtr, index, entry, PAGE_CUR_LE, latch_mode & !BTR_RTREE_DELETE_MARK)?;
    Ok(pcur.is_on_user_rec() && pcur.btr_cur.low_match == entry.n_fields_cmp)
}

/// `row_get_rec_roll_ptr`
pub fn row_get_rec_roll_ptr(p: &[u8], rec: usize, index: &dict_index_t, offsets: &Offsets) -> roll_ptr_t {
    mach_read_from_7(p, rec + row_get_trx_id_offset(index, offsets) + DATA_TRX_ID_LEN)
}

/// `row_get_rec_trx_id`
pub fn row_get_rec_trx_id(p: &[u8], rec: usize, index: &dict_index_t, offsets: &Offsets) -> trx_id_t {
    mach_read_from_6(p, rec + row_get_trx_id_offset(index, offsets))
}
