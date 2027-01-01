// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/fsp/fsp0fsp.cc, storage/innobase/include/fsp0fsp.h,
// storage/innobase/include/fsp0fsp.ic.
//! Space in a tablespace: the header on page 0, extent descriptors, segments, and giving out and taking back pages.
//!
//! A tablespace consists of extents. One descriptor page stands before every `page size` pages. A segment takes its
//! first pages one by one from extents shared by all, then whole extents. Who changes any of this has X on the latch
//! of the tablespace until its mini-transaction commits.

use std::sync::Arc;
use std::sync::atomic::Ordering::*;
use std::time::Duration;

use crate::db0err::*;
use crate::fil0fil::*;
use crate::fil0types::*;
use crate::fsp0sysspace::sys_space_get_increment;
use crate::fsp0types::*;
use crate::fut0lst::*;
use crate::ib_log;
use crate::ibuf0ibuf::*;
use crate::mach0data::*;
use crate::mtr0log::*;
use crate::mtr0mtr::*;
use crate::mtr0types::*;
use crate::sync0rw::*;
use crate::sync0types::*;
use crate::univ::*;
use errors::{ER_IB_MSG_415, ER_IB_MSG_416};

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
/// `innodb_segment_reserve_factor`: free pages of a segment, for inserts at the hinted place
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

/// A segment's header, which points at its inode. It never changes as long as the segment is there.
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

/// `fsp_init_file_page` of a page held in X
fn fsp_init_page(mtr: &mut mtr_t, b: block_t) {
    let id = mtr.id(b);
    let (page, log) = mtr.page_mut(b);
    fsp_init_file_page(page, id, log);
}

/// `fsp_get_space_header`
pub fn fsp_get_space_header(mtr: &mut mtr_t, space: &fil_space_t) -> DbResult<ptr_t> {
    let b = mtr.page_get_level(page_id_t::new(space.id, 0), RW_X_LATCH, SYNC_FSP_PAGE)?;
    Ok(ptr_t::new(b, FSP_HEADER_OFFSET))
}

fn fsp_header_size_update(mtr: &mut mtr_t, header: ptr_t, size: page_no_t) {
    mtr.write_4(header.at(FSP_SIZE), size);
}

fn list_len(mtr: &mtr_t, base: ptr_t) -> u32 {
    mtr.read_4(base.at(FLST_LEN))
}

fn list_first(mtr: &mtr_t, base: ptr_t) -> fil_addr_t {
    flst_get_first(mtr.page(base.b), base.o)
}

/// A descriptor. The number of its first page follows from where it is: `xdes_get_offset`.
type xdes_t = ptr_t;

fn extent_size() -> page_no_t {
    fsp_extent_size(srv_page_size())
}

fn xdes_get_offset(mtr: &mtr_t, descr: xdes_t) -> page_no_t {
    mtr.id(descr.b).page_no + ((descr.o - XDES_ARR_OFFSET) / xdes_size(srv_page_size())) as page_no_t * extent_size()
}

fn xdes_bit(mtr: &mtr_t, descr: xdes_t, bit: usize, offset: page_no_t) -> bool {
    xdes_get_bit(mtr.page(descr.b), descr.o, bit, offset)
}

fn xdes_set_bit(mtr: &mut mtr_t, descr: xdes_t, bit: usize, offset: page_no_t, val: bool) {
    let index = bit + XDES_BITS_PER_PAGE * offset as usize;
    let p = descr.at(XDES_BITMAP + index / 8);
    let mask = 1 << (index % 8);
    let old = mtr.read_1(p);
    mtr.write_1(p, if val { old | mask } else { old & !mask });
}

fn xdes_find_free(mtr: &mtr_t, descr: xdes_t, hint: page_no_t) -> Option<page_no_t> {
    (hint..extent_size())
        .chain(0..hint)
        .find(|&i| xdes_bit(mtr, descr, XDES_FREE_BIT, i))
}

fn xdes_get_n_used(mtr: &mtr_t, descr: xdes_t) -> page_no_t {
    (0..extent_size())
        .filter(|&i| !xdes_bit(mtr, descr, XDES_FREE_BIT, i))
        .count() as page_no_t
}

fn xdes_is_free(mtr: &mtr_t, descr: xdes_t) -> bool {
    xdes_get_n_used(mtr, descr) == 0
}

fn xdes_is_full(mtr: &mtr_t, descr: xdes_t) -> bool {
    xdes_find_free(mtr, descr, 0).is_none()
}

fn xdes_state(mtr: &mtr_t, descr: xdes_t) -> u32 {
    xdes_get_state(mtr.page(descr.b), descr.o)
}

fn xdes_set_state(mtr: &mut mtr_t, descr: xdes_t, state: u32) {
    mtr.write_4(descr.at(XDES_STATE), state);
}

fn xdes_set_segment_id(mtr: &mut mtr_t, descr: xdes_t, seg_id: u64, state: u32) {
    mtr.write_8(descr.at(XDES_ID), seg_id);
    xdes_set_state(mtr, descr, state);
}

fn xdes_in_segment(mtr: &mtr_t, descr: xdes_t, seg_id: u64) -> bool {
    matches!(xdes_state(mtr, descr), XDES_FSEG | XDES_FSEG_FRAG) && mtr.read_8(descr.at(XDES_ID)) == seg_id
}

fn xdes_init(mtr: &mut mtr_t, descr: xdes_t) {
    xdes_set_segment_id(mtr, descr, 0, XDES_FREE);
    flst_write_addr(mtr, descr.at(XDES_FLST_NODE + FLST_PREV), FIL_ADDR_NULL);
    flst_write_addr(mtr, descr.at(XDES_FLST_NODE + FLST_NEXT), FIL_ADDR_NULL);
    for i in (XDES_BITMAP..xdes_size(srv_page_size())).step_by(4) {
        mtr.write_4(descr.at(i), 0xFFFF_FFFF);
    }
}

/// `xdes_get_descriptor_with_space_hdr`: `None` if the page is beyond the part of the tablespace in use.
fn xdes_get_descriptor(mtr: &mut mtr_t, header: ptr_t, offset: page_no_t) -> DbResult<Option<xdes_t>> {
    if offset >= mtr.read_4(header.at(FSP_SIZE)) || offset >= mtr.read_4(header.at(FSP_FREE_LIMIT)) {
        return Ok(None);
    }
    xdes_get_descriptor_low(mtr, header, offset).map(Some)
}

fn xdes_get_descriptor_low(mtr: &mut mtr_t, header: ptr_t, offset: page_no_t) -> DbResult<xdes_t> {
    let page_size = page_size_t::from_flags(mtr.read_4(header.at(FSP_SPACE_FLAGS)));
    let (page_no, descr) = xdes_calc_descriptor(page_size, offset);
    let id = page_id_t::new(mtr.id(header.b).space, page_no);
    Ok(ptr_t::new(mtr.page_get_level(id, RW_X_LATCH, SYNC_FSP_PAGE)?, descr))
}

/// `xdes_lst_get_descriptor`: the descriptor whose list node is at `addr`
fn xdes_lst_get_descriptor(mtr: &mut mtr_t, space: space_id_t, addr: fil_addr_t) -> DbResult<xdes_t> {
    let node = mtr.fut_get_ptr(space, addr, RW_X_LATCH)?;
    Ok(ptr_t::new(node.b, node.o - XDES_FLST_NODE))
}

/// Makes the header of a new tablespace of `size` pages, and its first extents.
pub fn fsp_header_init(mtr: &mut mtr_t, space_id: space_id_t, size: page_no_t) -> DbResult<()> {
    let space = fil_space_acquire(space_id)?;
    mtr.x_lock_space(&space);
    let b = mtr.page_create(page_id_t::new(space_id, 0))?;
    mtr.dbg_add_level(b, SYNC_FSP_PAGE);
    space.size_in_header.store(size, Relaxed);
    space.free_len.store(0, Relaxed);
    space.free_limit.store(0, Relaxed);
    space.autoextend_size_in_bytes.store(0, Relaxed);
    fsp_init_page(mtr, b);
    let page = ptr_t::new(b, 0);
    mtr.write_2(page.at(FIL_PAGE_TYPE), FIL_PAGE_TYPE_FSP_HDR as usize);
    mtr.write_4(page.at(FIL_PAGE_SRV_VERSION), DD_SPACE_CURRENT_SRV_VERSION);
    mtr.write_4(page.at(FIL_PAGE_SPACE_VERSION), DD_SPACE_CURRENT_SPACE_VERSION);
    let header = page.at(FSP_HEADER_OFFSET);
    mtr.write_4(header.at(FSP_SPACE_ID), space_id);
    mtr.write_4(header.at(FSP_NOT_USED), 0);
    fsp_header_size_update(mtr, header, size);
    mtr.write_4(header.at(FSP_FREE_LIMIT), 0);
    mtr.write_4(header.at(FSP_SPACE_FLAGS), space.flags());
    mtr.write_4(header.at(FSP_FRAG_N_USED), 0);
    for list in [
        FSP_FREE,
        FSP_FREE_FRAG,
        FSP_FULL_FRAG,
        FSP_SEG_INODES_FULL,
        FSP_SEG_INODES_FREE,
    ] {
        flst_init(mtr, header.at(list));
    }
    mtr.write_8(header.at(FSP_SEG_ID), 1);
    let init_space = space_id != TRX_SYS_SPACE && !fsp_is_system_temporary(space_id);
    fsp_fill_free_list(mtr, init_space, &space, header)
}

/// Extends the first extent of a small tablespace so that it has page `page_no`.
fn fsp_try_extend_data_file_with_pages(
    mtr: &mut mtr_t,
    space: &fil_space_t,
    page_no: page_no_t,
    header: ptr_t,
) -> bool {
    let success = fil_space_extend(space, page_no + 1);
    let size = space.size();
    fsp_header_size_update(mtr, header, size);
    space.size_in_header.store(size, Relaxed);
    success
}

/// An undo tablespace that is extended often grows in larger steps.
fn adjust_undo_extend(space: &fil_space_t) {
    let mut last = space.last_extended.lock();
    let (n, initial) = (space.undo_extend.load(Relaxed), undo_initial_size_in_pages());
    if last.is_some_and(|t| t.elapsed() < Duration::from_millis(100)) {
        if n < 16 * initial {
            space.undo_extend.store(2 * n, Relaxed);
        }
    } else if n > initial {
        space.undo_extend.store((n / 2).max(initial), Relaxed);
    }
    *last = Some(std::time::Instant::now());
}

/// `fsp_get_pages_to_extend_ibd`
pub fn fsp_get_pages_to_extend_ibd(page_size: page_size_t, size: page_no_t) -> page_no_t {
    let extent = fsp_extent_size(page_size.logical);
    if size < (32 * extent).min(page_size.physical as page_no_t) {
        extent
    } else {
        FSP_FREE_ADD * extent
    }
}

/// The last file of a system tablespace has a fixed size: the log tells it once.
fn sys_space_is_full(space: &fil_space_t) {
    if space.is_full.swap(true, Relaxed) {
        return;
    }
    let (code, option) = match space.id {
        TRX_SYS_SPACE => (ER_IB_MSG_415, "innodb_data_file_path"),
        _ => (ER_IB_MSG_416, "innodb_temp_data_file_path"),
    };
    let name = space.name();
    let text = format!(
        "Tablespace {name} ran out of space. Please add another file or use 'autoextend' for the last file in setting {option}."
    );
    ib_log!(Error, code, &text);
}

/// False if the disk is full.
fn fsp_try_extend_data_file(mtr: &mut mtr_t, space: &fil_space_t, header: ptr_t) -> bool {
    let mut size = mtr.read_4(header.at(FSP_SIZE));
    let page_size = page_size_t::from_flags(mtr.read_4(header.at(FSP_SPACE_FLAGS)));
    let pages = |bytes: u64| (bytes / page_size.physical as u64) as page_no_t;
    let increase = if space.id == TRX_SYS_SPACE || fsp_is_system_temporary(space.id) {
        match sys_space_get_increment(space) {
            Some(0) => return false,
            Some(increase) => increase,
            None => {
                sys_space_is_full(space);
                return false;
            }
        }
    } else {
        let auto = pages(space.autoextend_size_in_bytes.load(Relaxed));
        let mut n = if auto > 0 {
            auto - size % auto
        } else {
            let extent = fsp_extent_size(page_size.logical);
            if size < extent {
                if !fsp_try_extend_data_file_with_pages(mtr, space, extent - 1, header) {
                    return false;
                }
                size = extent;
            }
            fsp_get_pages_to_extend_ibd(page_size, size)
        };
        if space.undo_extend.load(Relaxed) != 0 {
            adjust_undo_extend(space);
            n = n.max(space.undo_extend.load(Relaxed));
        }
        n
    };
    if !fil_space_extend(space, size + increase) {
        return false;
    }
    // Only whole mebibytes count.
    let size = space.size() / pages(1 << 20) * pages(1 << 20);
    space.size_in_header.store(size, Relaxed);
    fsp_header_size_update(mtr, header, size);
    true
}

/// The first extent before a descriptor page: its first two pages are taken, the others are for fragments.
fn fsp_init_xdes_free_frag(mtr: &mut mtr_t, header: ptr_t, descr: xdes_t) -> DbResult<()> {
    xdes_set_bit(mtr, descr, XDES_FREE_BIT, FSP_XDES_OFFSET, false);
    xdes_set_bit(mtr, descr, XDES_FREE_BIT, FSP_IBUF_BITMAP_OFFSET, false);
    xdes_set_segment_id(mtr, descr, 0, XDES_FREE_FRAG);
    flst_add_last(mtr, header.at(FSP_FREE_FRAG), descr.at(XDES_FLST_NODE))?;
    let n = mtr.read_4(header.at(FSP_FRAG_N_USED));
    mtr.write_4(header.at(FSP_FRAG_N_USED), n + XDES_FRAG_N_USED);
    Ok(())
}

/// Puts new extents beyond the limit on the free list, and extends the file if it has too few. `init_space`: the
/// tablespace is being made, only its first extent is wanted.
fn fsp_fill_free_list(mtr: &mut mtr_t, init_space: bool, space: &fil_space_t, header: ptr_t) -> DbResult<()> {
    let mut size = mtr.read_4(header.at(FSP_SIZE));
    let limit = mtr.read_4(header.at(FSP_FREE_LIMIT));
    let page_size = page_size_t::from_flags(mtr.read_4(header.at(FSP_SPACE_FLAGS)));
    let extent = fsp_extent_size(page_size.logical);
    if size < limit + extent * FSP_FREE_ADD && !init_space {
        fsp_try_extend_data_file(mtr, space, header);
        size = space.size_in_header.load(Relaxed);
    }
    let (mut i, mut count) = (limit, 0);
    while init_space && i < 1 || i + extent <= size && count < FSP_FREE_ADD {
        let init_xdes = i % page_size.physical as page_no_t == 0;
        space.free_limit.store(i + extent, Relaxed);
        mtr.write_4(header.at(FSP_FREE_LIMIT), i + extent);
        if init_xdes {
            if i > 0 {
                let b = mtr.page_create(page_id_t::new(space.id, i))?;
                mtr.dbg_add_level(b, SYNC_FSP_PAGE);
                fsp_init_page(mtr, b);
                mtr.write_2(ptr_t::new(b, FIL_PAGE_TYPE), FIL_PAGE_TYPE_XDES as usize);
            }
            if !fsp_is_system_temporary(space.id) {
                // In a mini-transaction of its own, for the bitmap page comes before the header in the latching order.
                let mut ibuf_mtr = mtr_t::start_for(space.is_temporary());
                let b = ibuf_mtr.page_create(page_id_t::new(space.id, i + FSP_IBUF_BITMAP_OFFSET))?;
                fsp_init_page(&mut ibuf_mtr, b);
                let (page, log) = ibuf_mtr.page_mut(b);
                ibuf_bitmap_page_init(page, log);
            }
        }
        // The limit has been raised, but in a new tablespace the file may still be shorter than the extent.
        let descr = xdes_get_descriptor_low(mtr, header, i)?;
        xdes_init(mtr, descr);
        if init_xdes {
            fsp_init_xdes_free_frag(mtr, header, descr)?;
        } else {
            flst_add_last(mtr, header.at(FSP_FREE), descr.at(XDES_FLST_NODE))?;
            count += 1;
        }
        i += extent;
    }
    space.free_len.fetch_add(count, Relaxed);
    Ok(())
}

/// Takes an extent off the free list: the one of page `hint` if it is free. `None` if there is none.
fn fsp_alloc_free_extent(mtr: &mut mtr_t, space: &fil_space_t, hint: page_no_t) -> DbResult<Option<xdes_t>> {
    let header = fsp_get_space_header(mtr, space)?;
    let mut descr = xdes_get_descriptor(mtr, header, hint)?.filter(|&d| xdes_state(mtr, d) == XDES_FREE);
    if descr.is_none() {
        let mut first = list_first(mtr, header.at(FSP_FREE));
        if first.is_null() {
            fsp_fill_free_list(mtr, false, space, header)?;
            first = list_first(mtr, header.at(FSP_FREE));
        }
        if first.is_null() {
            return Ok(None);
        }
        descr = Some(xdes_lst_get_descriptor(mtr, space.id, first)?);
    }
    flst_remove(mtr, header.at(FSP_FREE), descr.unwrap().at(XDES_FLST_NODE))?;
    space.free_len.fetch_sub(1, Relaxed);
    Ok(descr)
}

fn fsp_alloc_from_free_frag(mtr: &mut mtr_t, header: ptr_t, descr: xdes_t, bit: page_no_t) -> DbResult<()> {
    xdes_set_bit(mtr, descr, XDES_FREE_BIT, bit, false);
    let n = mtr.read_4(header.at(FSP_FRAG_N_USED)) + 1;
    mtr.write_4(header.at(FSP_FRAG_N_USED), n);
    if xdes_is_full(mtr, descr) {
        flst_remove(mtr, header.at(FSP_FREE_FRAG), descr.at(XDES_FLST_NODE))?;
        xdes_set_state(mtr, descr, XDES_FULL_FRAG);
        flst_add_last(mtr, header.at(FSP_FULL_FRAG), descr.at(XDES_FLST_NODE))?;
        mtr.write_4(header.at(FSP_FRAG_N_USED), n - extent_size());
    }
    Ok(())
}

/// `fsp_page_create`
fn fsp_page_create(mtr: &mut mtr_t, id: page_id_t) -> DbResult<block_t> {
    let b = mtr.page_create(id)?;
    fsp_init_page(mtr, b);
    Ok(b)
}

/// One page from an extent for fragments. `None` if the tablespace is full.
fn fsp_alloc_page_no(mtr: &mut mtr_t, space: &fil_space_t, mut hint: page_no_t) -> DbResult<Option<page_no_t>> {
    let header = fsp_get_space_header(mtr, space)?;
    let descr = xdes_get_descriptor(mtr, header, hint)?.filter(|&d| xdes_state(mtr, d) == XDES_FREE_FRAG);
    let descr = match descr {
        Some(d) => d,
        None => {
            let first = list_first(mtr, header.at(FSP_FREE_FRAG));
            let d = if first.is_null() {
                let Some(d) = fsp_alloc_free_extent(mtr, space, hint)? else {
                    return Ok(None);
                };
                xdes_set_state(mtr, d, XDES_FREE_FRAG);
                flst_add_last(mtr, header.at(FSP_FREE_FRAG), d.at(XDES_FLST_NODE))?;
                d
            } else {
                xdes_lst_get_descriptor(mtr, space.id, first)?
            };
            hint = 0;
            d
        }
    };
    let free = xdes_find_free(mtr, descr, hint % extent_size()).ok_or(dberr_t::DB_CORRUPTION)?;
    let page_no = xdes_get_offset(mtr, descr) + free;
    if mtr.read_4(header.at(FSP_SIZE)) <= page_no
        && (page_no >= extent_size() || !fsp_try_extend_data_file_with_pages(mtr, space, page_no, header))
    {
        return Ok(None);
    }
    fsp_alloc_from_free_frag(mtr, header, descr, free)?;
    Ok(Some(page_no))
}

/// Takes back a page of an extent for fragments.
fn fsp_free_page(mtr: &mut mtr_t, space: &fil_space_t, page_no: page_no_t) -> DbResult<()> {
    let header = fsp_get_space_header(mtr, space)?;
    let descr = xdes_get_descriptor(mtr, header, page_no)?.ok_or(dberr_t::DB_CORRUPTION)?;
    let state = xdes_state(mtr, descr);
    let bit = page_no % extent_size();
    if !matches!(state, XDES_FREE_FRAG | XDES_FULL_FRAG) || xdes_bit(mtr, descr, XDES_FREE_BIT, bit) {
        return Err(dberr_t::DB_CORRUPTION);
    }
    xdes_set_bit(mtr, descr, XDES_FREE_BIT, bit, true);
    xdes_set_bit(mtr, descr, XDES_CLEAN_BIT, bit, true);
    let n = mtr.read_4(header.at(FSP_FRAG_N_USED));
    if state == XDES_FULL_FRAG {
        flst_remove(mtr, header.at(FSP_FULL_FRAG), descr.at(XDES_FLST_NODE))?;
        xdes_set_state(mtr, descr, XDES_FREE_FRAG);
        flst_add_last(mtr, header.at(FSP_FREE_FRAG), descr.at(XDES_FLST_NODE))?;
        mtr.write_4(header.at(FSP_FRAG_N_USED), n + extent_size() - 1);
    } else {
        mtr.write_4(header.at(FSP_FRAG_N_USED), n - 1);
    }
    if xdes_is_free(mtr, descr) {
        flst_remove(mtr, header.at(FSP_FREE_FRAG), descr.at(XDES_FLST_NODE))?;
        fsp_free_extent(mtr, space, page_no)?;
    }
    Ok(())
}

/// Returns the extent of page `page_no`, already in no list, to the tablespace.
fn fsp_free_extent(mtr: &mut mtr_t, space: &fil_space_t, page_no: page_no_t) -> DbResult<()> {
    let header = fsp_get_space_header(mtr, space)?;
    let descr = xdes_get_descriptor(mtr, header, page_no)?.ok_or(dberr_t::DB_CORRUPTION)?;
    match xdes_state(mtr, descr) {
        XDES_FSEG_FRAG => {
            xdes_init(mtr, descr);
            fsp_init_xdes_free_frag(mtr, header, descr)
        }
        XDES_FSEG | XDES_FREE_FRAG | XDES_FULL_FRAG => {
            xdes_init(mtr, descr);
            flst_add_last(mtr, header.at(FSP_FREE), descr.at(XDES_FLST_NODE))?;
            space.free_len.fetch_add(1, Relaxed);
            Ok(())
        }
        _ => Err(dberr_t::DB_CORRUPTION),
    }
}

/// A segment's inode
type fseg_inode_t = ptr_t;

/// `fsp_seg_inode_page_find_used`, `fsp_seg_inode_page_find_free`: the first inode from number `from` on that is in
/// use, or is not
fn fsp_seg_inode_page_find(mtr: &mtr_t, b: block_t, from: usize, used: bool) -> Option<fseg_inode_t> {
    let size = srv_page_size();
    (from..fsp_seg_inodes_per_page(size))
        .map(|i| ptr_t::new(b, FSEG_ARR_OFFSET + fseg_inode_size(size) * i))
        .find(|i| (mtr.read_8(i.at(FSEG_ID)) != 0) == used)
}

/// `fsp_alloc_seg_inode`. `None` if the tablespace is full.
fn fsp_alloc_seg_inode(mtr: &mut mtr_t, space: &fil_space_t, header: ptr_t) -> DbResult<Option<fseg_inode_t>> {
    let size = srv_page_size();
    if list_len(mtr, header.at(FSP_SEG_INODES_FREE)) == 0 {
        let Some(page_no) = fsp_alloc_page_no(mtr, space, 0)? else {
            return Ok(None);
        };
        let b = fsp_page_create(mtr, page_id_t::new(space.id, page_no))?;
        mtr.dbg_add_level(b, SYNC_FSP_PAGE);
        let page = ptr_t::new(b, 0);
        mtr.write_2(page.at(FIL_PAGE_TYPE), FIL_PAGE_INODE as usize);
        for i in 0..fsp_seg_inodes_per_page(size) {
            mtr.write_8(page.at(FSEG_ARR_OFFSET + fseg_inode_size(size) * i + FSEG_ID), 0);
        }
        flst_add_last(mtr, header.at(FSP_SEG_INODES_FREE), page.at(FSEG_INODE_PAGE_NODE))?;
    }
    let addr = list_first(mtr, header.at(FSP_SEG_INODES_FREE));
    let node = mtr.fut_get_ptr(space.id, addr, RW_X_LATCH)?;
    let inode = fsp_seg_inode_page_find(mtr, node.b, 0, false).ok_or(dberr_t::DB_CORRUPTION)?;
    let n = (inode.o - FSEG_ARR_OFFSET) / fseg_inode_size(size);
    if fsp_seg_inode_page_find(mtr, node.b, n + 1, false).is_none() {
        // The one taken now was the last.
        flst_remove(mtr, header.at(FSP_SEG_INODES_FREE), node)?;
        flst_add_last(mtr, header.at(FSP_SEG_INODES_FULL), node)?;
    }
    Ok(Some(inode))
}

fn fsp_free_seg_inode(mtr: &mut mtr_t, space: &fil_space_t, inode: fseg_inode_t) -> DbResult<()> {
    let header = fsp_get_space_header(mtr, space)?;
    let node = ptr_t::new(inode.b, FSEG_INODE_PAGE_NODE);
    if fsp_seg_inode_page_find(mtr, inode.b, 0, false).is_none() {
        flst_remove(mtr, header.at(FSP_SEG_INODES_FULL), node)?;
        flst_add_last(mtr, header.at(FSP_SEG_INODES_FREE), node)?;
    }
    mtr.write_8(inode.at(FSEG_ID), 0);
    mtr.write_4(inode.at(FSEG_MAGIC_N), 0xfa051ce3);
    if fsp_seg_inode_page_find(mtr, inode.b, 0, true).is_none() {
        flst_remove(mtr, header.at(FSP_SEG_INODES_FREE), node)?;
        fsp_free_page(mtr, space, mtr.id(inode.b).page_no)?;
    }
    Ok(())
}

/// `fseg_inode_try_get`: `None` if the segment has been freed
fn fseg_inode_try_get(mtr: &mut mtr_t, header: fseg_header_t) -> DbResult<Option<fseg_inode_t>> {
    let addr = fil_addr_t {
        page: header.page_no,
        boffset: header.offset,
    };
    let inode = mtr.fut_get_ptr(header.space, addr, RW_X_LATCH)?;
    if mtr.read_8(inode.at(FSEG_ID)) == 0 {
        return Ok(None);
    }
    if mtr.read_4(inode.at(FSEG_MAGIC_N)) != FSEG_MAGIC_N_VALUE {
        return Err(dberr_t::DB_CORRUPTION);
    }
    Ok(Some(inode))
}

fn fseg_inode_get(mtr: &mut mtr_t, header: fseg_header_t) -> DbResult<fseg_inode_t> {
    fseg_inode_try_get(mtr, header)?.ok_or(dberr_t::DB_CORRUPTION)
}

fn frag_slot(inode: fseg_inode_t, n: usize) -> ptr_t {
    inode.at(FSEG_FRAG_ARR + n * FSEG_FRAG_SLOT_SIZE)
}

/// `fseg_find_last_used_frag_page_slot`, and the page in it
fn fseg_last_frag(mtr: &mtr_t, inode: fseg_inode_t) -> Option<page_no_t> {
    (0..fseg_frag_arr_n_slots(srv_page_size()))
        .rev()
        .map(|n| mtr.read_4(frag_slot(inode, n)))
        .find(|&p| p != FIL_NULL)
}

/// `fseg_find_free_frag_page_slot` (for `page` `FIL_NULL`): the slot with that page
fn fseg_find_frag(mtr: &mtr_t, inode: fseg_inode_t, page: page_no_t) -> Option<ptr_t> {
    (0..fseg_frag_arr_n_slots(srv_page_size()))
        .map(|n| frag_slot(inode, n))
        .find(|&s| mtr.read_4(s) == page)
}

/// `fsp_reserve_t`: what pages are wanted for
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum fsp_reserve_t {
    FSP_NORMAL,
    FSP_UNDO,
    /// Purge and rollback, which free space in the end
    FSP_CLEANING,
    FSP_BLOB,
}
pub use fsp_reserve_t::*;

/// `fseg_create_general`: a new segment, whose header goes to `at`, or to `byte_offset` of a page of its own, which is
/// returned. With `has_done_reservation` the caller has reserved the extents.
pub fn fseg_create_general(
    mtr: &mut mtr_t,
    space_id: space_id_t,
    at: Option<ptr_t>,
    byte_offset: usize,
    has_done_reservation: bool,
) -> DbResult<block_t> {
    let space = fil_space_acquire(space_id)?;
    mtr.x_lock_space(&space);
    let mut n_reserved = 0;
    if !has_done_reservation {
        let typ = if fsp_is_undo_tablespace(space_id) {
            FSP_UNDO
        } else {
            FSP_NORMAL
        };
        n_reserved = fsp_reserve_free_extents(mtr, space_id, 2, typ, 2)?;
    }
    let r = fseg_create_low(mtr, &space, at, byte_offset);
    fil_space_release_free_extents(&space, n_reserved);
    r
}

fn fseg_create_low(mtr: &mut mtr_t, space: &fil_space_t, at: Option<ptr_t>, byte_offset: usize) -> DbResult<block_t> {
    let space_header = fsp_get_space_header(mtr, space)?;
    let inode = fsp_alloc_seg_inode(mtr, space, space_header)?.ok_or(dberr_t::DB_OUT_OF_FILE_SPACE)?;
    let seg_id = mtr.read_8(space_header.at(FSP_SEG_ID));
    mtr.write_8(space_header.at(FSP_SEG_ID), seg_id + 1);
    mtr.write_8(inode.at(FSEG_ID), seg_id);
    mtr.write_4(inode.at(FSEG_NOT_FULL_N_USED), 0);
    for list in [FSEG_FREE, FSEG_NOT_FULL, FSEG_FULL] {
        flst_init(mtr, inode.at(list));
    }
    mtr.write_4(inode.at(FSEG_MAGIC_N), FSEG_MAGIC_N_VALUE);
    for i in 0..fseg_frag_arr_n_slots(srv_page_size()) {
        mtr.write_4(frag_slot(inode, i), FIL_NULL);
    }
    let header = match at {
        Some(p) => p,
        None => {
            let Some(page_no) = fseg_alloc_page_no(mtr, space, inode, 0, FSP_UP)? else {
                fsp_free_seg_inode(mtr, space, inode)?;
                return Err(dberr_t::DB_OUT_OF_FILE_SPACE);
            };
            let b = fsp_page_create(mtr, page_id_t::new(space.id, page_no))?;
            mtr.write_2(ptr_t::new(b, FIL_PAGE_TYPE), FIL_PAGE_TYPE_SYS as usize);
            ptr_t::new(b, byte_offset)
        }
    };
    mtr.write_2(header.at(FSEG_HDR_OFFSET), inode.o);
    mtr.write_4(header.at(FSEG_HDR_PAGE_NO), mtr.id(inode.b).page_no);
    mtr.write_4(header.at(FSEG_HDR_SPACE), space.id);
    Ok(header.b)
}

/// `fseg_n_reserved_pages_low`: pages reserved for the segment, and how many of them are used
fn fseg_reserved(mtr: &mtr_t, inode: fseg_inode_t) -> (u32, u32) {
    let list = |l| extent_size() * list_len(mtr, inode.at(l));
    let n_frags = (0..fseg_frag_arr_n_slots(srv_page_size()))
        .filter(|&n| mtr.read_4(frag_slot(inode, n)) != FIL_NULL)
        .count() as u32;
    let used = n_frags + list(FSEG_FULL) + mtr.read_4(inode.at(FSEG_NOT_FULL_N_USED));
    (n_frags + list(FSEG_FULL) + list(FSEG_FREE) + list(FSEG_NOT_FULL), used)
}

/// Gives a large segment the free extents that follow its new one.
fn fseg_fill_free_list(mtr: &mut mtr_t, inode: fseg_inode_t, space: &fil_space_t, mut hint: page_no_t) -> DbResult<()> {
    if fseg_reserved(mtr, inode).0 < FSEG_FREE_LIST_LIMIT * extent_size() || list_len(mtr, inode.at(FSEG_FREE)) > 0 {
        return Ok(());
    }
    let header = fsp_get_space_header(mtr, space)?;
    let seg_id = mtr.read_8(inode.at(FSEG_ID));
    for _ in 0..FSEG_FREE_LIST_MAX_LEN {
        let free = xdes_get_descriptor(mtr, header, hint)?.is_some_and(|d| xdes_state(mtr, d) == XDES_FREE);
        if !free {
            break;
        }
        let descr = fsp_alloc_free_extent(mtr, space, hint)?.ok_or(dberr_t::DB_CORRUPTION)?;
        xdes_set_segment_id(mtr, descr, seg_id, XDES_FSEG);
        flst_add_last(mtr, inode.at(FSEG_FREE), descr.at(XDES_FLST_NODE))?;
        hint += extent_size();
    }
    Ok(())
}

/// Whether the extent has a descriptor page and is otherwise empty: a segment may have it.
fn xdes_is_leasable(mtr: &mtr_t, descr: xdes_t) -> bool {
    let bit = |i| xdes_bit(mtr, descr, XDES_FREE_BIT, i);
    xdes_get_offset(mtr, descr).is_multiple_of(srv_page_size() as page_no_t)
        && !bit(0)
        && !bit(1)
        && (2..extent_size()).all(bit)
}

/// Lends the segment an extent for fragments of which only the descriptor page and the bitmap page are used.
fn fsp_alloc_xdes_free_frag(mtr: &mut mtr_t, space: &fil_space_t, inode: fseg_inode_t) -> DbResult<Option<xdes_t>> {
    let header = fsp_get_space_header(mtr, space)?;
    let last = flst_get_last(mtr.page(header.b), header.o + FSP_FREE_FRAG);
    if last.is_null() {
        return Ok(None);
    }
    let descr = xdes_lst_get_descriptor(mtr, space.id, last)?;
    if !xdes_is_leasable(mtr, descr) {
        return Ok(None);
    }
    flst_remove(mtr, header.at(FSP_FREE_FRAG), descr.at(XDES_FLST_NODE))?;
    let n = mtr.read_4(header.at(FSP_FRAG_N_USED));
    mtr.write_4(header.at(FSP_FRAG_N_USED), n - XDES_FRAG_N_USED);
    let seg_id = mtr.read_8(inode.at(FSEG_ID));
    xdes_set_segment_id(mtr, descr, seg_id, XDES_FSEG_FRAG);
    flst_add_last(mtr, inode.at(FSEG_NOT_FULL), descr.at(XDES_FLST_NODE))?;
    let n = mtr.read_4(inode.at(FSEG_NOT_FULL_N_USED));
    mtr.write_4(inode.at(FSEG_NOT_FULL_N_USED), n + XDES_FRAG_N_USED);
    Ok(Some(descr))
}

/// An extent of the segment with free pages, new if it has no free one.
fn fseg_alloc_free_extent(mtr: &mut mtr_t, inode: fseg_inode_t, space: &fil_space_t) -> DbResult<Option<xdes_t>> {
    if list_len(mtr, inode.at(FSEG_FREE)) > 0 {
        let first = list_first(mtr, inode.at(FSEG_FREE));
        return xdes_lst_get_descriptor(mtr, space.id, first).map(Some);
    }
    if let Some(d) = fsp_alloc_xdes_free_frag(mtr, space, inode)? {
        return Ok(Some(d));
    }
    let Some(descr) = fsp_alloc_free_extent(mtr, space, 0)? else {
        return Ok(None);
    };
    let seg_id = mtr.read_8(inode.at(FSEG_ID));
    xdes_set_segment_id(mtr, descr, seg_id, XDES_FSEG);
    flst_add_last(mtr, inode.at(FSEG_FREE), descr.at(XDES_FLST_NODE))?;
    let next = xdes_get_offset(mtr, descr) + extent_size();
    fseg_fill_free_list(mtr, inode, space, next)?;
    Ok(Some(descr))
}

/// `fseg_alloc_page_no`: gives out a page of the segment, near `hint` if that can be. `None` if the tablespace is full.
fn fseg_alloc_page_no(
    mtr: &mut mtr_t,
    space: &fil_space_t,
    inode: fseg_inode_t,
    mut hint: page_no_t,
    direction: u8,
) -> DbResult<Option<page_no_t>> {
    let extent = extent_size();
    let frag_limit = fseg_frag_arr_n_slots(srv_page_size()) as u32;
    let seg_id = mtr.read_8(inode.at(FSEG_ID));
    let (reserved, used) = fseg_reserved(mtr, inode);
    let header = fsp_get_space_header(mtr, space)?;
    let descr = match xdes_get_descriptor(mtr, header, hint)? {
        Some(d) => d,
        None => {
            hint = 0;
            xdes_get_descriptor(mtr, header, 0)?.ok_or(dberr_t::DB_CORRUPTION)?
        }
    };
    // Few enough pages in reserve to take a whole extent
    let take_extent =
        ((reserved - used) as f64) < reserved as f64 * (FSEG_RESERVE_PCT_DFLT / 100.0) && used >= frag_limit;
    let free_from = |mtr: &mtr_t, d: xdes_t, from| xdes_find_free(mtr, d, from).ok_or(dberr_t::DB_CORRUPTION);

    // 1. The hinted page itself
    if xdes_in_segment(mtr, descr, seg_id) && xdes_bit(mtr, descr, XDES_FREE_BIT, hint % extent) {
        fseg_mark_page_used(mtr, inode, hint, descr)?;
        return Ok(Some(hint));
    }
    // 2. The same, with its extent, which is free
    if xdes_state(mtr, descr) == XDES_FREE && take_extent {
        let d = fsp_alloc_free_extent(mtr, space, hint)?.ok_or(dberr_t::DB_CORRUPTION)?;
        debug_assert_eq!(d, descr);
        xdes_set_segment_id(mtr, d, seg_id, XDES_FSEG);
        flst_add_last(mtr, inode.at(FSEG_FREE), d.at(XDES_FLST_NODE))?;
        fseg_fill_free_list(mtr, inode, space, hint + extent)?;
        fseg_mark_page_used(mtr, inode, hint, descr)?;
        return Ok(Some(hint));
    }
    // 3. The first or last page of an extent, for pages that come in order
    let mut found = None;
    if direction != FSP_NO_DIR
        && take_extent
        && let Some(d) = fseg_alloc_free_extent(mtr, inode, space)?
    {
        let mut page = xdes_get_offset(mtr, d);
        if direction == FSP_DOWN {
            page += extent - 1;
        } else if xdes_state(mtr, d) == XDES_FSEG_FRAG {
            page += free_from(mtr, d, 0)?;
        }
        found = Some((page, d));
    }
    let (page, d) = if let Some(f) = found {
        f
    } else if xdes_in_segment(mtr, descr, seg_id) && !xdes_is_full(mtr, descr) {
        // 4. Another page of the hinted extent
        let page = xdes_get_offset(mtr, descr) + free_from(mtr, descr, hint % extent)?;
        (page, descr)
    } else if used < reserved {
        // 5. Any page the segment has in reserve
        let list = if list_len(mtr, inode.at(FSEG_NOT_FULL)) > 0 {
            FSEG_NOT_FULL
        } else if list_len(mtr, inode.at(FSEG_FREE)) > 0 {
            FSEG_FREE
        } else {
            return Ok(None);
        };
        let first = list_first(mtr, inode.at(list));
        let d = xdes_lst_get_descriptor(mtr, space.id, first)?;
        (xdes_get_offset(mtr, d) + free_from(mtr, d, 0)?, d)
    } else if used < frag_limit {
        // 6. A single page
        let page = fsp_alloc_page_no(mtr, space, hint)?;
        if let Some(p) = page {
            let slot = fseg_find_frag(mtr, inode, FIL_NULL).ok_or(dberr_t::DB_CORRUPTION)?;
            mtr.write_4(slot, p);
        }
        return Ok(page);
    } else {
        // 7. A new extent
        let Some(d) = fseg_alloc_free_extent(mtr, inode, space)? else {
            return Ok(None);
        };
        let mut page = xdes_get_offset(mtr, d);
        if xdes_state(mtr, d) == XDES_FSEG_FRAG {
            page += free_from(mtr, d, 0)?;
        }
        (page, d)
    };
    if space.size() <= page
        && space.id != TRX_SYS_SPACE
        && !fsp_is_system_temporary(space.id)
        && (page >= extent || !fsp_try_extend_data_file_with_pages(mtr, space, page, header))
    {
        return Ok(None);
    }
    fseg_mark_page_used(mtr, inode, page, d)?;
    Ok(Some(page))
}

/// `fseg_alloc_free_page_general`: a new page of the segment, X-latched and cleared.
pub fn fseg_alloc_free_page_general(
    mtr: &mut mtr_t,
    seg_header: fseg_header_t,
    hint: page_no_t,
    direction: u8,
    has_done_reservation: bool,
) -> DbResult<block_t> {
    let space = fil_space_acquire(seg_header.space)?;
    mtr.x_lock_space(&space);
    let inode = fseg_inode_get(mtr, seg_header)?;
    let mut n_reserved = 0;
    if !has_done_reservation {
        n_reserved = fsp_reserve_free_extents(mtr, space.id, 2, FSP_NORMAL, 2)?;
    }
    let page_no = fseg_alloc_page_no(mtr, &space, inode, hint, direction);
    fil_space_release_free_extents(&space, n_reserved);
    let page_no = page_no?.ok_or(dberr_t::DB_OUT_OF_FILE_SPACE)?;
    fsp_page_create(mtr, page_id_t::new(space.id, page_no))
}

/// In a tablespace of less than an extent single pages are made sure of instead of extents.
fn fsp_reserve_free_pages(
    mtr: &mut mtr_t,
    space: &fil_space_t,
    header: ptr_t,
    size: page_no_t,
    n_pages: page_no_t,
) -> DbResult<bool> {
    let descr = xdes_get_descriptor(mtr, header, 0)?.ok_or(dberr_t::DB_CORRUPTION)?;
    let n_used = xdes_get_n_used(mtr, descr);
    Ok(size >= n_used + n_pages || fsp_try_extend_data_file_with_pages(mtr, space, n_used + n_pages - 1, header))
}

/// `fsp_reserve_free_extents`: sees to it that `n_ext` extents are free for the operation that begins, or `n_pages` pages
/// in a small tablespace. Returns how many extents have to be released later with `fil_space_release_free_extents()`;
/// `DB_OUT_OF_FILE_SPACE` if there is no room.
pub fn fsp_reserve_free_extents(
    mtr: &mut mtr_t,
    space_id: space_id_t,
    n_ext: u32,
    alloc_type: fsp_reserve_t,
    n_pages: page_no_t,
) -> DbResult<u32> {
    let space = fil_space_acquire(space_id)?;
    mtr.x_lock_space(&space);
    let page_size = space.page_size();
    let extent = fsp_extent_size(page_size.logical);
    let header = fsp_get_space_header(mtr, &space)?;
    let auto = (space.autoextend_size_in_bytes.load(Relaxed) / page_size.physical as u64) as page_no_t;
    let done = |ok| if ok { Ok(0) } else { Err(dberr_t::DB_OUT_OF_FILE_SPACE) };
    loop {
        let size = mtr.read_4(header.at(FSP_SIZE));
        if auto > 0 {
            if size == auto {
                let descr = xdes_get_descriptor(mtr, header, 0)?.ok_or(dberr_t::DB_CORRUPTION)?;
                if xdes_get_n_used(mtr, descr) < auto && n_pages < auto - extent / 2 {
                    return done(fsp_reserve_free_pages(mtr, &space, header, size, n_pages)?);
                }
            }
        } else if size < extent && n_pages < extent / 2 {
            return done(fsp_reserve_free_pages(mtr, &space, header, size, n_pages)?);
        }
        if auto == 0 || size >= auto {
            let free_limit = mtr.read_4(header.at(FSP_FREE_LIMIT));
            let n_free = list_len(mtr, header.at(FSP_FREE)) + n_free_up(size, free_limit, page_size);
            let reserve = match alloc_type {
                FSP_NORMAL => 2 + ((size / extent) * 2) / 200,
                FSP_UNDO => 1 + (size / extent) / 200,
                FSP_CLEANING | FSP_BLOB => 0,
            };
            if (reserve == 0 || n_free > reserve + n_ext) && fil_space_reserve_free_extents(&space, n_free, n_ext) {
                return Ok(n_ext);
            }
        }
        if !fsp_try_extend_data_file(mtr, &space, header) {
            return Err(dberr_t::DB_OUT_OF_FILE_SPACE);
        }
    }
}

/// Extents beyond the limit, without those that will have a descriptor page
fn n_free_up(size: page_no_t, free_limit: page_no_t, page_size: page_size_t) -> u32 {
    let extent = fsp_extent_size(page_size.logical);
    let n = (size.saturating_sub(free_limit) / extent).saturating_sub(1);
    n - n / (page_size.physical as u32 / extent)
}

/// `fsp_get_available_space_in_free_extents`, in KiB, from the copies of the header's numbers
pub fn fsp_get_available_space_in_free_extents(space: &fil_space_t) -> u64 {
    let size = space.size_in_header.load(Relaxed);
    let page_size = space.page_size();
    let extent = fsp_extent_size(page_size.logical);
    if size < extent {
        return 0;
    }
    let reserve = 2 + ((size / extent) * 2) / 200;
    let n_free = space.free_len.load(Relaxed) + n_free_up(size, space.free_limit.load(Relaxed), page_size);
    n_free.saturating_sub(reserve) as u64 * extent as u64 * (page_size.physical as u64 / 1024)
}

fn fseg_mark_page_used(mtr: &mut mtr_t, inode: fseg_inode_t, page: page_no_t, descr: xdes_t) -> DbResult<()> {
    let node = descr.at(XDES_FLST_NODE);
    if xdes_is_free(mtr, descr) {
        flst_remove(mtr, inode.at(FSEG_FREE), node)?;
        flst_add_last(mtr, inode.at(FSEG_NOT_FULL), node)?;
    }
    xdes_set_bit(mtr, descr, XDES_FREE_BIT, page % extent_size(), false);
    let n = mtr.read_4(inode.at(FSEG_NOT_FULL_N_USED)) + 1;
    mtr.write_4(inode.at(FSEG_NOT_FULL_N_USED), n);
    if xdes_is_full(mtr, descr) {
        flst_remove(mtr, inode.at(FSEG_NOT_FULL), node)?;
        flst_add_last(mtr, inode.at(FSEG_FULL), node)?;
        mtr.write_4(inode.at(FSEG_NOT_FULL_N_USED), n - extent_size());
    }
    Ok(())
}

fn fseg_free_page_low(mtr: &mut mtr_t, inode: fseg_inode_t, space: &fil_space_t, page_no: page_no_t) -> DbResult<()> {
    let header = fsp_get_space_header(mtr, space)?;
    let descr = xdes_get_descriptor(mtr, header, page_no)?.ok_or(dberr_t::DB_CORRUPTION)?;
    let bit = page_no % extent_size();
    if xdes_bit(mtr, descr, XDES_FREE_BIT, bit) {
        return Err(dberr_t::DB_CORRUPTION);
    }
    let state = xdes_state(mtr, descr);
    match state {
        XDES_FREE_FRAG | XDES_FULL_FRAG => {
            let slot = fseg_find_frag(mtr, inode, page_no).ok_or(dberr_t::DB_CORRUPTION)?;
            mtr.write_4(slot, FIL_NULL);
            return fsp_free_page(mtr, space, page_no);
        }
        XDES_FSEG | XDES_FSEG_FRAG if mtr.read_8(descr.at(XDES_ID)) == mtr.read_8(inode.at(FSEG_ID)) => (),
        _ => return Err(dberr_t::DB_CORRUPTION),
    }
    let node = descr.at(XDES_FLST_NODE);
    let mut not_full = mtr.read_4(inode.at(FSEG_NOT_FULL_N_USED));
    if xdes_is_full(mtr, descr) {
        flst_remove(mtr, inode.at(FSEG_FULL), node)?;
        flst_add_last(mtr, inode.at(FSEG_NOT_FULL), node)?;
        not_full += extent_size() - 1;
    } else {
        not_full -= 1;
    }
    xdes_set_bit(mtr, descr, XDES_FREE_BIT, bit, true);
    xdes_set_bit(mtr, descr, XDES_CLEAN_BIT, bit, true);
    let mut n_used = xdes_get_n_used(mtr, descr);
    if state == XDES_FSEG_FRAG && n_used == XDES_FRAG_N_USED {
        n_used = 0;
        not_full -= XDES_FRAG_N_USED;
    }
    if n_used == 0 {
        flst_remove(mtr, inode.at(FSEG_NOT_FULL), node)?;
        fsp_free_extent(mtr, space, page_no)?;
    }
    mtr.write_4(inode.at(FSEG_NOT_FULL_N_USED), not_full);
    Ok(())
}

/// `fseg_free_page`
pub fn fseg_free_page(mtr: &mut mtr_t, seg_header: fseg_header_t, page_no: page_no_t) -> DbResult<()> {
    let space = fil_space_acquire(seg_header.space)?;
    mtr.x_lock_space(&space);
    let inode = fseg_inode_get(mtr, seg_header)?;
    fseg_free_page_low(mtr, inode, &space, page_no)
}

fn fseg_free_extent(mtr: &mut mtr_t, inode: fseg_inode_t, space: &fil_space_t, descr: xdes_t) -> DbResult<()> {
    if !xdes_in_segment(mtr, descr, mtr.read_8(inode.at(FSEG_ID))) {
        return Err(dberr_t::DB_CORRUPTION);
    }
    let node = descr.at(XDES_FLST_NODE);
    if xdes_is_full(mtr, descr) {
        flst_remove(mtr, inode.at(FSEG_FULL), node)?;
    } else if xdes_is_free(mtr, descr) {
        flst_remove(mtr, inode.at(FSEG_FREE), node)?;
    } else {
        flst_remove(mtr, inode.at(FSEG_NOT_FULL), node)?;
        let n = mtr.read_4(inode.at(FSEG_NOT_FULL_N_USED)) - xdes_get_n_used(mtr, descr);
        mtr.write_4(inode.at(FSEG_NOT_FULL_N_USED), n);
    }
    let page = xdes_get_offset(mtr, descr);
    fsp_free_extent(mtr, space, page)
}

fn fseg_get_first_extent(mtr: &mut mtr_t, inode: fseg_inode_t, space: &fil_space_t) -> DbResult<Option<xdes_t>> {
    for list in [FSEG_FULL, FSEG_NOT_FULL, FSEG_FREE] {
        if list_len(mtr, inode.at(list)) > 0 {
            let first = list_first(mtr, inode.at(list));
            return xdes_lst_get_descriptor(mtr, space.id, first).map(Some);
        }
    }
    Ok(None)
}

/// `fseg_free_step`: frees an extent or a single page of the segment, in the end its inode. True when nothing is left.
/// Called again and again, each time in a new mini-transaction, it frees a segment of any size.
pub fn fseg_free_step(mtr: &mut mtr_t, header: fseg_header_t) -> DbResult<bool> {
    let space = fil_space_acquire(header.space)?;
    mtr.x_lock_space(&space);
    let Some(inode) = fseg_inode_try_get(mtr, header)? else {
        return Ok(true);
    };
    if let Some(descr) = fseg_get_first_extent(mtr, inode, &space)? {
        fseg_free_extent(mtr, inode, &space, descr)?;
        return Ok(false);
    }
    if let Some(page_no) = fseg_last_frag(mtr, inode) {
        fseg_free_page_low(mtr, inode, &space, page_no)?;
        if fseg_last_frag(mtr, inode).is_some() {
            return Ok(false);
        }
    }
    fsp_free_seg_inode(mtr, &space, inode)?;
    Ok(true)
}

/// `fseg_free_step_not_header`: the same, but the page `header_page` with the segment's header stays. True when only it is left.
pub fn fseg_free_step_not_header(mtr: &mut mtr_t, header: fseg_header_t, header_page: page_no_t) -> DbResult<bool> {
    let space = fil_space_acquire(header.space)?;
    mtr.x_lock_space(&space);
    let inode = fseg_inode_get(mtr, header)?;
    if let Some(descr) = fseg_get_first_extent(mtr, inode, &space)? {
        fseg_free_extent(mtr, inode, &space, descr)?;
        return Ok(false);
    }
    let page_no = fseg_last_frag(mtr, inode).ok_or(dberr_t::DB_CORRUPTION)?;
    if page_no == header_page {
        return Ok(true);
    }
    fseg_free_page_low(mtr, inode, &space, page_no)?;
    Ok(false)
}

/// `fsp_sdi_write_root_to_page`
pub fn fsp_sdi_write_root_to_page(mtr: &mut mtr_t, page0: block_t, page_size: page_size_t, root: page_no_t) {
    let p = ptr_t::new(page0, fsp_header_get_sdi_offset(page_size));
    mtr.write_4(p, 1);
    mtr.write_4(p.at(4), root);
}

/// Checks that the lists, the descriptors and the inodes of a tablespace agree: `fsp_validate` of old versions. Nothing
/// else may use the tablespace meanwhile.
pub fn fsp_validate(space: &Arc<fil_space_t>) -> Result<(), String> {
    let err = |e: dberr_t| format!("{}: {e}", space.name());
    let mut mtr = mtr_t::start_for(true);
    mtr.x_lock_space(space);
    let header = fsp_get_space_header(&mut mtr, space).map_err(err)?;
    let limit = mtr.read_4(header.at(FSP_FREE_LIMIT));
    let extent = extent_size();
    // State, owner, used pages of every extent
    let mut extents = Vec::new();
    for page in (0..limit).step_by(extent as usize) {
        let d = xdes_get_descriptor_low(&mut mtr, header, page).map_err(err)?;
        extents.push((xdes_state(&mtr, d), mtr.read_8(d.at(XDES_ID)), xdes_get_n_used(&mtr, d)));
    }
    let mut seen = vec![false; extents.len()];
    let mut walk = |mtr: &mut mtr_t, base: ptr_t, ok: &dyn Fn(u32, u64, u32) -> bool| -> Result<u32, String> {
        let (len, mut addr) = (list_len(mtr, base), list_first(mtr, base));
        let (mut prev, mut used) = (FIL_ADDR_NULL, 0);
        for _ in 0..len {
            let d = xdes_lst_get_descriptor(mtr, space.id, addr).map_err(err)?;
            let n = (xdes_get_offset(mtr, d) / extent) as usize;
            let (state, id, n_used) = extents[n];
            if std::mem::replace(&mut seen[n], true)
                || !ok(state, id, n_used)
                || flst_get_prev_addr(mtr.page(d.b), d.o + XDES_FLST_NODE) != prev
            {
                return Err(format!(
                    "extent {n}: state {state}, segment {id}, {n_used} used, in list {base:?}"
                ));
            }
            used += n_used;
            prev = addr;
            addr = flst_get_next_addr(mtr.page(d.b), d.o + XDES_FLST_NODE);
        }
        if !addr.is_null() || flst_get_last(mtr.page(base.b), base.o) != prev {
            return Err(format!("list {base:?} does not end after {len}"));
        }
        Ok(used)
    };
    walk(&mut mtr, header.at(FSP_FREE), &|s, _, n| s == XDES_FREE && n == 0)?;
    walk(&mut mtr, header.at(FSP_FULL_FRAG), &|s, _, n| {
        s == XDES_FULL_FRAG && n == extent
    })?;
    let frag = walk(&mut mtr, header.at(FSP_FREE_FRAG), &|s, _, n| {
        s == XDES_FREE_FRAG && n > 0 && n < extent
    })?;
    if frag != mtr.read_4(header.at(FSP_FRAG_N_USED)) {
        return Err(format!("{frag} fragment pages counted"));
    }
    let mut frags = std::collections::HashSet::new();
    for list in [FSP_SEG_INODES_FULL, FSP_SEG_INODES_FREE] {
        let mut addr = list_first(&mtr, header.at(list));
        for _ in 0..list_len(&mtr, header.at(list)) {
            let node = mtr.fut_get_ptr(space.id, addr, RW_X_LATCH).map_err(err)?;
            let mut from = 0;
            while let Some(inode) = fsp_seg_inode_page_find(&mtr, node.b, from, true) {
                from = (inode.o - FSEG_ARR_OFFSET) / fseg_inode_size(srv_page_size()) + 1;
                let id = mtr.read_8(inode.at(FSEG_ID));
                let mine = |s, i| matches!(s, XDES_FSEG | XDES_FSEG_FRAG) && i == id;
                walk(&mut mtr, inode.at(FSEG_FREE), &|s, i, n| mine(s, i) && n == 0)?;
                walk(&mut mtr, inode.at(FSEG_FULL), &|s, i, n| mine(s, i) && n == extent)?;
                let n = walk(&mut mtr, inode.at(FSEG_NOT_FULL), &|s, i, n| {
                    mine(s, i) && n > 0 && n < extent
                })?;
                if n != mtr.read_4(inode.at(FSEG_NOT_FULL_N_USED)) {
                    return Err(format!("segment {id}: {n} pages counted in its extents"));
                }
                for n in 0..fseg_frag_arr_n_slots(srv_page_size()) {
                    let p = mtr.read_4(frag_slot(inode, n));
                    if p != FIL_NULL && !frags.insert(p) {
                        return Err(format!("page {p} belongs to two segments"));
                    }
                }
            }
            addr = flst_get_next_addr(mtr.page(node.b), node.o);
        }
    }
    drop(mtr);
    match seen.iter().position(|s| !s) {
        Some(n) => Err(format!("extent {n} is in no list")),
        None => Ok(()),
    }
}
