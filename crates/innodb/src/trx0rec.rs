// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/trx/trx0rec.cc, storage/innobase/include/trx0rec.h,
// storage/innobase/include/trx0rec.ic.
//! Undo records.

use gis::Mbr;
use gis::rtree_support::*;

use crate::buf0buf::*;
use crate::data0data::*;
use crate::data0type::*;
use crate::db0err::*;
use crate::dict0dict::*;
use crate::dict0mem::*;
use crate::fil0types::*;
use crate::lob0lob::*;
use crate::mach0data::*;
use crate::mtr0log::*;
use crate::mtr0mtr::*;
use crate::mtr0types::*;
use crate::rem0rec::*;
use crate::row0row::*;
use crate::row0upd::*;
use crate::sync0rw::*;
use crate::trx0sys::*;
use crate::trx0trx::*;
use crate::trx0undo::*;
use crate::univ::*;

/// What a transaction does to a record of the clustered index, for its undo record
pub enum UndoOp<'a> {
    Insert(&'a dtuple_t),
    Update {
        page: &'a [u8],
        rec: usize,
        offsets: &'a Offsets,
        update: &'a upd_t,
        cmpl_info: u32,
    },
    DeleteMark {
        page: &'a [u8],
        rec: usize,
        offsets: &'a Offsets,
        /// The row, if columns that indexes need are not in the record
        entry: Option<&'a dtuple_t>,
    },
}

/// `UPD_NODE_…`: what an update leaves alone: the key fields of every index, the length of every field
pub const UPD_NODE_NO_ORD_CHANGE: u32 = 1;
pub const UPD_NODE_NO_SIZE_CHANGE: u32 = 2;
const TRX_UNDO_CMPL_INFO_MULT: u8 = 16;
const VIRTUAL_COL_UNDO_FORMAT_1: u8 = 0xF1;
/// A byte of flags follows the type.
const TRX_UNDO_MODIFY_BLOB: u8 = 64;
const TRX_UNDO_UPD_EXTERN: u8 = 128;
const SPATIAL_STATUS_SHIFT: u32 = 12;
const SPATIAL_STATUS_MASK: u32 = 3 << SPATIAL_STATUS_SHIFT;
/// `spatial_status_t`: whether a column is in no spatial index, in one and with a prefix in another, or in a spatial one only
const SPATIAL_NONE: u32 = 1 << SPATIAL_STATUS_SHIFT;
const SPATIAL_MIXED: u32 = 2 << SPATIAL_STATUS_SHIFT;
const SPATIAL_ONLY: u32 = 3 << SPATIAL_STATUS_SHIFT;

fn push_field(b: &mut Vec<u8>, v: Option<&[u8]>) {
    match v {
        None => mach_write_compressed(b, UNIV_SQL_NULL),
        Some(v) => {
            mach_write_compressed(b, v.len() as u32);
            b.extend_from_slice(v);
        }
    }
}

/// `trx_undo_page_report_insert`
fn trx_undo_report_insert(b: &mut Vec<u8>, undo_no: undo_no_t, index: &dict_index_t, entry: &dtuple_t) {
    b.push(TRX_UNDO_INSERT_REC);
    mach_u64_write_much_compressed(b, undo_no);
    mach_u64_write_much_compressed(b, index.table.id);
    (0..index.n_uniq).for_each(|i| push_field(b, entry.field(i)));
    if !index.table.v_cols.is_empty() {
        let at = b.len();
        b.extend_from_slice(&[0; 2]);
        push_v_cols(b, &index.table, entry);
        let len = b.len() - at;
        mach_write_to_2(b, at, len);
    }
}

/// `trx_undo_log_v_idx`: says which virtual column it is by the indexes that have it. The first of its kind in a part of the record
/// has a mark before it.
fn push_v_idx(b: &mut Vec<u8>, table: &dict_table_def, v_pos: usize, first: &mut bool) {
    mach_write_compressed(b, (REC_MAX_N_FIELDS + v_pos) as u32);
    if std::mem::take(first) {
        b.push(VIRTUAL_COL_UNDO_FORMAT_1);
    }
    let at = b.len();
    b.extend_from_slice(&[0; 2]);
    let indexes = &table.v_indexes[v_pos];
    mach_write_compressed(b, indexes.len() as u32);
    for (id, nth_field) in indexes {
        mach_u64_write_much_compressed(b, *id);
        mach_write_compressed(b, *nth_field as u32);
    }
    let len = b.len() - at;
    mach_write_to_2(b, at, len);
}

fn push_v_field(b: &mut Vec<u8>, table: &dict_table_def, v_pos: usize, v: Option<&[u8]>) {
    push_field(b, v.map(|v| &v[..v.len().min(table.max_v_len_in_undo(v_pos))]));
}

/// The virtual columns that indexes have
fn push_v_cols(b: &mut Vec<u8>, table: &dict_table_def, row: &dtuple_t) {
    let mut first = true;
    for v in (0..table.v_cols.len()).filter(|&v| table.v_cols[v].ord_part) {
        push_v_idx(b, table, v, &mut first);
        push_v_field(b, table, v, if row.v_fields.is_empty() { None } else { row.v_field(v) });
    }
}

/// `trx_undo_page_report_modify_ext`: an external value: its reference, and if indexes need it the start of the value
fn push_ext_field(b: &mut Vec<u8>, v: &[u8], prefix_len: Option<usize>, spatial: u32) -> DbResult<()> {
    let Some(n) = prefix_len.filter(|&n| n > 0) else {
        mach_write_compressed(b, UNIV_EXTERN_STORAGE_FIELD + v.len() as u32 + spatial);
        b.extend_from_slice(v);
        return Ok(());
    };
    mach_write_compressed(b, UNIV_EXTERN_STORAGE_FIELD);
    mach_write_compressed(b, v.len() as u32);
    // `trx_undo_page_fetch_ext`
    let (local, field_ref) = v.split_at(v.len() - BTR_EXTERN_FIELD_REF_SIZE);
    let mut value = local[..local.len().min(n)].to_vec();
    let rest = n - value.len();
    lob_read(&buf_pool(), &ref_t::parse(field_ref), rest, &mut value)?;
    value.extend_from_slice(field_ref);
    mach_write_compressed(b, value.len() as u32 + spatial);
    b.extend_from_slice(&value);
    Ok(())
}

/// `trx_undo_page_report_modify`. Returns whether purge will have to look at the record.
#[allow(clippy::too_many_arguments)]
fn trx_undo_report_modify(
    b: &mut Vec<u8>,
    trx_id: trx_id_t,
    undo_no: undo_no_t,
    index: &dict_index_t,
    page: &[u8],
    rec: usize,
    offsets: &Offsets,
    update: Option<&upd_t>,
    v_row: Option<&dtuple_t>,
    cmpl_info: u32,
) -> DbResult<bool> {
    let table = &index.table;
    let field = |i| rec_get_nth_field(page, rec, offsets, index, i);
    let sys = rec + row_get_trx_id_offset(index, offsets);
    let old_trx_id = mach_read_from_6(page, sys);
    let deleted = rec_get_deleted_flag(page, rec, offsets.comp());
    let typ = match update {
        None => TRX_UNDO_DEL_MARK_REC,
        Some(_) if deleted => TRX_UNDO_UPD_DEL_REC,
        Some(_) => TRX_UNDO_UPD_EXIST_REC,
    };
    // Purge may already have freed what a record marked deleted by another transaction refers to.
    let ignore_prefix = typ == TRX_UNDO_UPD_DEL_REC && old_trx_id != trx_id;
    let type_at = b.len();
    b.push(typ | (cmpl_info as u8 * TRX_UNDO_CMPL_INFO_MULT) | TRX_UNDO_MODIFY_BLOB);
    b.push(0);
    mach_u64_write_much_compressed(b, undo_no);
    mach_u64_write_much_compressed(b, table.id);
    b.push(rec_get_info_bits(page, rec, offsets.comp()));
    mach_u64_write_compressed(b, old_trx_id);
    mach_u64_write_compressed(b, mach_read_from_7(page, sys + DATA_TRX_ID_LEN));
    (0..index.n_uniq).for_each(|i| push_field(b, field(i)));
    let mut del_marks = false;
    let stored_pos = |i: usize| {
        if index.row_versions {
            index.get_field(i).phy_pos as u32
        } else {
            i as u32
        }
    };
    let prefix = |i: usize, len: usize| {
        let col = index.get_col(i);
        let n = match col.max_prefix {
            _ if !table.has_atomic_blobs() => 0,
            0 => REC_VERSION_56_MAX_INDEX_COL_LEN,
            n => n as usize,
        };
        (col.ord_part && !ignore_prefix && len < REC_ANTELOPE_MAX_INDEX_COL_LEN).then_some(n)
    };
    if let Some(u) = update {
        mach_write_compressed(b, (u.fields.len() + u.v_cols.len()) as u32);
        for f in &u.fields {
            mach_write_compressed(b, stored_pos(f.field_no));
            let v = field(f.field_no);
            if offsets.nth_extern(index, f.field_no) {
                let v = v.expect("an external value");
                push_ext_field(b, v, prefix(f.field_no, v.len()), 0)?;
                // `trx_undo_report_blob_update`: no part of the value was updated by itself.
                b.extend_from_slice(&[0, 0]);
                b[type_at] |= TRX_UNDO_UPD_EXTERN;
                del_marks = true;
            } else {
                push_field(b, v);
            }
        }
        let mut first = true;
        for (i, &v) in u.v_cols.iter().enumerate() {
            let (old, new) = u.v_change(i);
            push_v_idx(b, table, v, &mut first);
            push_v_field(b, table, v, old);
            push_v_field(b, table, v, new);
        }
    }
    if update.is_none() || cmpl_info & UPD_NODE_NO_ORD_CHANGE == 0 {
        // Purge and rollback need all columns that indexes have.
        del_marks = true;
        let at = b.len();
        b.extend_from_slice(&[0; 2]);
        for col_no in (0..table.n_cols).filter(|&c| table.cols[c].ord_part) {
            let pos = index.get_col_pos(col_no, false, false).ok_or(dberr_t::DB_CORRUPTION)?;
            mach_write_compressed(b, stored_pos(pos));
            let v = field(pos);
            if offsets.nth_extern(index, pos) {
                let v = v.expect("an external value");
                // `get_spatial_status`
                let status = match &table.cols[col_no] {
                    c if !DATA_GEOMETRY_MTYPE(c.typ.mtype) => SPATIAL_NONE,
                    c if c.max_prefix == 0 => SPATIAL_ONLY,
                    _ => SPATIAL_MIXED,
                };
                let mbr = match status {
                    SPATIAL_NONE => None,
                    _ if ignore_prefix => Some(Mbr::default()),
                    _ => Some(rtr_mbr_of_value(index, v, true)?.1),
                };
                let spatial = status + mbr.map_or(0, |_| DATA_MBR_LEN as u32);
                if status == SPATIAL_ONLY {
                    mach_write_compressed(b, UNIV_EXTERN_STORAGE_FIELD + spatial);
                } else {
                    push_ext_field(b, v, prefix(pos, v.len()), spatial)?;
                }
                if let Some(m) = mbr {
                    b.extend_from_slice(&write_mbr(&m));
                }
            } else {
                push_field(b, v);
            }
        }
        if let Some(row) = v_row {
            push_v_cols(b, table, row);
        }
        let len = b.len() - at;
        mach_write_to_2(b, at, len);
    }
    Ok(del_marks)
}

/// Writes the undo record of a change; returns the roll pointer to it.
pub fn trx_undo_report_row_operation(trx: &mut trx_t, index: &dict_index_t, op: UndoOp<'_>) -> DbResult<roll_ptr_t> {
    let which = if index.table.is_temporary() {
        M_NOREDO
    } else {
        trx.modifies(&index.table);
        M_REDO
    };
    let mut rec = std::mem::take(&mut trx.undo_buf);
    rec.clear();
    let is_insert = matches!(op, UndoOp::Insert(_));
    let del_marks = match op {
        UndoOp::Insert(entry) => {
            trx_undo_report_insert(&mut rec, trx.undo_no, index, entry);
            false
        }
        UndoOp::Update {
            page,
            rec: r,
            offsets,
            update,
            cmpl_info,
        } => {
            let (u, v_row) = (Some(update), Some(&update.old_vrow));
            trx_undo_report_modify(
                &mut rec,
                trx.id,
                trx.undo_no,
                index,
                page,
                r,
                offsets,
                u,
                v_row,
                cmpl_info,
            )?
        }
        UndoOp::DeleteMark {
            page,
            rec: r,
            offsets,
            entry,
        } => trx_undo_report_modify(&mut rec, trx.id, trx.undo_no, index, page, r, offsets, None, entry, 0)?,
    };
    let r = trx_undo_add(trx, which, is_insert, del_marks, &rec);
    trx.undo_buf = rec;
    r
}

fn trx_undo_add(trx: &mut trx_t, which: usize, is_insert: bool, del_marks: bool, rec: &[u8]) -> DbResult<roll_ptr_t> {
    let rseg = trx.rseg(which)?;
    let undo_ptr = &mut trx.rsegs[which];
    let (slot, typ) = if is_insert {
        (&mut undo_ptr.insert_undo, TRX_UNDO_INSERT)
    } else {
        (&mut undo_ptr.update_undo, TRX_UNDO_UPDATE)
    };
    if slot.is_none() {
        *slot = Some(trx_undo_assign_undo(&rseg, typ, trx.id)?);
    }
    let undo = slot.as_mut().unwrap();
    undo.del_marks |= del_marks;
    loop {
        let mut mtr = mtr_t::start_for(which == M_NOREDO);
        let p = trx_undo_page_get(&mut mtr, undo.space, undo.last_page_no, RW_X_LATCH)?;
        let (page, log) = mtr.page_mut(p.b);
        let first_free = mach_read_from_2(page, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE);
        // `trx_undo_left`
        if rec.len() + 4 + 10 <= page.len() - FIL_PAGE_DATA_END - first_free {
            let end = first_free + rec.len() + 4;
            mach_write_to_2(page, first_free, end);
            page[first_free + 2..end - 2].copy_from_slice(rec);
            mach_write_to_2(page, end - 2, first_free);
            mach_write_to_2(page, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE, end);
            trx_undof_page_add_undo_rec_log(page, first_free, end, log);
            drop(mtr);
            let page_no = undo.last_page_no;
            undo.top = Some((page_no, first_free, trx.undo_no));
            trx.undo_no += 1;
            trx.shared
                .undo_no
                .store(trx.undo_no, std::sync::atomic::Ordering::Relaxed);
            return Ok(trx_undo_build_roll_ptr(RollPtr {
                is_insert,
                undo_space_num: undo_id2num(undo.space),
                page_no,
                offset: first_free,
            }));
        }
        // The rest of a page may have parts of records that did not fit: recovery must not see them.
        let has_recs = trx_undo_erase_page_end(page, log);
        mtr.restart();
        if !has_recs {
            let mut inner = rseg.inner.enter();
            trx_undo_free_last_page(&mut mtr, &rseg, &mut inner, undo)?;
            return Err(dberr_t::DB_UNDO_RECORD_TOO_BIG);
        }
        trx_undo_add_page(&mut mtr, &rseg, undo)?;
    }
}

/// The head of an undo record: `trx_undo_rec_get_pars`
#[derive(Clone, Copy, Debug)]
pub struct undo_pars_t {
    pub typ: u8,
    pub cmpl_info: u32,
    pub updated_extern: bool,
    lob_undo: bool,
    pub undo_no: undo_no_t,
    pub table_id: table_id_t,
    /// Where the rest begins
    pub pos: usize,
}

const BAD: dberr_t = dberr_t::DB_CORRUPTION;

/// `rec` begins with the offset of the next record, as on the page.
pub fn trx_undo_rec_get_pars(rec: &[u8]) -> DbResult<undo_pars_t> {
    let mut r = Reader::at(rec, 2);
    let get = |r: &mut Reader<'_>| {
        let t = r.u8()?;
        let lob_undo = t & TRX_UNDO_MODIFY_BLOB != 0;
        if lob_undo && r.u8()? != 0 {
            return None;
        }
        Some(undo_pars_t {
            typ: t & 15,
            cmpl_info: (t >> 4 & 3) as u32,
            updated_extern: t & TRX_UNDO_UPD_EXTERN != 0,
            lob_undo,
            undo_no: r.much_compressed()?,
            table_id: r.much_compressed()?,
            pos: 0,
        })
    };
    let mut p = get(&mut r).ok_or(BAD)?;
    p.pos = rec.len() - r.left();
    Ok(p)
}

pub fn trx_undo_rec_get_undo_no(rec: &[u8]) -> undo_no_t {
    let skip = if rec[2] & TRX_UNDO_MODIFY_BLOB != 0 { 4 } else { 3 };
    Reader::at(rec, skip).much_compressed().unwrap_or(0)
}

/// `trx_undo_rec_copy`: a record of a page, up to the next
pub fn trx_undo_rec_copy(page: &[u8], rec: usize) -> DbResult<Vec<u8>> {
    let next = mach_read_from_2(page, rec);
    Ok(page.get(rec..next).filter(|r| r.len() > 4).ok_or(BAD)?.to_vec())
}

/// `trx_undo_get_undo_rec_low`
pub fn trx_undo_get_undo_rec_low(roll_ptr: roll_ptr_t, is_temp: bool) -> DbResult<Vec<u8>> {
    let r = trx_undo_decode_roll_ptr(roll_ptr);
    let mut mtr = mtr_t::start();
    let space = trx_undo_num_to_space_id(r.undo_space_num, is_temp)?;
    let p = trx_undo_page_get(&mut mtr, space, r.page_no, RW_S_LATCH)?;
    trx_undo_rec_copy(mtr.page(p.b), r.offset)
}

/// A value of an undo record; `orig_len` is the length of the local part before its prefix was fetched.
struct UndoVal<'a> {
    data: Option<&'a [u8]>,
    ext: bool,
    orig_len: u32,
    /// The rectangle around an external geometry
    mbr: Option<&'a [u8; MBR_LEN]>,
}

/// `trx_undo_rec_get_col_val`
fn get_col_val<'a>(r: &mut Reader<'a>) -> Option<UndoVal<'a>> {
    let len = r.compressed()?;
    let mut v = UndoVal {
        data: None,
        ext: false,
        orig_len: 0,
        mbr: None,
    };
    if len == UNIV_SQL_NULL {
        return Some(v);
    }
    let n = if len == UNIV_EXTERN_STORAGE_FIELD {
        v.ext = true;
        v.orig_len = r.compressed()?;
        r.compressed()?
    } else if len > UNIV_EXTERN_STORAGE_FIELD {
        v.ext = true;
        len - UNIV_EXTERN_STORAGE_FIELD
    } else {
        len
    };
    let status = if v.ext { n & SPATIAL_STATUS_MASK } else { 0 };
    let mut data = r.bytes((n - status) as usize)?;
    if matches!(status, SPATIAL_MIXED | SPATIAL_ONLY) {
        let (value, mbr) = data.split_last_chunk()?;
        v.mbr = Some(mbr);
        if status == SPATIAL_MIXED {
            data = value;
        }
    }
    v.data = Some(data);
    Some(v)
}

/// `trx_undo_read_v_idx`: the virtual column, if an index still has it
fn read_v_idx(
    r: &mut Reader<'_>,
    table: &dict_table_def,
    stored: usize,
    old_format: &mut Option<bool>,
) -> Option<Option<usize>> {
    if old_format.is_none() {
        let mark = r.clone().u8()? == VIRTUAL_COL_UNDO_FORMAT_1;
        if mark {
            r.u8()?;
        }
        *old_format = Some(!mark);
    }
    if *old_format == Some(true) {
        return Some(Some(stored - REC_MAX_N_FIELDS));
    }
    let len = r.clone().u16()?;
    let mut part = Reader::at(r.bytes(len)?, 2);
    let mut found = None;
    for _ in 0..part.compressed()? {
        let (id, pos) = (part.much_compressed()?, part.compressed()? as usize);
        let is_it = |v: &Vec<(index_id_t, usize)>| v.contains(&(id, pos));
        found = found.or_else(|| table.v_indexes.iter().position(is_it));
    }
    Some(found)
}

fn set_val(t: &mut dtuple_t, i: usize, v: &UndoVal<'_>) {
    match v.data {
        Some(d) if v.ext => t.set_ext_field(i, d),
        d => t.set_field(i, d),
    }
}

/// `trx_undo_rec_get_row_ref`: the key of the record
pub fn trx_undo_rec_get_row_ref(rec: &[u8], pos: &mut usize, index: &dict_index_t) -> DbResult<dtuple_t> {
    let mut r = Reader::at(rec, *pos);
    let mut t = dtuple_t::new(index.n_uniq);
    dict_index_copy_types(&mut t, index, index.n_uniq);
    for i in 0..index.n_uniq {
        set_val(&mut t, i, &get_col_val(&mut r).ok_or(BAD)?);
    }
    *pos = rec.len() - r.left();
    Ok(t)
}

/// What undoes a change of a record: `trx_undo_update_rec_get_sys_cols` and `trx_undo_update_rec_get_update`
pub struct undo_update_t {
    /// The transaction that made the version before, and where that one's undo record is
    pub trx_id: trx_id_t,
    pub roll_ptr: roll_ptr_t,
    pub row_ref: dtuple_t,
    /// The old values, those of the system columns at the end
    pub update: upd_t,
    /// Where the columns of indexes begin, if there are any
    pub pos: usize,
}

pub fn trx_undo_rec_get_update(rec: &[u8], pars: &undo_pars_t, index: &dict_index_t) -> DbResult<undo_update_t> {
    let mut r = Reader::at(rec, pars.pos);
    let head = |r: &mut Reader<'_>| Some((r.u8()?, r.u64_compressed()?, r.u64_compressed()?));
    let (info_bits, trx_id, roll_ptr) = head(&mut r).ok_or(BAD)?;
    let mut pos = rec.len() - r.left();
    let row_ref = trx_undo_rec_get_row_ref(rec, &mut pos, index)?;
    let mut r = Reader::at(rec, pos);
    let mut u = upd_t::new();
    u.info_bits = info_bits;
    let mut old_format = None;
    if pars.typ != TRX_UNDO_DEL_MARK_REC {
        for _ in 0..r.compressed().ok_or(BAD)? {
            let stored = r.compressed().ok_or(BAD)? as usize;
            if stored >= REC_MAX_N_FIELDS {
                let v_pos = read_v_idx(&mut r, &index.table, stored, &mut old_format).ok_or(BAD)?;
                let (before, after) = get_col_val(&mut r).zip(get_col_val(&mut r)).ok_or(BAD)?;
                if let Some(v) = v_pos {
                    u.push_v(v, index.table.v_cols[v].typ, after.data, before.data);
                }
                continue;
            }
            if stored >= index.n_total_fields() {
                return Err(BAD);
            }
            let field_no = index.get_logical_pos(stored);
            let v = get_col_val(&mut r).ok_or(BAD)?;
            u.push(field_no, index.get_col(field_no).typ, v.data);
            let i = u.fields.len() - 1;
            u.fields[i].orig_len = v.orig_len;
            u.vals.fields[i].ext = v.ext;
            if v.ext && pars.lob_undo && pars.updated_extern {
                // `trx_undo_read_blob_update`
                if r.u8().ok_or(BAD)? != 0 {
                    return Err(BAD);
                }
                if r.compressed().ok_or(BAD)? != 0 {
                    return Err(dberr_t::DB_UNSUPPORTED);
                }
            }
        }
    }
    for (sys, val, len) in [(DATA_TRX_ID, trx_id, 6), (DATA_ROLL_PTR, roll_ptr, DATA_ROLL_PTR_LEN)] {
        let n = index.get_sys_col_pos(sys).ok_or(BAD)?;
        u.push(n, index.get_col(n).typ, Some(&val.to_be_bytes()[8 - len..]));
    }
    Ok(undo_update_t {
        trx_id,
        roll_ptr,
        row_ref,
        update: u,
        pos: rec.len() - r.left(),
    })
}

/// `trx_undo_rec_get_partial_row`: the columns that indexes have, each at its number in the table; the others have the
/// type `DATA_MISSING`.
pub fn trx_undo_rec_get_partial_row(rec: &[u8], pos: usize, index: &dict_index_t) -> DbResult<(dtuple_t, row_ext_t)> {
    let table = &index.table;
    let mut row = dtuple_t::new(table.n_cols);
    row.fields.iter_mut().for_each(|f| f.typ.mtype = DATA_MISSING);
    row.init_v(table.v_cols.len());
    let mut ext = row_ext_t::default();
    read_ord_cols(rec, pos, index, &mut row, Some(ext.mbrs.insert(Vec::new())))?;
    Ok((row, ext))
}

/// `trx_undo_read_v_cols`: of the columns of indexes only the virtual ones
pub fn trx_undo_read_v_cols(rec: &[u8], pos: usize, index: &dict_index_t, row: &mut dtuple_t) -> DbResult<()> {
    read_ord_cols(rec, pos, index, row, None)
}

/// `mbrs`: gets the rectangles of external geometries; without it only virtual columns are read.
fn read_ord_cols(
    rec: &[u8],
    pos: usize,
    index: &dict_index_t,
    row: &mut dtuple_t,
    mut mbrs: Option<&mut Vec<(usize, [u8; MBR_LEN])>>,
) -> DbResult<()> {
    let table = &index.table;
    let mut r = Reader::at(rec, pos);
    let len = r.u16().ok_or(BAD)?;
    let end = rec.len().checked_sub(pos + len).ok_or(BAD)?;
    let mut old_format = None;
    while r.left() > end {
        let stored = r.compressed().ok_or(BAD)? as usize;
        if stored >= REC_MAX_N_FIELDS {
            let v_pos = read_v_idx(&mut r, table, stored, &mut old_format).ok_or(BAD)?;
            let v = get_col_val(&mut r).ok_or(BAD)?;
            if let Some(n) = v_pos {
                row.set_v_field(n, table.v_cols[n].typ, v.data);
            }
            continue;
        }
        let v = get_col_val(&mut r).ok_or(BAD)?;
        let Some(mbrs) = mbrs.as_deref_mut() else { continue };
        let col = index.fields.get(index.get_logical_pos(stored)).ok_or(BAD)?;
        if col.col.is_instant_dropped() {
            continue;
        }
        let n = col.col.ind as usize;
        row.fields[n].typ = table.cols[n].typ;
        set_val(row, n, &v);
        mbrs.extend(v.mbr.map(|m| (n, *m)));
    }
    Ok(())
}

/// The version of a record before its last change
pub enum PrevVersion {
    /// The record in a buffer of its own, with its origin
    Version(Vec<u8>, usize),
    /// It was inserted then.
    None,
    /// Purge has been here: nobody should have asked.
    Missing,
}

/// `trx_undo_prev_version_build`. `in_purge`: the undo record is known to be there. `vrow`: the virtual columns of the version, where the
/// undo record has them; otherwise they are those of the record.
pub fn trx_undo_prev_version_build(
    page: &[u8],
    rec: usize,
    index: &dict_index_t,
    offsets: &Offsets,
    in_purge: bool,
    vrow: Option<&mut Option<dtuple_t>>,
) -> DbResult<PrevVersion> {
    let sys = rec + row_get_trx_id_offset(index, offsets);
    let roll_ptr = mach_read_from_7(page, sys + DATA_TRX_ID_LEN);
    if roll_ptr >> 55 & 1 != 0 {
        return Ok(PrevVersion::None);
    }
    let undo_rec = {
        let view = crate::trx0purge::purge_sys().view.read();
        if !in_purge && view.changes_visible(mach_read_from_6(page, sys)) {
            return Ok(PrevVersion::Missing);
        }
        trx_undo_get_undo_rec_low(roll_ptr, index.table.is_temporary())?
    };
    let pars = trx_undo_rec_get_pars(&undo_rec)?;
    if pars.table_id != index.table.id {
        return Ok(PrevVersion::None);
    }
    let mut old = trx_undo_rec_get_update(&undo_rec, &pars, index)?;
    if let Some(vrow) = vrow.filter(|_| pars.cmpl_info & UPD_NODE_NO_ORD_CHANGE == 0) {
        let v = vrow.insert(dtuple_t::default());
        v.init_v(index.table.v_cols.len());
        trx_undo_read_v_cols(&undo_rec, old.pos, index, v)?;
    }
    let extra = offsets.extra_size();
    if !row_upd_changes_field_size_or_external(index, offsets, &old.update) {
        let mut v = rec_copy(page, rec, offsets);
        row_upd_rec_in_place(&mut v, extra, index, offsets, &old.update);
        return Ok(PrevVersion::Version(v, extra));
    }
    // `row_upd_changes_disowned_external`: a version marked deleted may refer to values that purge has freed.
    let disowned = |i: usize| {
        let v = &old.update.vals;
        v.fields[i].ext && !ref_t::parse(v.field(i).unwrap()).is_owner()
    };
    if old.update.info_bits & REC_INFO_DELETED_FLAG != 0
        && (0..old.update.fields.len()).any(disowned)
        && crate::trx0purge::purge_sys().view.read().changes_visible(old.trx_id)
    {
        return Ok(PrevVersion::None);
    }
    let mut entry = dtuple_t::default();
    row_rec_to_index_entry(&mut entry, page, rec, index, offsets);
    row_upd_index_replace_new_col_vals_index_pos(&mut entry, index, &mut old.update, false);
    let mut v = vec![0; rec_get_converted_size(index, &entry)];
    let origin = rec_convert_dtuple_to_rec(&mut v, index, &entry);
    Ok(PrevVersion::Version(v, origin))
}

/// `trx_undof_page_add_undo_rec_log`
pub fn trx_undof_page_add_undo_rec_log(page: &[u8], old_free: usize, new_free: usize, log: &mut mlog_t) {
    if let Some(b) = mlog_open(log, page, MLOG_UNDO_INSERT) {
        let rec = &page[old_free + 2..new_free - 2];
        b.extend_from_slice(&(rec.len() as u16).to_be_bytes());
        b.extend_from_slice(rec);
    }
}

/// `trx_undo_parse_add_undo_rec`
pub fn trx_undo_parse_add_undo_rec(r: &mut Reader<'_>, page: Option<&mut [u8]>) -> Option<()> {
    let len = r.u16()?;
    let rec = r.bytes(len)?;
    let Some(page) = page else { return Some(()) };
    let first_free = mach_read_from_2(page, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE);
    let end = first_free + 4 + len;
    if end > page.len() - FIL_PAGE_DATA_END {
        return None;
    }
    mach_write_to_2(page, first_free, end);
    page[first_free + 2..first_free + 2 + len].copy_from_slice(rec);
    mach_write_to_2(page, first_free + 2 + len, first_free);
    mach_write_to_2(page, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE, end);
    Some(())
}

/// `trx_undo_erase_page_end`: false if the page had no record
pub fn trx_undo_erase_page_end(page: &mut [u8], log: &mut mlog_t) -> bool {
    let first_free = mach_read_from_2(page, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE);
    let end = page.len() - FIL_PAGE_DATA_END;
    page[first_free..end].fill(0xFF);
    mlog_open(log, page, MLOG_UNDO_ERASE_END);
    first_free != TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_HDR_SIZE
}
