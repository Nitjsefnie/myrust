// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/include/trx0undo.h, storage/innobase/include/trx0undo.ic.
//! Undo logs: their pages, what a roll pointer consists of, and the logs of running transactions. Each log is a segment
//! of its own; short ones are kept for the next transaction.

use crate::db0err::*;
use crate::fil0fil::*;
use crate::fil0types::*;
use crate::fsp0fsp::*;
use crate::fsp0types::*;
use crate::fut0lst::*;
use crate::mach0data::*;
use crate::mtr0log::*;
use crate::mtr0mtr::*;
use crate::mtr0types::*;
use crate::page0page::FSEG_HEADER_SIZE;
use crate::sync0rw::*;
use crate::sync0types::*;
use crate::trx0rec::*;
use crate::trx0rseg::*;
use crate::trx0sys::*;
use crate::univ::*;

pub const TRX_UNDO_INSERT: usize = 1;
pub const TRX_UNDO_UPDATE: usize = 2;
pub const TRX_UNDO_ACTIVE: usize = 1;
/// Kept for the next transaction
pub const TRX_UNDO_CACHED: usize = 2;
pub const TRX_UNDO_TO_FREE: usize = 3;
pub const TRX_UNDO_TO_PURGE: usize = 4;
pub const TRX_UNDO_PREPARED_80028: usize = 5;
pub const TRX_UNDO_PREPARED: usize = 6;
pub const TRX_UNDO_PREPARED_IN_TC: usize = 7;

/// Header of every undo page
pub const TRX_UNDO_PAGE_HDR: usize = FSEG_PAGE_DATA;
pub const TRX_UNDO_PAGE_TYPE: usize = 0;
pub const TRX_UNDO_PAGE_START: usize = 2;
pub const TRX_UNDO_PAGE_FREE: usize = 4;
pub const TRX_UNDO_PAGE_NODE: usize = 6;
pub const TRX_UNDO_PAGE_HDR_SIZE: usize = 6 + FLST_NODE_SIZE;
/// Header of the segment, on its first page
pub const TRX_UNDO_SEG_HDR: usize = TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_HDR_SIZE;
pub const TRX_UNDO_STATE: usize = 0;
pub const TRX_UNDO_LAST_LOG: usize = 2;
pub const TRX_UNDO_FSEG_HEADER: usize = 4;
pub const TRX_UNDO_PAGE_LIST: usize = 4 + FSEG_HEADER_SIZE;
pub const TRX_UNDO_SEG_HDR_SIZE: usize = 4 + FSEG_HEADER_SIZE + FLST_BASE_NODE_SIZE;
/// Header of one transaction's log
pub const TRX_UNDO_TRX_ID: usize = 0;
pub const TRX_UNDO_TRX_NO: usize = 8;
pub const TRX_UNDO_DEL_MARKS: usize = 16;
pub const TRX_UNDO_LOG_START: usize = 18;
pub const TRX_UNDO_FLAGS: usize = 20;
pub const TRX_UNDO_FLAG_XID: usize = 1;
pub const TRX_UNDO_FLAG_GTID: usize = 2;
pub const TRX_UNDO_FLAG_XA_PREPARE_GTID: usize = 4;
pub const TRX_UNDO_DICT_TRANS: usize = 21;
pub const TRX_UNDO_TABLE_ID: usize = 22;
pub const TRX_UNDO_NEXT_LOG: usize = 30;
pub const TRX_UNDO_PREV_LOG: usize = 32;
pub const TRX_UNDO_HISTORY_NODE: usize = 34;
pub const TRX_UNDO_LOG_OLD_HDR_SIZE: usize = 34 + FLST_NODE_SIZE;
pub const TRX_UNDO_XA_FORMAT: usize = TRX_UNDO_LOG_OLD_HDR_SIZE;
pub const TRX_UNDO_XA_TRID_LEN: usize = TRX_UNDO_XA_FORMAT + 4;
pub const TRX_UNDO_XA_BQUAL_LEN: usize = TRX_UNDO_XA_TRID_LEN + 4;
pub const TRX_UNDO_XA_XID: usize = TRX_UNDO_XA_BQUAL_LEN + 4;
pub const XIDDATASIZE: usize = 128;
pub const TRX_UNDO_LOG_XA_HDR_SIZE: usize = TRX_UNDO_XA_XID + XIDDATASIZE;
pub const TRX_UNDO_LOG_GTID_VERSION: usize = TRX_UNDO_LOG_XA_HDR_SIZE;
pub const TRX_UNDO_LOG_GTID: usize = TRX_UNDO_LOG_XA_HDR_SIZE + 1;
pub const TRX_UNDO_LOG_GTID_LEN: usize = 64;
pub const TRX_UNDO_LOG_GTID_HDR_SIZE: usize = TRX_UNDO_LOG_GTID + TRX_UNDO_LOG_GTID_LEN;
pub const TRX_UNDO_LOG_GTID_XA: usize = TRX_UNDO_LOG_GTID_HDR_SIZE;
pub const TRX_UNDO_LOG_GTID_XA_HDR_SIZE: usize = TRX_UNDO_LOG_GTID_XA + TRX_UNDO_LOG_GTID_LEN;

/// Types of undo records
pub const TRX_UNDO_INSERT_REC: u8 = 11;
/// Update of a record that is not marked deleted
pub const TRX_UNDO_UPD_EXIST_REC: u8 = 12;
/// Update of one that is: it comes back as another row.
pub const TRX_UNDO_UPD_DEL_REC: u8 = 13;
pub const TRX_UNDO_DEL_MARK_REC: u8 = 14;

/// `DB_ROLL_PTR`: where the undo record of a record's last change is
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RollPtr {
    pub is_insert: bool,
    /// Number of the undo tablespace, 0 for the system tablespace
    pub undo_space_num: u8,
    pub page_no: page_no_t,
    pub offset: usize,
}

/// `trx_undo_build_roll_ptr`
pub fn trx_undo_build_roll_ptr(r: RollPtr) -> roll_ptr_t {
    (r.is_insert as u64) << 55 | (r.undo_space_num as u64) << 48 | (r.page_no as u64) << 16 | r.offset as u64
}

/// `trx_undo_decode_roll_ptr`
pub fn trx_undo_decode_roll_ptr(v: roll_ptr_t) -> RollPtr {
    RollPtr {
        is_insert: v >> 55 & 1 != 0,
        undo_space_num: (v >> 48 & 0x7F) as u8,
        page_no: (v >> 16) as u32,
        offset: v as u16 as usize,
    }
}

/// The logs of a segment, newest first: offsets of their headers on the segment's first page
pub fn trx_undo_logs(page: &[u8]) -> Vec<usize> {
    let mut o = mach_read_from_2(page, TRX_UNDO_SEG_HDR + TRX_UNDO_LAST_LOG);
    let mut logs = Vec::new();
    while o != 0 && o + TRX_UNDO_LOG_OLD_HDR_SIZE < page.len() && logs.last().is_none_or(|&l| o < l) {
        logs.push(o);
        o = mach_read_from_2(page, o + TRX_UNDO_PREV_LOG);
    }
    logs
}

/// `trx_undo_page_init`
pub fn trx_undo_page_init(page: &mut [u8], typ: usize, log: &mut mlog_t) {
    let start = TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_HDR_SIZE;
    mach_write_to_2(page, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_TYPE, typ);
    mach_write_to_2(page, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_START, start);
    mach_write_to_2(page, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE, start);
    fil_page_set_type(page, FIL_PAGE_UNDO_LOG);
    if let Some(b) = mlog_open(log, page, MLOG_UNDO_INIT) {
        mach_write_compressed(b, typ as u32);
    }
}

fn trx_undo_header_log(page: &[u8], typ: mlog_id_t, trx_id: trx_id_t, log: &mut mlog_t) {
    if let Some(b) = mlog_open(log, page, typ) {
        mach_u64_write_compressed(b, trx_id);
    }
}

/// `trx_undo_header_create`: a header for the log of a transaction behind the logs on the segment's first page
pub fn trx_undo_header_create(page: &mut [u8], trx_id: trx_id_t, log: &mut mlog_t) -> usize {
    let free = mach_read_from_2(page, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE);
    let new_free = free + TRX_UNDO_LOG_OLD_HDR_SIZE;
    assert!(free + TRX_UNDO_LOG_GTID_XA_HDR_SIZE < page.len() - 100);
    mach_write_to_2(page, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_START, new_free);
    mach_write_to_2(page, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE, new_free);
    mach_write_to_2(page, TRX_UNDO_SEG_HDR + TRX_UNDO_STATE, TRX_UNDO_ACTIVE);
    let prev_log = mach_read_from_2(page, TRX_UNDO_SEG_HDR + TRX_UNDO_LAST_LOG);
    if prev_log != 0 {
        mach_write_to_2(page, prev_log + TRX_UNDO_NEXT_LOG, free);
    }
    mach_write_to_2(page, TRX_UNDO_SEG_HDR + TRX_UNDO_LAST_LOG, free);
    mach_write_to_2(page, free + TRX_UNDO_DEL_MARKS, 1);
    mach_write_to_8(page, free + TRX_UNDO_TRX_ID, trx_id);
    mach_write_to_2(page, free + TRX_UNDO_LOG_START, new_free);
    page[free + TRX_UNDO_FLAGS] = 0;
    page[free + TRX_UNDO_DICT_TRANS] = 0;
    mach_write_to_2(page, free + TRX_UNDO_NEXT_LOG, 0);
    mach_write_to_2(page, free + TRX_UNDO_PREV_LOG, prev_log);
    trx_undo_header_log(page, MLOG_UNDO_HDR_CREATE, trx_id, log);
    free
}

/// `trx_undo_insert_header_reuse`: the one header of a segment of inserts, whose old log nobody needs
pub fn trx_undo_insert_header_reuse(page: &mut [u8], trx_id: trx_id_t, log: &mut mlog_t) -> usize {
    let free = TRX_UNDO_SEG_HDR + TRX_UNDO_SEG_HDR_SIZE;
    let new_free = free + TRX_UNDO_LOG_OLD_HDR_SIZE;
    mach_write_to_2(page, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_START, new_free);
    mach_write_to_2(page, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE, new_free);
    mach_write_to_2(page, TRX_UNDO_SEG_HDR + TRX_UNDO_STATE, TRX_UNDO_ACTIVE);
    mach_write_to_8(page, free + TRX_UNDO_TRX_ID, trx_id);
    mach_write_to_2(page, free + TRX_UNDO_LOG_START, new_free);
    page[free + TRX_UNDO_FLAGS] = 0;
    page[free + TRX_UNDO_DICT_TRANS] = 0;
    trx_undo_header_log(page, MLOG_UNDO_HDR_REUSE, trx_id, log);
    free
}

/// An undo log with fewer bytes than this on its only page is kept: `TRX_UNDO_PAGE_REUSE_LIMIT`
fn trx_undo_page_reuse_limit() -> usize {
    3 * srv_page_size() / 4
}

/// The undo log of a transaction, for its inserts or for its other changes
#[derive(Clone, Debug)]
pub struct trx_undo_t {
    /// Slot in the rollback segment
    pub id: usize,
    pub typ: usize,
    pub state: usize,
    /// Something was marked deleted or has external values: purge has to look at every record.
    pub del_marks: bool,
    pub trx_id: trx_id_t,
    pub flag: usize,
    pub xid: Xid,
    pub space: space_id_t,
    pub hdr_page_no: page_no_t,
    pub hdr_offset: usize,
    pub last_page_no: page_no_t,
    pub size: page_no_t,
    /// The last record: page, offset, number. `None` if the log is empty.
    pub top: Option<(page_no_t, usize, undo_no_t)>,
}

/// `XID`: a transaction's name in two-phase commit
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Xid {
    /// -1 for none
    pub format_id: i32,
    pub gtrid_length: usize,
    pub bqual_length: usize,
    pub data: Vec<u8>,
}

impl Default for Xid {
    fn default() -> Self {
        Xid {
            format_id: -1,
            gtrid_length: 0,
            bqual_length: 0,
            data: Vec::new(),
        }
    }
}

fn header_ptr(mtr: &mut mtr_t, undo: &trx_undo_t) -> DbResult<ptr_t> {
    trx_undo_page_get(mtr, undo.space, undo.hdr_page_no, RW_X_LATCH)
}

/// `trx_undo_page_get`
pub fn trx_undo_page_get(mtr: &mut mtr_t, space: space_id_t, page_no: page_no_t, latch: u32) -> DbResult<ptr_t> {
    let b = mtr.page_get_level(page_id_t::new(space, page_no), latch, SYNC_TRX_UNDO_PAGE)?;
    if fil_page_get_type(mtr.page(b)) != FIL_PAGE_UNDO_LOG {
        return Err(dberr_t::DB_CORRUPTION);
    }
    Ok(ptr_t::new(b, 0))
}

/// `trx_undo_page_get_start`: where the records of a log begin on a page
fn page_start(page: &[u8], hdr_page_no: page_no_t, hdr_offset: usize) -> usize {
    if page_get_page_no(page) == hdr_page_no {
        mach_read_from_2(page, hdr_offset + TRX_UNDO_LOG_START)
    } else {
        TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_HDR_SIZE
    }
}

/// `trx_undo_page_get_end`
fn page_end(page: &[u8], hdr_page_no: page_no_t, hdr_offset: usize) -> usize {
    if page_get_page_no(page) == hdr_page_no {
        let next = mach_read_from_2(page, hdr_offset + TRX_UNDO_NEXT_LOG);
        if next != 0 {
            return next;
        }
    }
    mach_read_from_2(page, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE)
}

/// `trx_undo_page_get_last_rec`
fn page_last_rec(page: &[u8], hdr_page_no: page_no_t, hdr_offset: usize) -> Option<usize> {
    let (start, end) = (
        page_start(page, hdr_page_no, hdr_offset),
        page_end(page, hdr_page_no, hdr_offset),
    );
    (start != end).then(|| mach_read_from_2(page, end - 2))
}

/// `trx_undo_page_get_prev_rec`
fn page_prev_rec(page: &[u8], rec: usize, hdr_page_no: page_no_t, hdr_offset: usize) -> Option<usize> {
    (rec != page_start(page, hdr_page_no, hdr_offset)).then(|| mach_read_from_2(page, rec - 2))
}

/// `trx_undo_page_get_next_rec`
pub fn trx_undo_page_get_next_rec(page: &[u8], rec: usize, hdr_page_no: page_no_t, hdr_offset: usize) -> Option<usize> {
    let next = mach_read_from_2(page, rec);
    (next != page_end(page, hdr_page_no, hdr_offset)).then_some(next)
}

/// `trx_undo_get_first_rec`: the first record of a log, and its page
pub fn trx_undo_get_first_rec(
    mtr: &mut mtr_t,
    space: space_id_t,
    hdr_page_no: page_no_t,
    hdr_offset: usize,
    latch: u32,
) -> DbResult<Option<ptr_t>> {
    let mut p = trx_undo_page_get(mtr, space, hdr_page_no, latch)?;
    loop {
        let page = mtr.page(p.b);
        let start = page_start(page, hdr_page_no, hdr_offset);
        if start != page_end(page, hdr_page_no, hdr_offset) {
            return Ok(Some(p.at(start)));
        }
        match trx_undo_next_page(mtr, p, hdr_page_no, hdr_offset, latch)? {
            Some(next) => p = next,
            None => return Ok(None),
        }
    }
}

/// The page after `page` in a log; `None` too if another log follows on the header page.
fn trx_undo_next_page(
    mtr: &mut mtr_t,
    page: ptr_t,
    hdr_page_no: page_no_t,
    hdr_offset: usize,
    latch: u32,
) -> DbResult<Option<ptr_t>> {
    let p = mtr.page(page.b);
    if page_get_page_no(p) == hdr_page_no && mach_read_from_2(p, hdr_offset + TRX_UNDO_NEXT_LOG) != 0 {
        return Ok(None);
    }
    let next = flst_get_next_addr(p, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_NODE).page;
    if next == FIL_NULL {
        return Ok(None);
    }
    trx_undo_page_get(mtr, page_get_space_id(p), next, latch).map(Some)
}

/// `trx_undo_get_next_rec`: the record after `rec`, on the next page if need be
pub fn trx_undo_get_next_rec(
    mtr: &mut mtr_t,
    rec: ptr_t,
    hdr_page_no: page_no_t,
    hdr_offset: usize,
) -> DbResult<Option<ptr_t>> {
    if let Some(o) = trx_undo_page_get_next_rec(mtr.page(rec.b), rec.o, hdr_page_no, hdr_offset) {
        return Ok(Some(ptr_t::new(rec.b, o)));
    }
    let mut page = ptr_t::new(rec.b, 0);
    while let Some(next) = trx_undo_next_page(mtr, page, hdr_page_no, hdr_offset, RW_S_LATCH)? {
        let p = mtr.page(next.b);
        let start = page_start(p, hdr_page_no, hdr_offset);
        if start != page_end(p, hdr_page_no, hdr_offset) {
            return Ok(Some(next.at(start)));
        }
        page = next;
    }
    Ok(None)
}

/// `trx_undo_mem_init`: an undo log as it is on the disk
pub fn trx_undo_mem_init(mtr: &mut mtr_t, space: space_id_t, id: usize, page_no: page_no_t) -> DbResult<trx_undo_t> {
    let p = trx_undo_page_get(mtr, space, page_no, RW_S_LATCH)?;
    let page = mtr.page(p.b);
    let hdr_offset = mach_read_from_2(page, TRX_UNDO_SEG_HDR + TRX_UNDO_LAST_LOG);
    let log = &page[hdr_offset..];
    let flag = log[TRX_UNDO_FLAGS] as usize;
    let mut xid = Xid::default();
    if flag & TRX_UNDO_FLAG_XID != 0 {
        xid = Xid {
            format_id: mach_read_from_4(log, TRX_UNDO_XA_FORMAT) as i32,
            gtrid_length: mach_read_from_4(log, TRX_UNDO_XA_TRID_LEN) as usize,
            bqual_length: mach_read_from_4(log, TRX_UNDO_XA_BQUAL_LEN) as usize,
            data: log[TRX_UNDO_XA_XID..TRX_UNDO_XA_XID + XIDDATASIZE].to_vec(),
        };
    }
    let list = TRX_UNDO_SEG_HDR + TRX_UNDO_PAGE_LIST;
    let mut undo = trx_undo_t {
        id,
        typ: mach_read_from_2(page, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_TYPE),
        state: mach_read_from_2(page, TRX_UNDO_SEG_HDR + TRX_UNDO_STATE),
        del_marks: mach_read_from_2(log, TRX_UNDO_DEL_MARKS) != 0,
        trx_id: mach_read_from_8(log, TRX_UNDO_TRX_ID),
        flag,
        xid,
        space,
        hdr_page_no: page_no,
        hdr_offset,
        last_page_no: flst_get_last(page, list).page,
        size: flst_get_len(page, list),
        top: None,
    };
    if undo.state != TRX_UNDO_TO_FREE {
        let last = trx_undo_page_get(mtr, space, undo.last_page_no, RW_S_LATCH)?;
        let page = mtr.page(last.b);
        undo.top = page_last_rec(page, page_no, hdr_offset)
            .map(|rec| (undo.last_page_no, rec, trx_undo_rec_get_undo_no(&page[rec..])));
    }
    Ok(undo)
}

/// `trx_undo_header_add_space_for_xid`
fn add_space_for_xid(mtr: &mut mtr_t, page: ptr_t, offset: usize) {
    let new_free = offset + TRX_UNDO_LOG_XA_HDR_SIZE;
    mtr.write_2(page.at(TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_START), new_free);
    mtr.write_2(page.at(TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE), new_free);
    mtr.write_2(page.at(offset + TRX_UNDO_LOG_START), new_free);
}

/// `trx_undo_assign_undo`: an undo log for the transaction: one kept from another, or a new one
pub fn trx_undo_assign_undo(rseg: &trx_rseg_t, typ: usize, trx_id: trx_id_t) -> DbResult<trx_undo_t> {
    let mut mtr = mtr_t::start_for(rseg.is_temporary());
    let mut inner = rseg.inner.enter();
    let cached = if typ == TRX_UNDO_INSERT {
        inner.insert_undo_cached.pop_front()
    } else {
        inner.update_undo_cached.pop_front()
    };
    if let Some(mut undo) = cached {
        let page = header_ptr(&mut mtr, &undo)?;
        let (p, log) = mtr.page_mut(page.b);
        let offset = if typ == TRX_UNDO_INSERT {
            trx_undo_insert_header_reuse(p, trx_id, log)
        } else {
            trx_undo_header_create(p, trx_id, log)
        };
        add_space_for_xid(&mut mtr, page, offset);
        undo.state = TRX_UNDO_ACTIVE;
        undo.del_marks = false;
        undo.trx_id = trx_id;
        undo.flag = 0;
        undo.xid = Xid::default();
        undo.hdr_offset = offset;
        undo.last_page_no = undo.hdr_page_no;
        undo.top = None;
        return Ok(undo);
    }
    // `trx_undo_create`
    if inner.curr_size == rseg.max_size {
        return Err(dberr_t::DB_OUT_OF_FILE_SPACE);
    }
    let rsegf = trx_rsegf_get(&mut mtr, rseg)?;
    let page = mtr.page(rsegf.b);
    let slot = (0..trx_rseg_n_slots(page.len()))
        .find(|&i| trx_rsegf_get_nth_undo(page, i) == FIL_NULL)
        .ok_or(dberr_t::DB_TOO_MANY_CONCURRENT_TRXS)?;
    let space = fil_space_acquire(rseg.space_id)?;
    let n = fsp_reserve_free_extents(&mut mtr, rseg.space_id, 2, FSP_UNDO, 2)?;
    let at = TRX_UNDO_SEG_HDR + TRX_UNDO_FSEG_HEADER;
    let b = fseg_create_general(&mut mtr, rseg.space_id, None, at, true);
    fil_space_release_free_extents(&space, n);
    let b = b?;
    mtr.dbg_add_level(b, SYNC_TRX_UNDO_PAGE);
    let (p, log) = mtr.page_mut(b);
    trx_undo_page_init(p, typ, log);
    let page = ptr_t::new(b, 0);
    let seg = page.at(TRX_UNDO_SEG_HDR);
    mtr.write_2(
        page.at(TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE),
        TRX_UNDO_SEG_HDR + TRX_UNDO_SEG_HDR_SIZE,
    );
    mtr.write_2(seg.at(TRX_UNDO_LAST_LOG), 0);
    flst_init(&mut mtr, seg.at(TRX_UNDO_PAGE_LIST));
    let node = page.at(TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_NODE);
    flst_add_last(&mut mtr, seg.at(TRX_UNDO_PAGE_LIST), node)?;
    let page_no = mtr.id(b).page_no;
    trx_rsegf_set_nth_undo(&mut mtr, rsegf, slot, page_no);
    inner.curr_size += 1;
    let (p, log) = mtr.page_mut(b);
    let offset = trx_undo_header_create(p, trx_id, log);
    add_space_for_xid(&mut mtr, page, offset);
    Ok(trx_undo_t {
        id: slot,
        typ,
        state: TRX_UNDO_ACTIVE,
        del_marks: false,
        trx_id,
        flag: 0,
        xid: Xid::default(),
        space: rseg.space_id,
        hdr_page_no: page_no,
        hdr_offset: offset,
        last_page_no: page_no,
        size: 1,
        top: None,
    })
}

/// The header of the segment of an undo log, whose first page `page` is
fn undo_seg(mtr: &mtr_t, page: ptr_t) -> fseg_header_t {
    fseg_header_read(mtr.page(page.b), TRX_UNDO_SEG_HDR + TRX_UNDO_FSEG_HEADER)
}

/// `trx_undo_add_page`
pub fn trx_undo_add_page(mtr: &mut mtr_t, rseg: &trx_rseg_t, undo: &mut trx_undo_t) -> DbResult<block_t> {
    let mut inner = rseg.inner.enter();
    if inner.curr_size == rseg.max_size {
        return Err(dberr_t::DB_OUT_OF_FILE_SPACE);
    }
    let header = header_ptr(mtr, undo)?;
    let space = fil_space_acquire(undo.space)?;
    let n = fsp_reserve_free_extents(mtr, undo.space, 1, FSP_UNDO, 2)?;
    let hint = undo.top.map_or(undo.last_page_no, |t| t.0) + 1;
    let seg = undo_seg(mtr, header);
    let b = fseg_alloc_free_page_general(mtr, seg, hint, FSP_UP, true);
    fil_space_release_free_extents(&space, n);
    let b = b?;
    mtr.dbg_add_level(b, SYNC_TRX_UNDO_PAGE);
    let (p, log) = mtr.page_mut(b);
    trx_undo_page_init(p, undo.typ, log);
    let node = ptr_t::new(b, TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_NODE);
    flst_add_last(mtr, header.at(TRX_UNDO_SEG_HDR + TRX_UNDO_PAGE_LIST), node)?;
    undo.last_page_no = mtr.id(b).page_no;
    undo.size += 1;
    inner.curr_size += 1;
    Ok(b)
}

/// `trx_undo_free_page`: returns the last page of the log now.
fn trx_undo_free_page(
    mtr: &mut mtr_t,
    rseg: &trx_rseg_t,
    inner: &mut trx_rseg_inner,
    in_history: bool,
    hdr_page_no: page_no_t,
    page_no: page_no_t,
) -> DbResult<page_no_t> {
    let header = trx_undo_page_get(mtr, rseg.space_id, hdr_page_no, RW_X_LATCH)?;
    let page = trx_undo_page_get(mtr, rseg.space_id, page_no, RW_X_LATCH)?;
    let list = header.at(TRX_UNDO_SEG_HDR + TRX_UNDO_PAGE_LIST);
    flst_remove(mtr, list, page.at(TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_NODE))?;
    let seg = undo_seg(mtr, header);
    fseg_free_page(mtr, seg, page_no)?;
    inner.curr_size -= 1;
    if in_history {
        let h = trx_rsegf_get(mtr, rseg)?.at(TRX_RSEG_HISTORY_SIZE);
        let n = mtr.read_4(h);
        mtr.write_4(h, n - 1);
    }
    Ok(flst_get_last(mtr.page(list.b), list.o).page)
}

pub fn trx_undo_free_last_page(
    mtr: &mut mtr_t,
    rseg: &trx_rseg_t,
    inner: &mut trx_rseg_inner,
    undo: &mut trx_undo_t,
) -> DbResult<()> {
    undo.last_page_no = trx_undo_free_page(mtr, rseg, inner, false, undo.hdr_page_no, undo.last_page_no)?;
    undo.size -= 1;
    Ok(())
}

/// `trx_undo_truncate_end`: throws away the records from number `limit` on.
pub fn trx_undo_truncate_end(rseg: &trx_rseg_t, undo: &mut trx_undo_t, limit: undo_no_t) -> DbResult<()> {
    loop {
        let mut mtr = mtr_t::start_for(rseg.is_temporary());
        let mut inner = rseg.inner.enter();
        let p = trx_undo_page_get(&mut mtr, undo.space, undo.last_page_no, RW_X_LATCH)?;
        let page = mtr.page(p.b);
        // `trx_undo_page_truncate_offset`
        let mut rec = page_last_rec(page, undo.hdr_page_no, undo.hdr_offset);
        let mut cut = None;
        let mut whole = true;
        while let Some(r) = rec {
            if trx_undo_rec_get_undo_no(&page[r..]) < limit {
                whole = false;
                break;
            }
            cut = Some(r);
            rec = page_prev_rec(page, r, undo.hdr_page_no, undo.hdr_offset);
        }
        if whole && undo.last_page_no != undo.hdr_page_no {
            trx_undo_free_last_page(&mut mtr, rseg, &mut inner, undo)?;
            continue;
        }
        if let Some(cut) = cut {
            mtr.write_2(p.at(TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE), cut);
        }
        return Ok(());
    }
}

/// The record before `rec` in the log of a transaction: page, offset, number. For a rollback.
pub fn trx_undo_get_prev_rec(
    undo: &trx_undo_t,
    page_no: page_no_t,
    rec: usize,
) -> DbResult<Option<(page_no_t, usize, undo_no_t)>> {
    let mut mtr = mtr_t::start();
    let mut p = trx_undo_page_get(&mut mtr, undo.space, page_no, RW_S_LATCH)?;
    let mut prev = page_prev_rec(mtr.page(p.b), rec, undo.hdr_page_no, undo.hdr_offset);
    while prev.is_none() {
        let page_no = flst_get_prev_addr(mtr.page(p.b), TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_NODE).page;
        if page_no == FIL_NULL {
            return Ok(None);
        }
        p = trx_undo_page_get(&mut mtr, undo.space, page_no, RW_S_LATCH)?;
        prev = page_last_rec(mtr.page(p.b), undo.hdr_page_no, undo.hdr_offset);
    }
    let page = mtr.page(p.b);
    Ok(prev.map(|r| (page_get_page_no(page), r, trx_undo_rec_get_undo_no(&page[r..]))))
}

/// `trx_undo_truncate_start`: frees the pages of a log in the history whose records all have smaller numbers than
/// `limit`.
pub fn trx_undo_truncate_start(
    rseg: &trx_rseg_t,
    inner: &mut trx_rseg_inner,
    hdr_page_no: page_no_t,
    hdr_offset: usize,
    limit: undo_no_t,
) -> DbResult<()> {
    if limit == 0 {
        return Ok(());
    }
    loop {
        let mut mtr = mtr_t::start_for(rseg.is_temporary());
        let Some(rec) = trx_undo_get_first_rec(&mut mtr, rseg.space_id, hdr_page_no, hdr_offset, RW_X_LATCH)? else {
            return Ok(());
        };
        let page = mtr.page(rec.b);
        let last = page_last_rec(page, hdr_page_no, hdr_offset).ok_or(dberr_t::DB_CORRUPTION)?;
        if trx_undo_rec_get_undo_no(&page[last..]) >= limit {
            return Ok(());
        }
        let page_no = page_get_page_no(page);
        if page_no == hdr_page_no {
            let end = page_end(page, hdr_page_no, hdr_offset);
            mtr.write_2(ptr_t::new(rec.b, hdr_offset + TRX_UNDO_LOG_START), end);
        } else {
            trx_undo_free_page(&mut mtr, rseg, inner, true, hdr_page_no, page_no)?;
        }
    }
}

/// `trx_undo_set_state_at_finish`
pub fn trx_undo_set_state_at_finish(mtr: &mut mtr_t, undo: &mut trx_undo_t) -> DbResult<ptr_t> {
    let page = header_ptr(mtr, undo)?;
    let free = mtr.read_2(page.at(TRX_UNDO_PAGE_HDR + TRX_UNDO_PAGE_FREE));
    undo.state = if undo.size == 1 && free < trx_undo_page_reuse_limit() {
        TRX_UNDO_CACHED
    } else if undo.typ == TRX_UNDO_INSERT {
        TRX_UNDO_TO_FREE
    } else {
        TRX_UNDO_TO_PURGE
    };
    mtr.write_2(page.at(TRX_UNDO_SEG_HDR + TRX_UNDO_STATE), undo.state);
    Ok(page)
}

/// `trx_undo_set_state_at_prepare`; with `rollback` the log is active again.
pub fn trx_undo_set_state_at_prepare(
    mtr: &mut mtr_t,
    undo: &mut trx_undo_t,
    xid: &Xid,
    rollback: bool,
) -> DbResult<()> {
    let page = header_ptr(mtr, undo)?;
    if rollback {
        undo.state = TRX_UNDO_ACTIVE;
        mtr.write_2(page.at(TRX_UNDO_SEG_HDR + TRX_UNDO_STATE), TRX_UNDO_ACTIVE);
        return Ok(());
    }
    undo.state = TRX_UNDO_PREPARED;
    undo.flag |= TRX_UNDO_FLAG_XID;
    undo.xid = xid.clone();
    mtr.write_2(page.at(TRX_UNDO_SEG_HDR + TRX_UNDO_STATE), undo.state);
    let log = page.at(undo.hdr_offset);
    mtr.write_1(log.at(TRX_UNDO_FLAGS), undo.flag);
    mtr.write_4(log.at(TRX_UNDO_XA_FORMAT), xid.format_id as u32);
    mtr.write_4(log.at(TRX_UNDO_XA_TRID_LEN), xid.gtrid_length as u32);
    mtr.write_4(log.at(TRX_UNDO_XA_BQUAL_LEN), xid.bqual_length as u32);
    let mut data = xid.data.clone();
    data.resize(XIDDATASIZE, 0);
    mtr.write_bytes(log.at(TRX_UNDO_XA_XID), &data);
    Ok(())
}

/// `trx_undo_insert_cleanup`: the log of inserts of a transaction that has ended. Nobody needs it any more.
pub fn trx_undo_insert_cleanup(rseg: &trx_rseg_t, undo: trx_undo_t) -> DbResult<()> {
    if undo.state == TRX_UNDO_CACHED {
        rseg.inner.enter().insert_undo_cached.push_front(undo);
        return Ok(());
    }
    trx_undo_seg_free(rseg, &undo)
}

/// `trx_undo_seg_free`
fn trx_undo_seg_free(rseg: &trx_rseg_t, undo: &trx_undo_t) -> DbResult<()> {
    loop {
        let mut mtr = mtr_t::start_for(rseg.is_temporary());
        let mut inner = rseg.inner.enter();
        let page = header_ptr(&mut mtr, undo)?;
        let seg = undo_seg(&mtr, page);
        if fseg_free_step(&mut mtr, seg)? {
            let rsegf = trx_rsegf_get(&mut mtr, rseg)?;
            trx_rsegf_set_nth_undo(&mut mtr, rsegf, undo.id, FIL_NULL);
            inner.curr_size -= undo.size;
            return Ok(());
        }
    }
}

/// `trx_undo_free_trx_with_…`, for a log that a crash left to be freed
pub fn trx_undo_free_at_startup(rseg: &trx_rseg_t, undo: &trx_undo_t) -> DbResult<()> {
    trx_undo_seg_free(rseg, undo)
}
