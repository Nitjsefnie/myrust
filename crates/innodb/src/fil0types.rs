// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/include/fil0types.h, storage/innobase/include/fil0fil.h.
//! The header and trailer of every page.

use crate::mach0data::*;
use crate::univ::*;

pub const FIL_PAGE_SPACE_OR_CHKSUM: usize = 0;
pub const FIL_PAGE_OFFSET: usize = 4;
pub const FIL_PAGE_PREV: usize = 8;
/// On page 0 of a tablespace: the version of the server that made it.
pub const FIL_PAGE_SRV_VERSION: usize = 8;
pub const FIL_PAGE_NEXT: usize = 12;
pub const FIL_PAGE_SPACE_VERSION: usize = 12;
pub const FIL_PAGE_LSN: usize = 16;
pub const FIL_PAGE_TYPE: usize = 24;
pub const FIL_PAGE_FILE_FLUSH_LSN: usize = 26;
pub const FIL_PAGE_VERSION: usize = FIL_PAGE_FILE_FLUSH_LSN;
pub const FIL_PAGE_ALGORITHM_V1: usize = FIL_PAGE_VERSION + 1;
pub const FIL_PAGE_ORIGINAL_TYPE_V1: usize = FIL_PAGE_ALGORITHM_V1 + 1;
pub const FIL_PAGE_ORIGINAL_SIZE_V1: usize = FIL_PAGE_ORIGINAL_TYPE_V1 + 2;
pub const FIL_PAGE_COMPRESS_SIZE_V1: usize = FIL_PAGE_ORIGINAL_SIZE_V1 + 2;
pub const FIL_RTREE_SPLIT_SEQ_NUM: usize = FIL_PAGE_FILE_FLUSH_LSN;
pub const FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID: usize = 34;
pub const FIL_PAGE_SPACE_ID: usize = FIL_PAGE_ARCH_LOG_NO_OR_SPACE_ID;
pub const FIL_PAGE_DATA: usize = 38;
/// Counted from the end of the page: the old checksum, then the low half of the LSN.
pub const FIL_PAGE_END_LSN_OLD_CHKSUM: usize = 8;
pub const FIL_PAGE_DATA_END: usize = 8;

pub const FIL_ADDR_PAGE: usize = 0;
pub const FIL_ADDR_BYTE: usize = 4;
pub const FIL_ADDR_SIZE: usize = 6;

pub type page_type_t = u16;
pub const FIL_PAGE_INDEX: page_type_t = 17855;
pub const FIL_PAGE_RTREE: page_type_t = 17854;
pub const FIL_PAGE_SDI: page_type_t = 17853;
pub const FIL_PAGE_TYPE_ALLOCATED: page_type_t = 0;
pub const FIL_PAGE_TYPE_UNUSED: page_type_t = 1;
pub const FIL_PAGE_UNDO_LOG: page_type_t = 2;
pub const FIL_PAGE_INODE: page_type_t = 3;
pub const FIL_PAGE_IBUF_FREE_LIST: page_type_t = 4;
pub const FIL_PAGE_IBUF_BITMAP: page_type_t = 5;
pub const FIL_PAGE_TYPE_SYS: page_type_t = 6;
pub const FIL_PAGE_TYPE_TRX_SYS: page_type_t = 7;
pub const FIL_PAGE_TYPE_FSP_HDR: page_type_t = 8;
pub const FIL_PAGE_TYPE_XDES: page_type_t = 9;
pub const FIL_PAGE_TYPE_BLOB: page_type_t = 10;
pub const FIL_PAGE_TYPE_ZBLOB: page_type_t = 11;
pub const FIL_PAGE_TYPE_ZBLOB2: page_type_t = 12;
pub const FIL_PAGE_TYPE_UNKNOWN: page_type_t = 13;
pub const FIL_PAGE_COMPRESSED: page_type_t = 14;
pub const FIL_PAGE_ENCRYPTED: page_type_t = 15;
pub const FIL_PAGE_COMPRESSED_AND_ENCRYPTED: page_type_t = 16;
pub const FIL_PAGE_ENCRYPTED_RTREE: page_type_t = 17;
pub const FIL_PAGE_SDI_BLOB: page_type_t = 18;
pub const FIL_PAGE_SDI_ZBLOB: page_type_t = 19;
pub const FIL_PAGE_TYPE_LEGACY_DBLWR: page_type_t = 20;
pub const FIL_PAGE_TYPE_RSEG_ARRAY: page_type_t = 21;
pub const FIL_PAGE_TYPE_LOB_INDEX: page_type_t = 22;
pub const FIL_PAGE_TYPE_LOB_DATA: page_type_t = 23;
pub const FIL_PAGE_TYPE_LOB_FIRST: page_type_t = 24;
pub const FIL_PAGE_TYPE_ZLOB_FIRST: page_type_t = 25;
pub const FIL_PAGE_TYPE_ZLOB_DATA: page_type_t = 26;
pub const FIL_PAGE_TYPE_ZLOB_INDEX: page_type_t = 27;
pub const FIL_PAGE_TYPE_ZLOB_FRAG: page_type_t = 28;
pub const FIL_PAGE_TYPE_ZLOB_FRAG_ENTRY: page_type_t = 29;
pub const FIL_PAGE_TYPE_LAST: page_type_t = FIL_PAGE_TYPE_ZLOB_FRAG_ENTRY;

/// Address of a list node: a page number and a byte offset in that page.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct fil_addr_t {
    pub page: page_no_t,
    pub boffset: usize,
}

pub const FIL_ADDR_NULL: fil_addr_t = fil_addr_t {
    page: FIL_NULL,
    boffset: 0,
};

impl fil_addr_t {
    pub fn is_null(self) -> bool {
        self.page == FIL_NULL && self.boffset == 0
    }
}

#[inline]
pub fn fil_page_get_type(page: &[u8]) -> page_type_t {
    mach_read_from_2(page, FIL_PAGE_TYPE) as page_type_t
}

#[inline]
pub fn fil_page_set_type(page: &mut [u8], t: page_type_t) {
    mach_write_to_2(page, FIL_PAGE_TYPE, t as usize);
}

pub fn fil_page_type_is_index(t: page_type_t) -> bool {
    matches!(t, FIL_PAGE_INDEX | FIL_PAGE_SDI | FIL_PAGE_RTREE)
}

pub fn fil_page_index_page_check(page: &[u8]) -> bool {
    fil_page_type_is_index(fil_page_get_type(page))
}

pub fn page_get_page_no(page: &[u8]) -> page_no_t {
    mach_read_from_4(page, FIL_PAGE_OFFSET)
}

pub fn page_get_space_id(page: &[u8]) -> space_id_t {
    mach_read_from_4(page, FIL_PAGE_SPACE_ID)
}

pub fn page_get_page_id(page: &[u8]) -> page_id_t {
    page_id_t::new(page_get_space_id(page), page_get_page_no(page))
}
