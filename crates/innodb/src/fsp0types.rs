// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/include/fsp0types.h, storage/innobase/include/page0size.h,
// storage/innobase/include/fsp0fsp.ic.
//! Flags of a tablespace, page sizes, and the pages with a fixed place.

use crate::univ::*;

pub const FSP_UP: u8 = 111;
pub const FSP_DOWN: u8 = 112;
pub const FSP_NO_DIR: u8 = 113;

pub const FSEG_HDR_SPACE: usize = 0;
pub const FSEG_HDR_PAGE_NO: usize = 4;
pub const FSEG_HDR_OFFSET: usize = 8;

pub const FSP_XDES_OFFSET: page_no_t = 0;
pub const FSP_IBUF_BITMAP_OFFSET: page_no_t = 1;
pub const FSP_FIRST_INODE_PAGE_NO: page_no_t = 2;
/// The rest are pages of the system tablespace,
pub const FSP_IBUF_HEADER_PAGE_NO: page_no_t = 3;
pub const FSP_IBUF_TREE_ROOT_PAGE_NO: page_no_t = 4;
pub const FSP_TRX_SYS_PAGE_NO: page_no_t = 5;
pub const FSP_FIRST_RSEG_PAGE_NO: page_no_t = 6;
pub const FSP_DICT_HDR_PAGE_NO: page_no_t = 7;
/// and this one of undo tablespaces.
pub const FSP_RSEG_ARRAY_PAGE_NO: page_no_t = 3;

pub const FSP_MAX_ROLLBACK_SEGMENTS: usize = 128;
pub const FSP_MAX_UNDO_TABLESPACES: usize = 127;
pub const FSP_IMPLICIT_UNDO_TABLESPACES: usize = 2;

const FSP_FLAGS_POS_ZIP_SSIZE: u32 = 1;
const FSP_FLAGS_POS_PAGE_SSIZE: u32 = 6;
pub const FSP_FLAGS_MASK_POST_ANTELOPE: u32 = 1;
pub const FSP_FLAGS_MASK_ZIP_SSIZE: u32 = 15 << FSP_FLAGS_POS_ZIP_SSIZE;
pub const FSP_FLAGS_MASK_ATOMIC_BLOBS: u32 = 1 << 5;
pub const FSP_FLAGS_MASK_PAGE_SSIZE: u32 = 15 << FSP_FLAGS_POS_PAGE_SSIZE;
pub const FSP_FLAGS_MASK_DATA_DIR: u32 = 1 << 10;
pub const FSP_FLAGS_MASK_SHARED: u32 = 1 << 11;
pub const FSP_FLAGS_MASK_TEMPORARY: u32 = 1 << 12;
pub const FSP_FLAGS_MASK_ENCRYPTION: u32 = 1 << 13;
pub const FSP_FLAGS_MASK_SDI: u32 = 1 << 14;
pub const FSP_FLAGS_WIDTH: u32 = 15;

pub fn FSP_FLAGS_GET_ZIP_SSIZE(flags: u32) -> u32 {
    (flags & FSP_FLAGS_MASK_ZIP_SSIZE) >> FSP_FLAGS_POS_ZIP_SSIZE
}

pub fn FSP_FLAGS_GET_PAGE_SSIZE(flags: u32) -> u32 {
    (flags & FSP_FLAGS_MASK_PAGE_SSIZE) >> FSP_FLAGS_POS_PAGE_SSIZE
}

pub fn FSP_FLAGS_HAS_SDI(flags: u32) -> bool {
    flags & FSP_FLAGS_MASK_SDI != 0
}

pub fn fsp_is_shared_tablespace(flags: u32) -> bool {
    flags & FSP_FLAGS_MASK_SHARED != 0
}

/// `dict_sys_t::s_temp_space_id`
pub const SRV_TMP_SPACE_ID: space_id_t = 0xFFFF_FFFD;
/// `dict_sys_t::s_dict_space_id`: `mysql.ibd`
pub const DICT_SPACE_ID: space_id_t = 0xFFFF_FFFE;
/// `dict_sys_t::s_log_space_id`
pub const DICT_LOG_SPACE_ID: space_id_t = 0xFFFF_FFF0;
/// Undo tablespaces take their numbers downwards from here: `dict_sys_t::s_min_undo_space_id`
pub const DICT_MIN_UNDO_SPACE_ID: space_id_t = DICT_LOG_SPACE_ID - FSP_MAX_UNDO_TABLESPACES as u32 * 400000;

pub fn fsp_is_system_temporary(space: space_id_t) -> bool {
    space == SRV_TMP_SPACE_ID
}

pub fn fsp_is_undo_tablespace(space: space_id_t) -> bool {
    space == TRX_SYS_SPACE || (DICT_MIN_UNDO_SPACE_ID..DICT_LOG_SPACE_ID).contains(&space)
}

/// `fsp_is_file_per_table`: a tablespace for one table
pub fn fsp_is_file_per_table(space: space_id_t, flags: u32) -> bool {
    !fsp_is_shared_tablespace(flags)
        && space != DICT_SPACE_ID
        && !fsp_is_system_temporary(space)
        && !fsp_is_undo_tablespace(space)
}

fn page_size_to_ssize(page_size: usize) -> u32 {
    page_size
        .next_power_of_two()
        .trailing_zeros()
        .max(UNIV_ZIP_SIZE_SHIFT_MIN)
        - UNIV_ZIP_SIZE_SHIFT_MIN
        + 1
}

pub fn fsp_flags_init(
    page_size: page_size_t,
    atomic_blobs: bool,
    has_data_dir: bool,
    is_shared: bool,
    is_temporary: bool,
    is_encrypted: bool,
) -> u32 {
    let mut flags = 0;
    if page_size.logical != UNIV_PAGE_SIZE_ORIG {
        flags |= page_size_to_ssize(page_size.logical) << FSP_FLAGS_POS_PAGE_SSIZE;
    }
    if page_size.is_compressed {
        flags |= page_size_to_ssize(page_size.physical) << FSP_FLAGS_POS_ZIP_SSIZE;
    }
    let mut set = |on: bool, mask| {
        if on {
            flags |= mask;
        }
    };
    set(atomic_blobs, FSP_FLAGS_MASK_POST_ANTELOPE | FSP_FLAGS_MASK_ATOMIC_BLOBS);
    set(has_data_dir, FSP_FLAGS_MASK_DATA_DIR);
    set(is_shared, FSP_FLAGS_MASK_SHARED);
    set(is_temporary, FSP_FLAGS_MASK_TEMPORARY);
    set(is_encrypted, FSP_FLAGS_MASK_ENCRYPTION);
    flags
}

/// The largest page size counts as the limit here: whether the size is the instance's own is for the caller to ask.
pub fn fsp_flags_is_valid(flags: u32) -> bool {
    let has = |mask| flags & mask != 0;
    let page_ssize = FSP_FLAGS_GET_PAGE_SSIZE(flags);
    flags == 0
        || has(FSP_FLAGS_MASK_POST_ANTELOPE) == has(FSP_FLAGS_MASK_ATOMIC_BLOBS)
            && flags >> FSP_FLAGS_WIDTH == 0
            && FSP_FLAGS_GET_ZIP_SSIZE(flags) <= UNIV_ZIP_SIZE_SHIFT_MAX - UNIV_ZIP_SIZE_SHIFT_MIN + 1
            && (page_ssize == 0 || (UNIV_PAGE_SSIZE_MIN..=UNIV_PAGE_SSIZE_MAX).contains(&page_ssize))
            && !(has(FSP_FLAGS_MASK_DATA_DIR) && (has(FSP_FLAGS_MASK_SHARED) || has(FSP_FLAGS_MASK_TEMPORARY)))
            && !(has(FSP_FLAGS_MASK_ENCRYPTION) && has(FSP_FLAGS_MASK_TEMPORARY))
}

/// Size of a page in the file and in memory: they differ in tablespaces of `ROW_FORMAT=COMPRESSED` tables.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct page_size_t {
    pub physical: usize,
    pub logical: usize,
    pub is_compressed: bool,
}

impl page_size_t {
    pub fn from_flags(flags: u32) -> Self {
        let size = |ssize: u32| (UNIV_ZIP_SIZE_MIN >> 1) << ssize;
        let ssize = FSP_FLAGS_GET_PAGE_SSIZE(flags);
        let logical = size(if ssize == 0 { UNIV_PAGE_SSIZE_ORIG } else { ssize });
        let zip = FSP_FLAGS_GET_ZIP_SSIZE(flags);
        if zip == 0 {
            page_size_t {
                physical: logical,
                logical,
                is_compressed: false,
            }
        } else {
            page_size_t {
                physical: size(zip),
                logical,
                is_compressed: true,
            }
        }
    }

    pub fn uncompressed(size: usize) -> Self {
        page_size_t {
            physical: size,
            logical: size,
            is_compressed: false,
        }
    }
}

/// Pages of an extent: `FSP_EXTENT_SIZE`
pub const fn fsp_extent_size(page_size: usize) -> page_no_t {
    let bytes = match page_size {
        0..=16384 => 1048576,
        16385..=32768 => 2097152,
        _ => 4194304,
    };
    (bytes / page_size) as page_no_t
}
