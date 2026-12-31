// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/include/trx0undo.h, storage/innobase/include/trx0undo.ic.
//! Layout of undo log pages, and what a roll pointer consists of.

use crate::fil0types::*;
use crate::fsp0fsp::FSEG_PAGE_DATA;
use crate::fut0lst::*;
use crate::mach0data::*;
use crate::mtr0log::*;
use crate::mtr0types::*;
use crate::page0page::FSEG_HEADER_SIZE;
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
