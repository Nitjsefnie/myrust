// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/fsp/fsp0fsp.cc, storage/innobase/include/fsp0fsp.h,
// storage/innobase/include/fsp0fsp.ic.
//! Space in a tablespace: the header on page 0, extent descriptors, segments. Here is the layout and how it is read.

use crate::db0err::*;
use crate::fil0fil::PageSource;
use crate::fil0types::*;
use crate::fsp0types::*;
use crate::fut0lst::*;
use crate::mach0data::*;
use crate::mtr0log::*;
use crate::mtr0types::*;
use crate::univ::*;

pub const FSP_HEADER_OFFSET: usize = FIL_PAGE_DATA;
pub const FSP_SPACE_ID: usize = 0;
pub const FSP_NOT_USED: usize = 4;
pub const FSP_SIZE: usize = 8;
/// Pages from here on have never been given out; their descriptors may not be made yet.
pub const FSP_FREE_LIMIT: usize = 12;
pub const FSP_SPACE_FLAGS: usize = 16;
pub const FSP_FRAG_N_USED: usize = 20;
pub const FSP_FREE: usize = 24;
pub const FSP_FREE_FRAG: usize = 24 + FLST_BASE_NODE_SIZE;
pub const FSP_FULL_FRAG: usize = 24 + 2 * FLST_BASE_NODE_SIZE;
pub const FSP_SEG_ID: usize = 24 + 3 * FLST_BASE_NODE_SIZE;
pub const FSP_SEG_INODES_FULL: usize = 32 + 3 * FLST_BASE_NODE_SIZE;
pub const FSP_SEG_INODES_FREE: usize = 32 + 4 * FLST_BASE_NODE_SIZE;
pub const FSP_HEADER_SIZE: usize = 32 + 5 * FLST_BASE_NODE_SIZE;
pub const FSP_FREE_ADD: u32 = 4;

pub const FSEG_PAGE_DATA: usize = FIL_PAGE_DATA;
pub const FSEG_INODE_PAGE_NODE: usize = FSEG_PAGE_DATA;
pub const FSEG_ARR_OFFSET: usize = FSEG_PAGE_DATA + FLST_NODE_SIZE;
pub const FSEG_ID: usize = 0;
pub const FSEG_NOT_FULL_N_USED: usize = 8;
pub const FSEG_FREE: usize = 12;
pub const FSEG_NOT_FULL: usize = 12 + FLST_BASE_NODE_SIZE;
pub const FSEG_FULL: usize = 12 + 2 * FLST_BASE_NODE_SIZE;
pub const FSEG_MAGIC_N: usize = 12 + 3 * FLST_BASE_NODE_SIZE;
pub const FSEG_FRAG_ARR: usize = 16 + 3 * FLST_BASE_NODE_SIZE;
pub const FSEG_FRAG_SLOT_SIZE: usize = 4;
pub const FSEG_MAGIC_N_VALUE: u32 = 97937874;
pub const FSEG_FREE_LIST_LIMIT: u32 = 40;
pub const FSEG_FREE_LIST_MAX_LEN: u32 = 4;
pub const FSEG_RESERVE_PCT_DFLT: f64 = 12.50;

pub const XDES_ID: usize = 0;
pub const XDES_FLST_NODE: usize = 8;
pub const XDES_STATE: usize = FLST_NODE_SIZE + 8;
pub const XDES_BITMAP: usize = FLST_NODE_SIZE + 12;
pub const XDES_BITS_PER_PAGE: usize = 2;
pub const XDES_FREE_BIT: usize = 0;
pub const XDES_CLEAN_BIT: usize = 1;
pub const XDES_ARR_OFFSET: usize = FSP_HEADER_OFFSET + FSP_HEADER_SIZE;
pub const XDES_FRAG_N_USED: u32 = 2;

pub const XDES_NOT_INITED: u32 = 0;
pub const XDES_FREE: u32 = 1;
pub const XDES_FREE_FRAG: u32 = 2;
pub const XDES_FULL_FRAG: u32 = 3;
pub const XDES_FSEG: u32 = 4;
/// An extent of a segment that has lent pages to others as fragments
pub const XDES_FSEG_FRAG: u32 = 5;

/// `Encryption::INFO_MAX_SIZE`: room for the tablespace key after the descriptors of page 0
pub const ENCRYPTION_INFO_MAX_SIZE: usize = 3 + 4 + 2 * 32 + 36 + 4 + 4;

pub const fn fseg_frag_arr_n_slots(page_size: usize) -> usize {
    fsp_extent_size(page_size) as usize / 2
}

pub const fn fseg_inode_size(page_size: usize) -> usize {
    FSEG_FRAG_ARR + fseg_frag_arr_n_slots(page_size) * FSEG_FRAG_SLOT_SIZE
}

/// `FSP_SEG_INODES_PER_PAGE`
pub const fn fsp_seg_inodes_per_page(page_size: usize) -> usize {
    (page_size - FSEG_ARR_OFFSET - 10) / fseg_inode_size(page_size)
}

pub const fn xdes_size(page_size: usize) -> usize {
    XDES_BITMAP + UT_BITS_IN_BYTES(fsp_extent_size(page_size) as usize * XDES_BITS_PER_PAGE)
}

pub fn fsp_header_get_field(page: &[u8], field: usize) -> u32 {
    mach_read_from_4(page, FSP_HEADER_OFFSET + field)
}

pub fn fsp_header_get_flags(page: &[u8]) -> u32 {
    fsp_header_get_field(page, FSP_SPACE_FLAGS)
}

pub fn fsp_header_get_space_id(page: &[u8]) -> space_id_t {
    fsp_header_get_field(page, FSP_SPACE_ID)
}

pub fn fsp_header_get_encryption_offset(page_size: page_size_t) -> usize {
    let n = page_size.physical / fsp_extent_size(page_size.logical) as usize;
    XDES_ARR_OFFSET + xdes_size(page_size.logical) * n
}

/// Where page 0 has the version and the root page of the index of serialized dictionary information.
pub fn fsp_header_get_sdi_offset(page_size: page_size_t) -> usize {
    fsp_header_get_encryption_offset(page_size) + ENCRYPTION_INFO_MAX_SIZE
}

/// Root page of the SDI index, if the tablespace has one: `fsp_sdi_get_root_page_num`
pub fn fsp_sdi_get_root_page_num(page0: &[u8]) -> Option<page_no_t> {
    let flags = fsp_header_get_flags(page0);
    FSP_FLAGS_HAS_SDI(flags)
        .then(|| mach_read_from_4(page0, fsp_header_get_sdi_offset(page_size_t::from_flags(flags)) + 4))
}

/// Page with the descriptor of `offset`, and the descriptor's offset in it
pub fn xdes_calc_descriptor(page_size: page_size_t, offset: page_no_t) -> (page_no_t, usize) {
    let per_page = page_size.physical as page_no_t;
    let n = offset % per_page / fsp_extent_size(page_size.logical);
    (
        offset - offset % per_page,
        XDES_ARR_OFFSET + xdes_size(page_size.logical) * n as usize,
    )
}

pub fn xdes_get_bit(page: &[u8], descr: usize, bit: usize, offset: page_no_t) -> bool {
    let index = bit + XDES_BITS_PER_PAGE * offset as usize;
    page[descr + XDES_BITMAP + index / 8] >> (index % 8) & 1 != 0
}

pub fn xdes_get_state(page: &[u8], descr: usize) -> u32 {
    mach_read_from_4(page, descr + XDES_STATE)
}

/// Whether nothing uses the page
pub fn fseg_page_is_free<S: PageSource>(src: &S, space: space_id_t, page: page_no_t) -> DbResult<bool> {
    let (limit, flags) = src.with_page(page_id_t::new(space, 0), |p| {
        (
            fsp_header_get_field(p, FSP_FREE_LIMIT).min(fsp_header_get_field(p, FSP_SIZE)),
            fsp_header_get_flags(p),
        )
    })?;
    if page >= limit {
        return Ok(true);
    }
    let page_size = page_size_t::from_flags(flags);
    let (descr_page, descr) = xdes_calc_descriptor(page_size, page);
    let n = page % fsp_extent_size(page_size.logical);
    src.with_page(page_id_t::new(space, descr_page), |p| {
        xdes_get_bit(p, descr, XDES_FREE_BIT, n)
    })
}

/// A segment's header, which points at its inode
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct fseg_header_t {
    pub space: space_id_t,
    pub page_no: page_no_t,
    pub offset: usize,
}

pub fn fseg_header_read(page: &[u8], o: usize) -> fseg_header_t {
    fseg_header_t {
        space: mach_read_from_4(page, o + FSEG_HDR_SPACE),
        page_no: mach_read_from_4(page, o + FSEG_HDR_PAGE_NO),
        offset: mach_read_from_2(page, o + FSEG_HDR_OFFSET),
    }
}

/// `fseg_n_reserved_pages`: pages reserved for the segment, and how many of them are used
pub fn fseg_n_reserved_pages<S: PageSource>(src: &S, header: fseg_header_t) -> DbResult<(u32, u32)> {
    src.with_page(page_id_t::new(header.space, header.page_no), |p| {
        let inode = header.offset;
        if mach_read_from_4(p, inode + FSEG_MAGIC_N) != FSEG_MAGIC_N_VALUE {
            return Err(dberr_t::DB_CORRUPTION);
        }
        let extent = fsp_extent_size(p.len());
        let n_frags = (0..fseg_frag_arr_n_slots(p.len()))
            .filter(|i| mach_read_from_4(p, inode + FSEG_FRAG_ARR + i * FSEG_FRAG_SLOT_SIZE) != FIL_NULL)
            .count() as u32;
        let full = extent * flst_get_len(p, inode + FSEG_FULL);
        let others = extent * (flst_get_len(p, inode + FSEG_FREE) + flst_get_len(p, inode + FSEG_NOT_FULL));
        Ok((
            n_frags + full + others,
            n_frags + full + mach_read_from_4(p, inode + FSEG_NOT_FULL_N_USED),
        ))
    })?
}

/// `fsp_init_file_page`: a page that is given out anew. In the temporary tablespace it is not cleared.
pub fn fsp_init_file_page(page: &mut [u8], id: page_id_t, log: &mut mlog_t) {
    if !fsp_is_system_temporary(id.space) {
        page.fill(0);
    }
    mach_write_to_4(page, FIL_PAGE_OFFSET, id.page_no);
    mach_write_to_4(page, FIL_PAGE_SPACE_ID, id.space);
    mach_write_to_8(page, FIL_PAGE_LSN, 0);
    mlog_open(log, page, MLOG_INIT_FILE_PAGE2);
}

/// `fsp_header_init_fields`
pub fn fsp_header_init_fields(page: &mut [u8], space_id: space_id_t, flags: u32) {
    mach_write_to_4(page, FSP_HEADER_OFFSET + FSP_SPACE_ID, space_id);
    mach_write_to_4(page, FSP_HEADER_OFFSET + FSP_SPACE_FLAGS, flags);
}
