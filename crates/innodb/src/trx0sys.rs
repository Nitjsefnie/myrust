// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/include/trx0sys.h, storage/innobase/include/trx0rseg.h,
// storage/innobase/include/dict0boot.h.
//! Layout of the transaction system page, of rollback segments and of the page with their addresses that begins an undo
//! tablespace.

use crate::fil0types::*;
use crate::fsp0fsp::*;
use crate::fsp0types::*;
use crate::fut0lst::*;
use crate::mach0data::*;
use crate::page0page::FSEG_HEADER_SIZE;
use crate::univ::*;

pub const TRX_SYS_PAGE_NO: page_no_t = FSP_TRX_SYS_PAGE_NO;
pub const TRX_SYS: usize = FSEG_PAGE_DATA;
/// A transaction number no smaller than any given out before the server stopped, less `TRX_SYS_TRX_ID_WRITE_MARGIN`
pub const TRX_SYS_TRX_ID_STORE: usize = 0;
pub const TRX_SYS_TRX_ID_WRITE_MARGIN: trx_id_t = 256;
pub const TRX_SYS_FSEG_HEADER: usize = 8;
pub const TRX_SYS_RSEGS: usize = 8 + FSEG_HEADER_SIZE;
pub const TRX_SYS_RSEG_SPACE: usize = 0;
pub const TRX_SYS_RSEG_PAGE_NO: usize = 4;
pub const TRX_SYS_RSEG_SLOT_SIZE: usize = 8;
pub const TRX_SYS_N_RSEGS: usize = 128;

pub const TRX_SYS_MYSQL_LOG_NAME_LEN: usize = 512;
pub const TRX_SYS_MYSQL_LOG_MAGIC_N: u32 = 873422344;
pub const TRX_SYS_MYSQL_LOG_MAGIC_N_FLD: usize = 0;
pub const TRX_SYS_MYSQL_LOG_OFFSET_HIGH: usize = 4;
pub const TRX_SYS_MYSQL_LOG_OFFSET_LOW: usize = 8;
pub const TRX_SYS_MYSQL_LOG_NAME: usize = 12;
/// Counted from the end of the page
pub const TRX_SYS_MYSQL_LOG_INFO: usize = 1000;
pub const TRX_SYS_TRX_NUM_GTID: usize = TRX_SYS_MYSQL_LOG_INFO - TRX_SYS_MYSQL_LOG_NAME - TRX_SYS_MYSQL_LOG_NAME_LEN;
pub const TRX_SYS_DOUBLEWRITE: usize = 200;
pub const TRX_SYS_DOUBLEWRITE_FSEG: usize = 0;
pub const TRX_SYS_DOUBLEWRITE_MAGIC: usize = FSEG_HEADER_SIZE;
pub const TRX_SYS_DOUBLEWRITE_BLOCK1: usize = 4 + FSEG_HEADER_SIZE;
pub const TRX_SYS_DOUBLEWRITE_BLOCK2: usize = 8 + FSEG_HEADER_SIZE;
pub const TRX_SYS_DOUBLEWRITE_REPEAT: usize = 12;
pub const TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED: usize = 24 + FSEG_HEADER_SIZE;
pub const TRX_SYS_DOUBLEWRITE_MAGIC_N: u32 = 536853855;
pub const TRX_SYS_DOUBLEWRITE_SPACE_ID_STORED_N: u32 = 1783657386;

pub fn trx_sys_read_trx_id_store(page: &[u8]) -> trx_id_t {
    mach_read_from_8(page, TRX_SYS + TRX_SYS_TRX_ID_STORE)
}

/// Space and page of the rollback segment in slot `i`, `None` if the slot is empty
pub fn trx_sysf_rseg_get(page: &[u8], i: usize) -> Option<page_id_t> {
    let o = TRX_SYS + TRX_SYS_RSEGS + i * TRX_SYS_RSEG_SLOT_SIZE;
    let page_no = mach_read_from_4(page, o + TRX_SYS_RSEG_PAGE_NO);
    (page_no != FIL_NULL).then(|| page_id_t::new(mach_read_from_4(page, o + TRX_SYS_RSEG_SPACE), page_no))
}

/// Whether the page has the old doublewrite buffer
pub fn trx_sys_has_doublewrite(page: &[u8]) -> bool {
    mach_read_from_4(page, page.len() - TRX_SYS_DOUBLEWRITE + TRX_SYS_DOUBLEWRITE_MAGIC) == TRX_SYS_DOUBLEWRITE_MAGIC_N
}

pub const TRX_RSEG: usize = FSEG_PAGE_DATA;
pub const TRX_RSEG_MAX_SIZE: usize = 0;
pub const TRX_RSEG_HISTORY_SIZE: usize = 4;
pub const TRX_RSEG_HISTORY: usize = 8;
pub const TRX_RSEG_FSEG_HEADER: usize = 8 + FLST_BASE_NODE_SIZE;
pub const TRX_RSEG_UNDO_SLOTS: usize = 8 + FLST_BASE_NODE_SIZE + FSEG_HEADER_SIZE;
pub const TRX_RSEG_SLOT_SIZE: usize = 4;

pub const fn trx_rseg_n_slots(page_size: usize) -> usize {
    page_size / 16
}

/// First page of the undo segment in slot `n`, `FIL_NULL` if the slot is empty
pub fn trx_rsegf_get_nth_undo(page: &[u8], n: usize) -> page_no_t {
    mach_read_from_4(page, TRX_RSEG + TRX_RSEG_UNDO_SLOTS + n * TRX_RSEG_SLOT_SIZE)
}

/// Largest transaction number in the segment's history: `TRX_RSEG_MAX_TRX_NO`
pub fn trx_rseg_max_trx_no(page: &[u8]) -> trx_id_t {
    let o = TRX_RSEG + TRX_RSEG_UNDO_SLOTS + trx_rseg_n_slots(page.len()) * TRX_RSEG_SLOT_SIZE;
    mach_read_from_8(page, o)
}

pub const RSEG_ARRAY_HEADER: usize = FSEG_PAGE_DATA;
pub const RSEG_ARRAY_VERSION: u32 = 0x5253_4547 + 1;
pub const RSEG_ARRAY_VERSION_OFFSET: usize = 0;
pub const RSEG_ARRAY_SIZE_OFFSET: usize = 4;
pub const RSEG_ARRAY_FSEG_HEADER_OFFSET: usize = 8;
pub const RSEG_ARRAY_PAGES_OFFSET: usize = 8 + FSEG_HEADER_SIZE;
pub const RSEG_ARRAY_RESERVED_BYTES: usize = 200;
pub const RSEG_ARRAY_SLOT_SIZE: usize = 4;

/// Pages of an undo tablespace's rollback segments; `None` if this is no such page
pub fn trx_rseg_array_read(page: &[u8]) -> Option<Vec<page_no_t>> {
    if fil_page_get_type(page) != FIL_PAGE_TYPE_RSEG_ARRAY
        || mach_read_from_4(page, RSEG_ARRAY_HEADER + RSEG_ARRAY_VERSION_OFFSET) != RSEG_ARRAY_VERSION
    {
        return None;
    }
    let slot = |i| {
        mach_read_from_4(
            page,
            RSEG_ARRAY_HEADER + RSEG_ARRAY_PAGES_OFFSET + i * RSEG_ARRAY_SLOT_SIZE,
        )
    };
    Some(
        (0..FSP_MAX_ROLLBACK_SEGMENTS)
            .map(slot)
            .take_while(|&p| p != FIL_NULL)
            .collect(),
    )
}

/// Page 7 of the system tablespace: the next numbers to give out
pub mod dict_hdr {
    use super::*;
    pub const DICT_HDR: usize = FSEG_PAGE_DATA;
    pub const DICT_HDR_ROW_ID: usize = 0;
    pub const DICT_HDR_TABLE_ID: usize = 8;
    pub const DICT_HDR_INDEX_ID: usize = 16;
    pub const DICT_HDR_MAX_SPACE_ID: usize = 24;
    pub const DICT_HDR_MIX_ID_LOW: usize = 28;
    pub const DICT_HDR_FSEG_HEADER: usize = 56;
    /// `DB_ROW_ID` is written to the page once in so many numbers.
    pub const DICT_HDR_ROW_ID_WRITE_MARGIN: u64 = 256;
}
