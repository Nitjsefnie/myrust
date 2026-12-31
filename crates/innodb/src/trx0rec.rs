// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/trx/trx0rec.cc, storage/innobase/include/trx0rec.h,
// storage/innobase/include/trx0rec.ic.
//! Undo records.

use crate::data0data::*;
use crate::db0err::*;
use crate::dict0mem::*;
use crate::fil0types::*;
use crate::mach0data::*;
use crate::mtr0log::*;
use crate::mtr0types::*;
use crate::rem0rec::*;
use crate::row0upd::*;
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

/// Writes the undo record of a change; returns the roll pointer to it.
pub fn trx_undo_report_row_operation(_trx: &mut trx_t, _index: &dict_index_t, _op: UndoOp<'_>) -> DbResult<roll_ptr_t> {
    todo!("trx0rec.cc: trx_undo_report_row_operation")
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
