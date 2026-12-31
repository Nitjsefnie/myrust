// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/include/mtr0types.h.
//! Types of redo records, and how a mini-transaction logs.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum mtr_log_t {
    MTR_LOG_ALL,
    /// Nothing is logged and no page becomes dirty.
    MTR_LOG_NONE,
    /// Pages become dirty, but nothing is logged: temporary tables.
    MTR_LOG_NO_REDO,
    /// Records of inserts without index and position, inside `MLOG_LIST_END_COPY_CREATED`
    MTR_LOG_SHORT_INSERTS,
}
pub use mtr_log_t::*;

/// The only record of its mini-transaction
pub const MLOG_SINGLE_REC_FLAG: u8 = 128;

pub type mlog_id_t = u8;
pub const MLOG_1BYTE: mlog_id_t = 1;
pub const MLOG_2BYTES: mlog_id_t = 2;
pub const MLOG_4BYTES: mlog_id_t = 4;
pub const MLOG_8BYTES: mlog_id_t = 8;
pub const MLOG_REC_SEC_DELETE_MARK: mlog_id_t = 11;
pub const MLOG_PAGE_CREATE: mlog_id_t = 19;
pub const MLOG_UNDO_INSERT: mlog_id_t = 20;
pub const MLOG_UNDO_ERASE_END: mlog_id_t = 21;
pub const MLOG_UNDO_INIT: mlog_id_t = 22;
pub const MLOG_UNDO_HDR_REUSE: mlog_id_t = 24;
pub const MLOG_UNDO_HDR_CREATE: mlog_id_t = 25;
pub const MLOG_REC_MIN_MARK: mlog_id_t = 26;
pub const MLOG_IBUF_BITMAP_INIT: mlog_id_t = 27;
pub const MLOG_INIT_FILE_PAGE: mlog_id_t = 29;
pub const MLOG_WRITE_STRING: mlog_id_t = 30;
/// Ends a mini-transaction of several records.
pub const MLOG_MULTI_REC_END: mlog_id_t = 31;
pub const MLOG_DUMMY_RECORD: mlog_id_t = 32;
pub const MLOG_FILE_CREATE: mlog_id_t = 33;
pub const MLOG_FILE_RENAME: mlog_id_t = 34;
pub const MLOG_FILE_DELETE: mlog_id_t = 35;
pub const MLOG_COMP_REC_MIN_MARK: mlog_id_t = 36;
pub const MLOG_COMP_PAGE_CREATE: mlog_id_t = 37;
pub const MLOG_ZIP_WRITE_NODE_PTR: mlog_id_t = 48;
pub const MLOG_ZIP_WRITE_BLOB_PTR: mlog_id_t = 49;
pub const MLOG_ZIP_WRITE_HEADER: mlog_id_t = 50;
pub const MLOG_ZIP_PAGE_COMPRESS: mlog_id_t = 51;
pub const MLOG_PAGE_CREATE_RTREE: mlog_id_t = 57;
pub const MLOG_COMP_PAGE_CREATE_RTREE: mlog_id_t = 58;
pub const MLOG_INIT_FILE_PAGE2: mlog_id_t = 59;
pub const MLOG_INDEX_LOAD: mlog_id_t = 61;
pub const MLOG_TABLE_DYNAMIC_META: mlog_id_t = 62;
pub const MLOG_PAGE_CREATE_SDI: mlog_id_t = 63;
pub const MLOG_COMP_PAGE_CREATE_SDI: mlog_id_t = 64;
pub const MLOG_FILE_EXTEND: mlog_id_t = 65;
pub const MLOG_TEST: mlog_id_t = 66;
pub const MLOG_REC_INSERT: mlog_id_t = 67;
pub const MLOG_REC_CLUST_DELETE_MARK: mlog_id_t = 68;
pub const MLOG_REC_DELETE: mlog_id_t = 69;
pub const MLOG_REC_UPDATE_IN_PLACE: mlog_id_t = 70;
pub const MLOG_LIST_END_COPY_CREATED: mlog_id_t = 71;
pub const MLOG_PAGE_REORGANIZE: mlog_id_t = 72;
pub const MLOG_ZIP_PAGE_REORGANIZE: mlog_id_t = 73;
pub const MLOG_ZIP_PAGE_COMPRESS_NO_DATA: mlog_id_t = 74;
pub const MLOG_LIST_END_DELETE: mlog_id_t = 75;
pub const MLOG_LIST_START_DELETE: mlog_id_t = 76;
