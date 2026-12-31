// Copyright (c) 1994, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/btr/btr0cur.cc, storage/innobase/include/btr0cur.h,
// storage/innobase/include/btr0cur.ic, storage/innobase/include/btr0types.h.
//! Finding a place in a B-tree, and changing records there.

use crate::dict0mem::*;
use crate::mach0data::*;
use crate::mtr0log::*;
use crate::mtr0types::*;
use crate::rem0rec::*;
use crate::row0upd::*;
use crate::univ::*;

/// Flags of the functions that change records
pub const BTR_NO_UNDO_LOG_FLAG: u32 = 1;
pub const BTR_NO_LOCKING_FLAG: u32 = 2;
/// The update writes the system columns itself: rollback and online DDL.
pub const BTR_KEEP_SYS_FLAG: u32 = 4;
pub const BTR_KEEP_POS_FLAG: u32 = 8;
pub const BTR_CREATE_FLAG: u32 = 16;
pub const BTR_KEEP_IBUF_BITMAP: u32 = 32;

/// `btr_cur_del_mark_set_clust_rec_log`
pub fn btr_cur_del_mark_set_clust_rec_log(
    page: &[u8],
    rec: usize,
    index: &dict_index_t,
    trx_id: trx_id_t,
    roll_ptr: roll_ptr_t,
    log: &mut mlog_t,
) {
    if let Some(b) = mlog_open_and_write_index(log, page, index, MLOG_REC_CLUST_DELETE_MARK) {
        b.extend_from_slice(&[0, 1]);
        row_upd_write_sys_vals_to_log(b, index, trx_id, roll_ptr);
        b.extend_from_slice(&(rec as u16).to_be_bytes());
    }
}

fn parse_offset(r: &mut Reader<'_>) -> Option<usize> {
    r.u16().filter(|&o| o < srv_page_size())
}

pub fn btr_cur_parse_del_mark_set_clust_rec(
    r: &mut Reader<'_>,
    page: Option<&mut [u8]>,
    index: &dict_index_t,
) -> Option<()> {
    let (flags, val) = (r.u8()? as u32, r.u8()?);
    let (pos, trx_id, roll_ptr) = row_upd_parse_sys_vals(r)?;
    let rec = parse_offset(r)?;
    if let Some(p) = page {
        rec_set_deleted_flag(p, rec, index.table.is_comp(), val != 0);
        if flags & BTR_KEEP_SYS_FLAG == 0 {
            let mut offsets = Offsets::new();
            rec_get_offsets(p, rec, index, &mut offsets, ULINT_UNDEFINED);
            row_upd_rec_sys_fields_in_recovery(p, rec, &offsets, pos, trx_id, roll_ptr);
        }
    }
    Some(())
}

/// `btr_rec_set_deleted_flag` with `btr_cur_del_mark_set_sec_rec_log`
pub fn btr_cur_del_mark_set_sec_rec_low(page: &mut [u8], rec: usize, val: bool, log: &mut mlog_t) {
    let comp = crate::page0page::page_is_comp(page);
    rec_set_deleted_flag(page, rec, comp, val);
    if let Some(b) = mlog_open(log, page, MLOG_REC_SEC_DELETE_MARK) {
        b.push(val as u8);
        b.extend_from_slice(&(rec as u16).to_be_bytes());
    }
}

pub fn btr_cur_parse_del_mark_set_sec_rec(r: &mut Reader<'_>, page: Option<&mut [u8]>) -> Option<()> {
    let val = r.u8()? != 0;
    let rec = parse_offset(r)?;
    if let Some(p) = page {
        btr_cur_del_mark_set_sec_rec_low(p, rec, val, &mut mlog_t::none());
    }
    Some(())
}

/// `btr_cur_update_in_place_log`
#[allow(clippy::too_many_arguments)]
pub fn btr_cur_update_in_place_log(
    flags: u32,
    page: &[u8],
    rec: usize,
    index: &dict_index_t,
    update: &upd_t,
    trx_id: trx_id_t,
    roll_ptr: roll_ptr_t,
    log: &mut mlog_t,
) {
    let Some(b) = mlog_open_and_write_index(log, page, index, MLOG_REC_UPDATE_IN_PLACE) else {
        return;
    };
    b.push(flags as u8);
    if index.is_clustered() {
        row_upd_write_sys_vals_to_log(b, index, trx_id, roll_ptr);
    } else {
        // Position 0, roll pointer 0, transaction 0
        b.extend_from_slice(&[0; 1 + 7 + 5]);
    }
    b.extend_from_slice(&(rec as u16).to_be_bytes());
    row_upd_index_write_log(b, update);
}

pub fn btr_cur_parse_update_in_place(r: &mut Reader<'_>, page: Option<&mut [u8]>, index: &dict_index_t) -> Option<()> {
    let flags = r.u8()? as u32;
    let (pos, trx_id, roll_ptr) = row_upd_parse_sys_vals(r)?;
    let rec = parse_offset(r)?;
    let update = row_upd_index_parse(r, index)?;
    if let Some(p) = page {
        let mut offsets = Offsets::new();
        rec_get_offsets(p, rec, index, &mut offsets, ULINT_UNDEFINED);
        if flags & BTR_KEEP_SYS_FLAG == 0 {
            row_upd_rec_sys_fields_in_recovery(p, rec, &offsets, pos, trx_id, roll_ptr);
        }
        row_upd_rec_in_place(p, rec, index, &offsets, &update);
    }
    Some(())
}
