// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/row/row0upd.cc, storage/innobase/include/row0upd.h,
// storage/innobase/include/row0upd.ic.
//! Changes of a row: the fields of an index record that get new values.

use gis::rtree_support::*;

use crate::btr0cur::*;
use crate::btr0pcur::*;
use crate::data0data::*;
use crate::data0type::*;
use crate::db0err::*;
use crate::dict0mem::*;
use crate::dict0persist::{dict_table_autoinc_log, row_upd_get_new_autoinc_counter};
use crate::lob0impl::*;
use crate::lob0lob::*;
use crate::lock0lock::*;
use crate::log0log::*;
use crate::mach0data::*;
use crate::mtr0mtr::*;
use crate::rem0rec::*;
use crate::row0ins::*;
use crate::row0row::*;
use crate::trx0rec::*;
use crate::trx0trx::*;
use crate::univ::*;

#[derive(Clone, Copy, Debug, Default)]
pub struct upd_field_t {
    /// Position in the index: in the clustered one for an update of a row
    pub field_no: usize,
    /// The old value was stored externally.
    pub ext_in_old: bool,
    /// Length of the local part of the old value, if it was
    pub orig_len: u32,
}

/// An update. The new value of `fields[i]` is field `i` of `vals`.
#[derive(Clone, Debug, Default)]
pub struct upd_t {
    pub info_bits: u8,
    pub fields: Vec<upd_field_t>,
    pub vals: dtuple_t,
    /// The virtual columns that change and that indexes have
    pub v_cols: Vec<usize>,
    /// Of `v_cols[i]` the value before (`old_v_val`) at `2 * i`, and the one after it
    v_vals: dtuple_t,
    /// The values that all virtual columns in indexes have before the change
    pub old_vrow: dtuple_t,
}

impl upd_t {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.info_bits = 0;
        self.fields.clear();
        self.vals.reset(0);
        self.v_cols.clear();
        self.v_vals.reset(0);
        self.old_vrow.reset(0);
    }

    /// `upd_field_set_v_field_no`
    pub fn push_v(&mut self, v_pos: usize, typ: dtype_t, old: Option<&[u8]>, new: Option<&[u8]>) {
        self.v_cols.push(v_pos);
        self.v_vals.push(typ, old);
        self.v_vals.push(typ, new);
    }

    /// The value of the changed virtual column number `i` before and after the change
    pub fn v_change(&self, i: usize) -> (Option<&[u8]>, Option<&[u8]>) {
        (self.v_vals.field(2 * i), self.v_vals.field(2 * i + 1))
    }

    pub fn find_v(&self, v_pos: usize) -> Option<usize> {
        self.v_cols.iter().position(|c| *c == v_pos)
    }

    /// `upd_field_set_field_no`, `dfield_set_data`
    pub fn push(&mut self, field_no: usize, typ: dtype_t, val: Option<&[u8]>) {
        self.fields.push(upd_field_t {
            field_no,
            ..Default::default()
        });
        self.vals.push(typ, val);
    }

    /// `upd_get_field_by_field_no`: which of the changes is of that field
    pub fn find(&self, field_no: usize) -> Option<usize> {
        self.fields.iter().position(|f| f.field_no == field_no)
    }

    pub fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.v_cols.is_empty()
    }
}

/// `row_upd_write_sys_vals_to_log`
pub fn row_upd_write_sys_vals_to_log(b: &mut Vec<u8>, index: &dict_index_t, trx_id: trx_id_t, roll_ptr: roll_ptr_t) {
    let pos = index.get_sys_col_pos(DATA_TRX_ID).expect("a clustered index");
    mach_write_compressed(b, pos as u32);
    b.extend_from_slice(&roll_ptr.to_be_bytes()[1..]);
    mach_u64_write_compressed(b, trx_id);
}

/// `row_upd_parse_sys_vals`: position of `DB_TRX_ID`, transaction, roll pointer
pub fn row_upd_parse_sys_vals(r: &mut Reader<'_>) -> Option<(usize, trx_id_t, roll_ptr_t)> {
    let pos = r.compressed()? as usize;
    let roll_ptr = mach_read_from_7(r.bytes(DATA_ROLL_PTR_LEN)?, 0);
    Some((pos, r.u64_compressed()?, roll_ptr))
}

/// `row_upd_index_write_log`
pub fn row_upd_index_write_log(b: &mut Vec<u8>, update: &upd_t) {
    b.push(update.info_bits);
    mach_write_compressed(b, update.fields.len() as u32);
    for (i, f) in update.fields.iter().enumerate() {
        mach_write_compressed(b, f.field_no as u32);
        match update.vals.field(i) {
            None => mach_write_compressed(b, UNIV_SQL_NULL),
            Some(v) => {
                mach_write_compressed(b, v.len() as u32);
                b.extend_from_slice(v);
            }
        }
    }
}

/// `row_upd_index_parse`
pub fn row_upd_index_parse(r: &mut Reader<'_>, index: &dict_index_t) -> Option<upd_t> {
    let mut u = upd_t::new();
    u.info_bits = r.u8()?;
    for _ in 0..r.compressed()? {
        let mut field_no = r.compressed()? as usize;
        if field_no >= REC_MAX_N_FIELDS {
            field_no = index.get_col_pos(field_no - REC_MAX_N_FIELDS, true, true)?;
        }
        let len = r.compressed()?;
        let v = if len == UNIV_SQL_NULL {
            None
        } else {
            Some(r.bytes(len as usize)?)
        };
        u.push(field_no, dtype_t::default(), v);
    }
    Some(u)
}

/// `row_upd_rec_in_place`: the new values are as long as the old ones.
pub fn row_upd_rec_in_place(p: &mut [u8], rec: usize, index: &dict_index_t, offsets: &Offsets, update: &upd_t) {
    let comp = offsets.comp();
    let mut keep = REC_INFO_VERSION_FLAG;
    if comp {
        keep |= REC_INFO_INSTANT_FLAG;
    }
    let old = rec_get_info_bits(p, rec, comp) & keep;
    rec_set_info_bits(p, rec, comp, update.info_bits & REC_INFO_BITS_MASK & !keep | old);
    for (i, f) in update.fields.iter().enumerate() {
        rec_set_nth_field(p, rec, offsets, index, f.field_no, update.vals.field(i));
    }
}

/// `row_upd_rec_sys_fields_in_recovery`: `pos` is a position as the record has its fields.
pub fn row_upd_rec_sys_fields_in_recovery(
    p: &mut [u8],
    rec: usize,
    offsets: &Offsets,
    pos: usize,
    trx_id: trx_id_t,
    roll_ptr: roll_ptr_t,
) {
    let (o, _) = offsets.nth_low(pos);
    mach_write_to_6(p, rec + o, trx_id);
    mach_write_to_7(p, rec + o + DATA_TRX_ID_LEN, roll_ptr);
}

/// `row_upd_changes_field_size_or_external`: whether the record cannot be changed where it is
pub fn row_upd_changes_field_size_or_external(index: &dict_index_t, offsets: &Offsets, update: &upd_t) -> bool {
    let comp = offsets.comp();
    update.fields.iter().enumerate().any(|(i, f)| {
        let new = &update.vals.fields[i];
        let n = f.field_no;
        let new_len = if new.is_null() && !comp {
            index.get_col(n).typ.get_fixed_size(false) as u32
        } else {
            new.len()
        };
        let old_len = if offsets.nth_default(index, n) {
            UNIV_SQL_ADD_COL_DEFAULT
        } else if comp && offsets.nth_sql_null(index, n) {
            UNIV_SQL_NULL
        } else {
            offsets.nth_size(index, n) as u32
        };
        new.ext || old_len != new_len || offsets.nth_extern(index, n)
    })
}

/// `row_upd_index_replace_new_col_vals_index_pos`: the new values of an update of this very index. The update learns
/// which old values were stored externally. With `order_only` only the fields that are the key.
pub fn row_upd_index_replace_new_col_vals_index_pos(
    entry: &mut dtuple_t,
    index: &dict_index_t,
    update: &mut upd_t,
    order_only: bool,
) {
    entry.info_bits = update.info_bits;
    let n = if order_only { index.n_uniq } else { index.n_fields };
    for i in 0..update.fields.len() {
        let f = &mut update.fields[i];
        if f.field_no < n.min(entry.n_fields()) {
            f.ext_in_old = entry.fields[f.field_no].ext;
            entry.copy_field(f.field_no, &update.vals, i);
            // `row_upd_index_replace_new_col_val`: the undo log has a longer start of the value than the record had, for the indexes on it.
            if let Some(v) = update.vals.field(i).filter(|_| f.orig_len != 0) {
                let (start, reference) = v.split_at(v.len() - BTR_EXTERN_FIELD_REF_SIZE);
                let start = &start[..f.orig_len as usize - BTR_EXTERN_FIELD_REF_SIZE];
                entry.set_ext_field(f.field_no, &[start, reference].concat());
            }
        }
    }
}

/// Where a record of the clustered index has `DB_TRX_ID`: `row_get_trx_id_offset`
pub fn row_get_trx_id_offset(index: &dict_index_t, offsets: &Offsets) -> usize {
    if index.trx_id_offset != 0 {
        return index.trx_id_offset;
    }
    let pos = index.get_sys_col_pos(DATA_TRX_ID).expect("a clustered index");
    offsets.nth(index, pos).0
}

/// `row_upd_rec_sys_fields`
pub fn row_upd_rec_sys_fields(
    p: &mut [u8],
    rec: usize,
    index: &dict_index_t,
    offsets: &Offsets,
    trx_id: trx_id_t,
    roll_ptr: roll_ptr_t,
) {
    let o = rec + row_get_trx_id_offset(index, offsets);
    mach_write_to_6(p, o, trx_id);
    mach_write_to_7(p, o + DATA_TRX_ID_LEN, roll_ptr);
}

/// `row_upd_index_entry_sys_field`
pub fn row_upd_index_entry_sys_field(entry: &mut dtuple_t, index: &dict_index_t, typ: u32, val: u64) {
    let pos = index.get_sys_col_pos(typ).expect("a clustered index");
    let len = if typ == DATA_TRX_ID { 6 } else { DATA_ROLL_PTR_LEN };
    entry.set_field(pos, Some(&val.to_be_bytes()[8 - len..]));
}

/// `dfield_datas_are_binary_equal`, in the first `len` bytes if that is not 0
fn datas_are_equal(a: Option<&[u8]>, b: Option<&[u8]>, len: usize) -> bool {
    let cut = |v: &'_ [u8]| if len == 0 { v.len() } else { v.len().min(len) };
    match (a, b) {
        (Some(a), Some(b)) => a[..cut(a)] == b[..cut(b)],
        (a, b) => a.is_none() && b.is_none(),
    }
}

/// `row_upd_changes_ord_field_binary`: whether an update of a row changes the entry of an index. `row` is the row before it;
/// without it a new value for a field counts as a change.
pub fn row_upd_changes_ord_field_binary(
    index: &dict_index_t,
    update: &upd_t,
    row: Option<(&dtuple_t, Option<&row_ext_t>)>,
) -> DbResult<bool> {
    let clust = index.clust_index();
    for (i, f) in index.fields[..index.n_uniq].iter().enumerate() {
        let col = f.col.ind as usize;
        if f.col.is_virtual() {
            let Some(i) = update.find_v(col) else { continue };
            let Some((row, _)) = row else { return Ok(true) };
            if !datas_are_equal(row.v_field(col), update.v_change(i).1, f.prefix_len as usize) {
                return Ok(true);
            }
            continue;
        }
        let pos = clust.get_col_pos(col, false, false);
        let Some(u) = pos.and_then(|p| update.find(p)) else {
            continue;
        };
        let Some((row, ext)) = row else { return Ok(true) };
        let old = &row.fields[col];
        let mut v = row.value(old);
        if index.is_spatial()
            && i == 0
            && let Some((v, new)) = v.zip(update.vals.field(u))
        {
            // Another geometry in the same rectangle leaves the index alone.
            let (srid, mbr) = rtr_mbr_of_value(index, v, old.ext)?;
            let (new_srid, new_mbr) = rtr_mbr_of_value(index, new, update.vals.fields[u].ext)?;
            if srid != new_srid || !mbr_equal_physically(&mbr, &new_mbr) {
                return Ok(true);
            }
            continue;
        }
        if f.prefix_len != 0 && !old.is_null() {
            match ext.and_then(|e| e.lookup(col)) {
                Some([]) => return Ok(true),
                Some(start) => v = Some(start),
                None if old.ext && ext.is_none() => {
                    v = v.map(|v| &v[..v.len() - BTR_EXTERN_FIELD_REF_SIZE]);
                }
                None => (),
            }
        }
        if !datas_are_equal(v, update.vals.field(u), f.prefix_len as usize) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `row_upd_changes_some_index_ord_field_binary`
pub fn row_upd_changes_some_index_ord_field_binary(table: &dict_table_t, update: &upd_t) -> bool {
    let clust = table.first_index();
    !update.v_cols.is_empty() || update.fields.iter().any(|f| clust.get_col(f.field_no).ord_part)
}

/// `row_upd_replace`: the row with the new values
pub fn row_upd_replace(row: &mut dtuple_t, clust: &dict_index_t, update: &upd_t) {
    row.info_bits = update.info_bits;
    for (i, f) in update.fields.iter().enumerate() {
        let field = clust.get_field(f.field_no);
        if field.prefix_len != 0 || field.col.is_instant_dropped() {
            continue;
        }
        let (col, typ) = (field.col.ind as usize, field.col.typ);
        row.copy_field(col, &update.vals, i);
        row.fields[col].typ = typ;
    }
    // `row_upd_replace_vcol`
    for (i, &v) in update.v_cols.iter().enumerate() {
        row.set_v_field(v, clust.table.v_cols[v].typ, update.v_change(i).1);
    }
}

/// `row_upd_build_sec_rec_difference_binary`: what makes the record of a secondary index, which is equal to the entry by
/// its collation, the entry
pub fn row_upd_build_sec_rec_difference_binary(
    p: &[u8],
    rec: usize,
    index: &dict_index_t,
    offsets: &Offsets,
    entry: &dtuple_t,
) -> upd_t {
    let mut u = upd_t::new();
    for i in 0..entry.n_fields() {
        if rec_get_nth_field(p, rec, offsets, index, i) != entry.field(i) {
            u.push(i, entry.fields[i].typ, entry.field(i));
        }
    }
    u
}

/// `row_upd_build_difference_binary`: what makes the record of the clustered index the entry
pub fn row_upd_build_difference_binary(
    index: &dict_index_t,
    entry: &dtuple_t,
    p: &[u8],
    rec: usize,
    offsets: &Offsets,
    no_sys: bool,
) -> DbResult<upd_t> {
    let mut u = upd_t::new();
    let trx_id_pos = index.get_sys_col_pos(DATA_TRX_ID).expect("a clustered index");
    for i in (0..entry.n_fields()).filter(|i| !no_sys || !(trx_id_pos..trx_id_pos + 2).contains(i)) {
        let f = &entry.fields[i];
        if f.ext != offsets.nth_extern(index, i) || rec_get_nth_field(p, rec, offsets, index, i) != entry.field(i) {
            u.push(i, f.typ, entry.field(i));
            u.vals.fields.last_mut().unwrap().ext = f.ext;
        }
    }
    if index.table.has_indexed_v_cols() {
        let mut old = dtuple_t::default();
        row_build(&mut old, p, rec, index, offsets);
        row_compute_v_cols(&mut old, &index.table)?;
        for (v, c) in index.table.v_cols.iter().enumerate().filter(|(_, c)| c.ord_part) {
            if old.v_field(v) != entry.v_field(v) {
                u.push_v(v, c.typ, old.v_field(v), entry.v_field(v));
            }
        }
        u.old_vrow.copy_v_fields(&old);
    }
    Ok(u)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum upd_node_state {
    #[default]
    UPD_NODE_UPDATE_CLUSTERED,
    /// The old record is marked deleted; the new one is not in yet.
    UPD_NODE_INSERT_CLUSTERED,
    UPD_NODE_UPDATE_ALL_SEC,
    UPD_NODE_UPDATE_SOME_SEC,
}
use upd_node_state::*;

/// `upd_node_t`: an update or a delete of the row that a cursor on the clustered index remembers.
///
/// An error `DB_LOCK_WAIT` leaves the node where it was: after the wait the same call goes on from there.
#[derive(Default)]
pub struct upd_node_t {
    pub is_delete: bool,
    /// `trx->fts_next_doc_id`: the number that the document gets with its new text
    pub fts_next_doc_id: Option<u64>,
    /// Fields of the clustered index and their new values
    pub update: upd_t,
    cmpl_info: u32,
    state: upd_node_state,
    index: usize,
    row: dtuple_t,
    ext: row_ext_t,
    upd_row: dtuple_t,
    upd_ext: row_ext_t,
}

impl upd_node_t {
    /// For the next row
    pub fn reset(&mut self) {
        self.update.clear();
        self.fts_next_doc_id = None;
        self.state = UPD_NODE_UPDATE_CLUSTERED;
        self.index = 0;
    }

    /// `row_upd_store_row`: the row before and after the change
    fn store_row(&mut self, page: &[u8], rec: usize, clust: &dict_index_t, offsets: &Offsets) -> DbResult<()> {
        row_build(&mut self.row, page, rec, clust, offsets);
        let atomic = clust.table.has_atomic_blobs();
        self.ext = row_ext_t::default();
        if atomic {
            self.ext.fill(&clust.table, &self.row)?;
        }
        // `row_upd_store_v_row`
        if clust.table.has_indexed_v_cols() {
            if self.update.old_vrow.v_fields.is_empty() {
                row_compute_v_cols(&mut self.row, &clust.table)?;
                self.update.old_vrow.copy_v_fields(&self.row);
            } else {
                self.row.copy_v_fields(&self.update.old_vrow);
            }
        }
        if !self.is_delete {
            self.upd_row.clone_from(&self.row);
            row_upd_replace(&mut self.upd_row, clust, &self.update);
            self.upd_ext.fill(&clust.table, &self.upd_row)?;
        }
        Ok(())
    }

    /// `row_upd_clust_step`
    fn clust_step(&mut self, table: &dict_table_t, pcur: &mut btr_pcur_t, trx: &mut trx_t) -> DbResult<()> {
        let index = table.first_index();
        let flags = dml_flags(table);
        if self.state == UPD_NODE_INSERT_CLUSTERED {
            self.insert_clustered(index, trx)?;
            (self.state, self.index) = (UPD_NODE_UPDATE_ALL_SEC, 1);
            return Ok(());
        }
        let mut mtr = mtr_t::start_for(table.is_temporary());
        if !pcur.restore_position(&mut mtr, index, BTR_MODIFY_LEAF)? {
            return Err(dberr_t::DB_RECORD_NOT_FOUND);
        }
        let mut offsets = Offsets::new();
        pcur.btr_cur.get_offsets(&mtr, index, &mut offsets);
        let (b, rec) = (pcur.block(), pcur.rec());
        if flags & BTR_NO_LOCKING_FLAG == 0 {
            lock_clust_rec_modify_check_and_lock(&mtr, b, rec, index, &offsets, trx)?;
        }
        if self.is_delete || self.cmpl_info & UPD_NODE_NO_ORD_CHANGE == 0 {
            self.store_row(mtr.page(b), rec, index, &offsets)?;
        }
        if self.is_delete {
            btr_cur_del_mark_set_clust_rec(&mut mtr, flags, index, b, rec, &offsets, Some(&self.row), trx)?;
            (self.state, self.index) = (UPD_NODE_UPDATE_ALL_SEC, 1);
            return Ok(());
        }
        let row = Some((&self.row, Some(&self.ext)));
        if self.cmpl_info & UPD_NODE_NO_ORD_CHANGE == 0 && row_upd_changes_ord_field_binary(index, &self.update, row)? {
            // `row_upd_clust_rec_by_insert`: another key is another record.
            if !rec_get_deleted_flag(mtr.page(b), rec, offsets.comp()) {
                btr_cur_del_mark_set_clust_rec(&mut mtr, flags, index, b, rec, &offsets, Some(&self.row), trx)?;
                if offsets.any_extern() {
                    btr_cur_disown_inherited_fields(&mut mtr, b, rec, index, &offsets, &self.update);
                }
            }
            drop(mtr);
            self.state = UPD_NODE_INSERT_CLUSTERED;
            self.insert_clustered(index, trx)?;
            (self.state, self.index) = (UPD_NODE_UPDATE_ALL_SEC, 1);
            return Ok(());
        }
        self.update_clust_rec(mtr, index, pcur, &mut offsets, flags, trx)?;
        (self.state, self.index) = (UPD_NODE_UPDATE_SOME_SEC, 1);
        Ok(())
    }

    fn insert_clustered(&mut self, index: &dict_index_t, trx: &mut trx_t) -> DbResult<()> {
        let mut entry = dtuple_t::default();
        if !row_build_index_entry(&mut entry, &self.upd_row, Some(&self.upd_ext), index)? {
            return Err(dberr_t::DB_CORRUPTION);
        }
        // `row_upd_clust_rec_by_insert_inherit`: external values that stay belong to the new record.
        for i in 0..entry.n_fields() {
            if entry.fields[i].ext && self.update.find(i).is_none() {
                let v = entry.field_mut(i).unwrap();
                let o = v.len() - BTR_EXTERN_FIELD_REF_SIZE + BTR_EXTERN_LEN;
                v[o] = v[o] & !BTR_EXTERN_OWNER_FLAG | BTR_EXTERN_INHERITED_FLAG;
            }
        }
        row_upd_index_entry_sys_field(&mut entry, index, DATA_TRX_ID, trx.id);
        row_ins_clust_index_entry(index, &mut entry, trx)
    }

    /// `row_upd_clust_rec`
    fn update_clust_rec(
        &mut self,
        mut mtr: mtr_t,
        index: &dict_index_t,
        pcur: &mut btr_pcur_t,
        offsets: &mut Offsets,
        flags: u32,
        trx: &mut trx_t,
    ) -> DbResult<()> {
        let (flags, info, trx_id) = (flags | BTR_NO_LOCKING_FLAG, self.cmpl_info, trx.id);
        if let Some(n) = row_upd_get_new_autoinc_counter(index, &self.update) {
            dict_table_autoinc_log(&mut mtr, &index.table, n);
        }
        let (u, c) = (&mut self.update, &mut pcur.btr_cur);
        let r = btr_cur_optimistic_update(&mut mtr, flags, index, c, offsets, u, info, Some(trx), trx_id);
        if !matches!(r, Err(dberr_t::DB_OVERFLOW | dberr_t::DB_UNDERFLOW)) {
            return r;
        }
        mtr.restart();
        if !pcur.restore_position(&mut mtr, index, BTR_MODIFY_TREE)? {
            return Err(dberr_t::DB_CORRUPTION);
        }
        let (flags, undo_no) = (flags | BTR_KEEP_POS_FLAG, trx.undo_no);
        let t = Some(&mut *trx);
        let big_rec = btr_cur_pessimistic_update(&mut mtr, flags, index, pcur, offsets, u, info, t, trx_id, undo_no)?;
        if let Some(b) = big_rec {
            btr_store_big_rec_extern_fields(&mut mtr, index, pcur, offsets, &b, trx.last_undo())?;
        }
        Ok(())
    }

    /// `row_upd_sec_index_entry`: the old entry is marked deleted, the new one goes in.
    fn sec_index_entry(&mut self, index: &dict_index_t, trx: &mut trx_t) -> DbResult<()> {
        let mut entry = dtuple_t::default();
        if !row_build_index_entry(&mut entry, &self.row, Some(&self.ext), index)? {
            return Err(dberr_t::DB_CORRUPTION);
        }
        log_sys().free_check();
        let mut mtr = mtr_t::start_for(index.table.is_temporary());
        let mut pcur = btr_pcur_t::default();
        if row_search_index_entry(
            &mut mtr,
            &mut pcur,
            BTR_MODIFY_LEAF | BTR_RTREE_DELETE_MARK,
            index,
            &entry,
        )? && !rec_get_deleted_flag(mtr.page(pcur.block()), pcur.rec(), index.table.is_comp())
        {
            let flags = dml_flags(&index.table);
            btr_cur_del_mark_set_sec_rec(&mut mtr, flags, index, &pcur.btr_cur, true, Some(trx))?;
        }
        drop(mtr);
        if self.is_delete {
            return Ok(());
        }
        if !row_build_index_entry(&mut entry, &self.upd_row, Some(&self.upd_ext), index)? {
            return Err(dberr_t::DB_CORRUPTION);
        }
        row_ins_sec_index_entry(index, &mut entry, trx)
    }

    /// `row_upd`
    pub fn row_upd(&mut self, table: &dict_table_t, pcur: &mut btr_pcur_t, trx: &mut trx_t) -> DbResult<()> {
        self.cmpl_info = if self.is_delete || row_upd_changes_some_index_ord_field_binary(table, &self.update) {
            0
        } else {
            UPD_NODE_NO_ORD_CHANGE
        };
        if matches!(self.state, UPD_NODE_UPDATE_CLUSTERED | UPD_NODE_INSERT_CLUSTERED) {
            log_sys().free_check();
            self.clust_step(table, pcur, trx)?;
        }
        if self.cmpl_info & UPD_NODE_NO_ORD_CHANGE != 0 {
            return Ok(());
        }
        while let Some(index) = table.indexes.get(self.index) {
            // `row_upd_sec_step`
            let row = Some((&self.row, Some(&self.ext)));
            if self.state == UPD_NODE_UPDATE_ALL_SEC || row_upd_changes_ord_field_binary(index, &self.update, row)? {
                self.sec_index_entry(index, trx)?;
            }
            self.index += 1;
        }
        Ok(())
    }
}
