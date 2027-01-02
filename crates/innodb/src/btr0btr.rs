// Copyright (c) 1994, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/btr/btr0btr.cc, storage/innobase/include/btr0btr.h,
// storage/innobase/include/btr0btr.ic.
//! The B-tree's shape: making it, splitting, joining and reorganizing its pages.

use std::cmp::Ordering;
use std::sync::atomic::Ordering::Relaxed;

use crate::btr0cur::*;
use crate::data0data::*;
use crate::db0err::*;
use crate::dict0dict::*;
use crate::dict0mem::*;
use crate::fil0fil::*;
use crate::fil0types::*;
use crate::fsp0fsp::*;
use crate::fsp0types::*;
use crate::fut0lst::*;
use crate::gis0rtree::*;
use crate::gis0sea::*;
use crate::ibuf0ibuf::*;
use crate::lock0lock::*;
use crate::lock0prdt::*;
use crate::mach0data::*;
use crate::mtr0log::*;
use crate::mtr0mtr::*;
use crate::mtr0types::*;
use crate::page0cur::*;
use crate::page0page::*;
use crate::page0zip::*;
use crate::rem0cmp::*;
use crate::rem0rec::*;
use crate::sync0rw::*;
use crate::sync0types::*;
use crate::trx0sys::trx_sys;
use crate::univ::*;
use crate::ut0mem::*;

/// `btr_page_reorganize_low`: writes the records anew in key order, without garbage. The caller moves its cursor by the
/// record's number, and counts up the block's modify clock. Returns the page as it was.
/// `None` if the page has a compressed form that it does not fit any more; then it is as it was.
pub fn btr_page_reorganize_low(page: &mut [u8], index: &dict_index_t, log: &mut mlog_t) -> Option<aligned_buf_t> {
    let temp = aligned_copy(page);
    let sizes = |p: &[u8]| (page_get_data_size(p), page_get_max_insert_size_after_reorganize(p, 1));
    let before = sizes(page);
    let none = &mut mlog_t::none();
    page_create(page, page_is_comp(&temp), fil_page_get_type(&temp), none);
    let ok = page_copy_rec_list_end_no_locks(page, &temp, page_get_infimum_offset(&temp), index, none);
    assert!(
        ok && before == sizes(page),
        "page {} does not fit itself",
        page_get_page_id(&temp)
    );
    if index.is_sec_or_ibuf() && page_is_leaf(page) && !index.table.is_temporary() {
        page_set_max_trx_id(page, page_get_max_trx_id(&temp), none);
    }
    if let Some(zip) = log.zip.clone() {
        let level = page_zip_level.load(Relaxed) as u32;
        if !page_zip_compress(&mut zip.lock(), page, index, level, log) {
            page.copy_from_slice(&temp);
            return None;
        }
    } else {
        mlog_open_and_write_index(log, page, index, MLOG_PAGE_REORGANIZE);
    }
    Some(temp)
}

/// Moves the locks of a page whose records [`page_cur_tuple_insert`] has moved by a reorganization.
pub fn btr_zip_move_locks(mtr: &mut mtr_t, b: block_t, index: &dict_index_t) {
    let Some(zip) = mtr.zip(b) else { return };
    let pairs = std::mem::take(&mut zip.lock().reorganized);
    for [old, new] in &pairs {
        mtr.modify_clock_inc(b);
        if !index.table.is_intrinsic() {
            lock_move_reorganized(mtr, b, old, new);
        }
    }
}

/// `page_cur_tuple_insert` with what it means for the block: after record `rec`, which moves along. `None` if there is no room.
pub fn btr_page_cur_tuple_insert(
    mtr: &mut mtr_t,
    b: block_t,
    rec: &mut usize,
    index: &dict_index_t,
    tuple: &dtuple_t,
    buf: &mut Vec<u8>,
    offsets: &mut Offsets,
) -> Option<usize> {
    if index.table.zip_ssize() == 0 {
        if !page_has_room(mtr.page(b), index, rec_get_converted_size(index, tuple)) {
            return None;
        }
        let (page, log) = mtr.page_mut(b);
        return page_cur_tuple_insert(page, *rec, index, tuple, buf, offsets, log);
    }
    let before = mtr.change_mark(b);
    let (page, log) = mtr.page_mut(b);
    let pos = page_rec_get_n_recs_before(page, *rec);
    let inserted = page_cur_tuple_insert(page, *rec, index, tuple, buf, offsets, log);
    *rec = page_rec_get_nth(page, pos);
    btr_zip_move_locks(mtr, b, index);
    if inserted.is_none() {
        mtr.unchanged_since(b, before);
    }
    inserted
}

/// `btr_set_min_rec_mark`: the first record of the leftmost page of a level is smaller than every key.
pub fn btr_set_min_rec_mark(page: &mut [u8], rec: usize, log: &mut mlog_t) {
    let comp = page_is_comp(page);
    let bits = rec_get_info_bits(page, rec, comp);
    rec_set_info_bits(page, rec, comp, bits | REC_INFO_MIN_REC_FLAG);
    let typ = if comp {
        MLOG_COMP_REC_MIN_MARK
    } else {
        MLOG_REC_MIN_MARK
    };
    if let Some(b) = mlog_open(log, page, typ) {
        b.extend_from_slice(&(rec as u16).to_be_bytes());
    }
}

/// `btr_page_reorganize`: the same for a page of a mini-transaction; `rec` goes with its record.
pub fn btr_page_reorganize(mtr: &mut mtr_t, b: block_t, rec: &mut usize, index: &dict_index_t) -> bool {
    let before = mtr.change_mark(b);
    let (page, log) = mtr.page_mut(b);
    let pos = page_rec_get_n_recs_before(page, *rec);
    let Some(old) = btr_page_reorganize_low(page, index, log) else {
        mtr.unchanged_since(b, before);
        return false;
    };
    *rec = page_rec_get_nth(page, pos);
    mtr.modify_clock_inc(b);
    if !index.table.is_intrinsic() {
        lock_move_reorganize_page(mtr, b, &old);
    }
    true
}

/// `btr_root_block_get`
pub fn btr_root_block_get(mtr: &mut mtr_t, index: &dict_index_t, latch: u32) -> DbResult<block_t> {
    let b = mtr.page_get_level(page_id_t::new(index.space, index.page), latch, SYNC_TREE_NODE)?;
    if !fil_page_index_page_check(mtr.page(b)) {
        return Err(dberr_t::DB_INDEX_CORRUPT);
    }
    btr_remember_segs(mtr.page(b), index);
    Ok(b)
}

/// `btr_block_get`
pub fn btr_block_get(mtr: &mut mtr_t, index: &dict_index_t, page_no: page_no_t, latch: u32) -> DbResult<block_t> {
    mtr.page_get_level(page_id_t::new(index.space, page_no), latch, SYNC_TREE_NODE)
}

fn btr_page_type(index: &dict_index_t) -> page_type_t {
    if index.is_spatial() {
        FIL_PAGE_RTREE
    } else if index.typ & DICT_SDI != 0 {
        FIL_PAGE_SDI
    } else {
        FIL_PAGE_INDEX
    }
}

/// Writes bytes of the header into a page with a compressed form, and into that; false if it has none.
fn write_zip_header(page: &mut [u8], at: usize, bytes: &[u8], log: &mut mlog_t) -> bool {
    let Some(zip) = log.zip.clone() else { return false };
    page[at..at + bytes.len()].copy_from_slice(bytes);
    page_zip_write_header(&mut zip.lock(), page, at, bytes.len(), log);
    true
}

pub fn btr_page_set_level(page: &mut [u8], level: usize, log: &mut mlog_t) {
    if write_zip_header(page, PAGE_HEADER + PAGE_LEVEL, &(level as u16).to_be_bytes(), log) {
        return;
    }
    mlog_write_2(page, PAGE_HEADER + PAGE_LEVEL, level, log);
}

pub fn btr_page_set_index_id(page: &mut [u8], id: index_id_t, log: &mut mlog_t) {
    if write_zip_header(page, PAGE_HEADER + PAGE_INDEX_ID, &id.to_be_bytes(), log) {
        return;
    }
    mlog_write_ull(page, PAGE_HEADER + PAGE_INDEX_ID, id, log);
}

fn set_link(mtr: &mut mtr_t, b: block_t, at: usize, page_no: page_no_t) {
    let (page, log) = mtr.page_mut(b);
    if !write_zip_header(page, at, &page_no.to_be_bytes(), log) {
        mlog_write_4(page, at, page_no, log);
    }
}

pub(crate) fn btr_page_set_next(mtr: &mut mtr_t, b: block_t, next: page_no_t) {
    set_link(mtr, b, FIL_PAGE_NEXT, next);
}

pub(crate) fn btr_page_set_prev(mtr: &mut mtr_t, b: block_t, prev: page_no_t) {
    set_link(mtr, b, FIL_PAGE_PREV, prev);
}

/// `btr_page_create`
pub fn btr_page_create(mtr: &mut mtr_t, b: block_t, index: &dict_index_t, level: usize) {
    btr_page_empty(mtr, b, index, level);
    let (page, log) = mtr.page_mut(b);
    btr_page_set_index_id(page, index.id, log);
    if index.is_spatial() {
        page_set_ssn_id(mtr, b, 0);
    }
}

/// `btr_page_empty`
fn btr_page_empty(mtr: &mut mtr_t, b: block_t, index: &dict_index_t, level: usize) {
    let (page, log) = mtr.page_mut(b);
    if let Some(zip) = log.zip.clone() {
        page_create_zip(page, &mut zip.lock(), index, level, 0, btr_page_type(index), log);
    } else {
        page_create(page, index.table.is_comp(), btr_page_type(index), log);
        btr_page_set_level(page, level, log);
    }
    mtr.modify_clock_inc(b);
}

/// Header of the segment that pages of a level belong to. Who has latched the root has remembered it; only without that
/// the root is read.
fn btr_seg_header(index: &dict_index_t, level: usize) -> DbResult<fseg_header_t> {
    if index.state.segs.get().is_none() {
        btr_root_block_get(&mut mtr_t::start(), index, RW_S_LATCH)?;
    }
    Ok(index.state.segs.get().expect("just set")[(level > 0) as usize])
}

/// `root` is the root page.
pub(crate) fn btr_remember_segs(root: &[u8], index: &dict_index_t) {
    index
        .state
        .segs
        .get_or_init(|| [PAGE_BTR_SEG_LEAF, PAGE_BTR_SEG_TOP].map(|seg| fseg_header_read(root, PAGE_HEADER + seg)));
}

/// `btr_page_alloc`: a new page for the tree, not yet an index page
pub fn btr_page_alloc(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    hint: page_no_t,
    direction: u8,
    level: usize,
) -> DbResult<block_t> {
    if index.is_ibuf() {
        return Err(dberr_t::DB_UNSUPPORTED);
    }
    let seg = btr_seg_header(index, level)?;
    let reserved = fil_space_acquire(index.space)?
        .n_reserved_extents
        .load(std::sync::atomic::Ordering::Relaxed)
        > 0;
    let b = fseg_alloc_free_page_general(mtr, seg, hint, direction, reserved)?;
    mtr.dbg_add_level(b, SYNC_TREE_NODE_NEW);
    Ok(b)
}

/// `btr_page_free_low`: `level` 0 for pages of LOBs too
pub fn btr_page_free_low(mtr: &mut mtr_t, index: &dict_index_t, b: block_t, level: usize) -> DbResult<()> {
    if index.is_ibuf() {
        return Err(dberr_t::DB_UNSUPPORTED);
    }
    // Positions remembered in the page are void.
    mtr.modify_clock_inc(b);
    let seg = btr_seg_header(index, level)?;
    fseg_free_page(mtr, seg, mtr.id(b).page_no)
}

/// `btr_page_free`
pub fn btr_page_free(mtr: &mut mtr_t, index: &dict_index_t, b: block_t) -> DbResult<()> {
    btr_page_free_low(mtr, index, b, page_get_level(mtr.page(b)))
}

/// `btr_get_size`: pages of the leaves used (`leaves`), or pages reserved for the whole tree
pub fn btr_get_size(index: &dict_index_t, leaves: bool) -> DbResult<u32> {
    let (leaf, top) = (btr_seg_header(index, 0)?, btr_seg_header(index, 1)?);
    let pool = crate::buf0buf::buf_pool();
    let (n_leaf, n_used) = fseg_n_reserved_pages(&pool, leaf)?;
    Ok(if leaves {
        n_used
    } else {
        n_leaf + fseg_n_reserved_pages(&pool, top)?.0
    })
}

/// `btr_node_ptr_get_child_page_no`: the last field of a node pointer
pub fn btr_node_ptr_get_child_page_no(p: &[u8], rec: usize, offsets: &Offsets) -> page_no_t {
    let (o, len) = offsets.nth_low(offsets.n_fields() - 1);
    debug_assert_eq!(len as usize, REC_NODE_PTR_SIZE);
    mach_read_from_4(p, rec + o)
}

pub(crate) fn btr_node_ptr_set_child_page_no(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    cursor: &btr_cur_t,
    page_no: page_no_t,
) {
    let mut offsets = Offsets::new();
    cursor.get_offsets(mtr, index, &mut offsets);
    let (o, _) = offsets.nth_low(offsets.n_fields() - 1);
    if let Some(zip) = mtr.zip(cursor.block) {
        let (page, log) = mtr.page_mut(cursor.block);
        let size = offsets.data_size();
        return page_zip_write_node_ptr(&mut zip.lock(), page, cursor.rec, size, page_no, log);
    }
    mtr.write_4(ptr_t::new(cursor.block, cursor.rec + o), page_no);
}

/// `btr_page_get_father`: the pointer to page `b`. The pages above have to be latched already where they will change.
fn btr_page_get_father(mtr: &mut mtr_t, index: &dict_index_t, b: block_t) -> DbResult<btr_cur_t> {
    if index.is_spatial() {
        return rtr_page_get_father_block(mtr, index, b);
    }
    let page = mtr.page(b);
    let rec = page_rec_get_next(page, page_get_infimum_offset(page));
    btr_page_get_father_node_ptr(mtr, index, b, rec, BTR_CONT_MODIFY_TREE)
}

/// `btr_page_get_father_node_ptr_func`: the pointer to the page of record `rec`
fn btr_page_get_father_node_ptr(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    b: block_t,
    rec: usize,
    latch_mode: u32,
) -> DbResult<btr_cur_t> {
    let page = mtr.page(b);
    if !page_rec_is_user_rec(rec) {
        return Err(dberr_t::DB_INDEX_CORRUPT);
    }
    let (level, page_no) = (page_get_level(page), mtr.id(b).page_no);
    let tuple = dict_index_build_node_ptr(index, page, rec, 0, level);
    let mut cursor = btr_cur_t::default();
    btr_cur_search_to_nth_level(mtr, index, level + 1, &tuple, PAGE_CUR_LE, latch_mode, &mut cursor)?;
    let mut offsets = Offsets::new();
    if page_rec_is_user_rec(cursor.rec) {
        cursor.get_offsets(mtr, index, &mut offsets);
        if btr_node_ptr_get_child_page_no(mtr.page(cursor.block), cursor.rec, &offsets) == page_no {
            return Ok(cursor);
        }
    }
    Err(dberr_t::DB_INDEX_CORRUPT)
}

/// `BTR_FREED_INDEX_ID`: in the root of a tree that is gone
const BTR_FREED_INDEX_ID: index_id_t = 0;
const IBUF_HEADER: usize = PAGE_DATA;
const IBUF_TREE_SEG_HEADER: usize = 0;

/// `btr_create`: a tree of one empty page. `index`: in a compressed tablespace what the index will be. Returns the number of the root page.
pub fn btr_create(
    mtr: &mut mtr_t,
    typ: u32,
    space: space_id_t,
    index_id: index_id_t,
    comp: bool,
    index: Option<&dict_index_t>,
) -> DbResult<page_no_t> {
    let b = if typ & DICT_IBUF != 0 {
        let header = fseg_create_general(mtr, space, None, IBUF_HEADER + IBUF_TREE_SEG_HEADER, false)?;
        let seg = fseg_header_read(mtr.page(header), IBUF_HEADER + IBUF_TREE_SEG_HEADER);
        let b = fseg_alloc_free_page_general(mtr, seg, FSP_IBUF_TREE_ROOT_PAGE_NO, FSP_UP, false)?;
        debug_assert_eq!(mtr.id(b).page_no, FSP_IBUF_TREE_ROOT_PAGE_NO);
        flst_init(mtr, ptr_t::new(b, PAGE_HEADER + PAGE_BTR_IBUF_FREE_LIST));
        b
    } else {
        let b = fseg_create_general(mtr, space, None, PAGE_HEADER + PAGE_BTR_SEG_TOP, false)?;
        mtr.dbg_add_level(b, SYNC_TREE_NODE_NEW);
        let leaf = ptr_t::new(b, PAGE_HEADER + PAGE_BTR_SEG_LEAF);
        if let Err(e) = fseg_create_general(mtr, space, Some(leaf), 0, false) {
            let top = fseg_header_read(mtr.page(b), PAGE_HEADER + PAGE_BTR_SEG_TOP);
            while !fseg_free_step(mtr, top)? {}
            return Err(e);
        }
        b
    };
    let page_type = if typ & DICT_SPATIAL != 0 {
        FIL_PAGE_RTREE
    } else if typ & DICT_SDI != 0 {
        FIL_PAGE_SDI
    } else {
        FIL_PAGE_INDEX
    };
    let (page, log) = mtr.page_mut(b);
    match (log.zip.clone(), index) {
        (Some(zip), Some(index)) => page_create_zip(page, &mut zip.lock(), index, 0, 0, page_type, log),
        (Some(_), None) => return Err(dberr_t::DB_UNSUPPORTED),
        (None, _) => {
            page_create(page, comp, page_type, log);
            btr_page_set_level(page, 0, log);
        }
    }
    btr_page_set_index_id(page, index_id, log);
    btr_page_set_next(mtr, b, FIL_NULL);
    btr_page_set_prev(mtr, b, FIL_NULL);
    mtr.modify_clock_inc(b);
    let id = mtr.id(b);
    if typ & DICT_CLUSTERED == 0 && !fsp_is_system_temporary(space) {
        ibuf_reset_free_bits(id)?;
    }
    Ok(id.page_no)
}

/// `btr_free_but_not_root`: in mini-transactions of its own, so that none is too large.
fn btr_free_but_not_root(root: page_no_t, leaf: fseg_header_t, top: fseg_header_t, temporary: bool) -> DbResult<()> {
    let mut mtr = mtr_t::start_for(temporary);
    while !fseg_free_step(&mut mtr, leaf)? {
        mtr.restart();
    }
    mtr.restart();
    while !fseg_free_step_not_header(&mut mtr, top, root)? {
        mtr.restart();
    }
    Ok(())
}

/// `btr_free_if_exists`: frees the tree if page `root` still is the root of index `index_id`. The caller sees to it that
/// nobody uses the tree.
pub fn btr_free_if_exists(root: page_id_t, index_id: index_id_t, temporary: bool) -> DbResult<()> {
    let mut mtr = mtr_t::start_for(temporary);
    let b = mtr.page_get(root, RW_S_LATCH)?;
    let page = mtr.page(b);
    if !fil_page_index_page_check(page) || page_get_index_id(page) != index_id {
        return Ok(());
    }
    let header = |seg| fseg_header_read(page, PAGE_HEADER + seg);
    let (leaf, top) = (header(PAGE_BTR_SEG_LEAF), header(PAGE_BTR_SEG_TOP));
    mtr.commit();
    btr_free_but_not_root(root.page_no, leaf, top, temporary)?;
    let mut mtr = mtr_t::start_for(temporary);
    let b = mtr.page_get(root, RW_X_LATCH)?;
    while !fseg_free_step(&mut mtr, top)? {}
    let (page, log) = mtr.page_mut(b);
    btr_page_set_index_id(page, BTR_FREED_INDEX_ID, log);
    Ok(())
}

/// `btr_insert_on_non_leaf_level`
pub fn btr_insert_on_non_leaf_level(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    level: usize,
    mut tuple: dtuple_t,
) -> DbResult<()> {
    let mut cursor = btr_cur_t::default();
    btr_cur_search_to_nth_level(
        mtr,
        index,
        level,
        &tuple,
        PAGE_CUR_LE,
        BTR_CONT_MODIFY_TREE,
        &mut cursor,
    )?;
    let flags = BTR_NO_LOCKING_FLAG | BTR_KEEP_SYS_FLAG | BTR_NO_UNDO_LOG_FLAG;
    let mut offsets = Offsets::new();
    match btr_cur_optimistic_insert(mtr, flags, index, &mut cursor, &mut offsets, &mut tuple, None) {
        Err(dberr_t::DB_FAIL) => {
            btr_cur_pessimistic_insert(mtr, flags, index, &mut cursor, &mut offsets, &mut tuple, None).map(|_| ())
        }
        r => r.map(|_| ()),
    }
}

/// `btr_root_raise_and_insert`: gives the root's records to a new page below it, which is then split.
pub fn btr_root_raise_and_insert(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    cursor: &mut btr_cur_t,
    offsets: &mut Offsets,
    tuple: &dtuple_t,
) -> DbResult<usize> {
    let root = cursor.block;
    let level = page_get_level(mtr.page(root));
    let new = btr_page_alloc(mtr, index, 0, FSP_NO_DIR, level)?;
    btr_page_create(mtr, new, index, level);
    btr_page_set_next(mtr, new, FIL_NULL);
    btr_page_set_prev(mtr, new, FIL_NULL);
    let infimum = page_get_infimum_offset(mtr.page(root));
    if btr_copy_rec_list_end(mtr, new, root, infimum, index).is_none() {
        btr_zip_copy_recs(mtr, new, root, index);
        lock_move_rec_list_end(mtr, new, root, infimum);
    }
    if !index.table.is_intrinsic() {
        lock_update_root_raise(mtr, new, root);
    }
    if index.is_spatial() {
        lock_prdt_rec_move(mtr.id(new), mtr.id(root));
    }
    let page = mtr.page(new);
    let rec = page_rec_get_next(page, page_get_infimum_offset(page));
    let new_no = mtr.id(new).page_no;
    let mut node_ptr = if index.is_spatial() {
        let info_bits = rec_get_info_bits(page, rec, page_is_comp(page));
        rtr_index_build_node_ptr(index, &rtr_page_cal_mbr(page, index), info_bits, new_no)
    } else {
        dict_index_build_node_ptr(index, page, rec, new_no, level)
    };
    // The first pointer of a level is smaller than every key.
    node_ptr.info_bits |= REC_INFO_MIN_REC_FLAG;
    btr_page_empty(mtr, root, index, level + 1);
    btr_page_set_next(mtr, root, FIL_NULL);
    btr_page_set_prev(mtr, root, FIL_NULL);
    let mut first = page_get_infimum_offset(mtr.page(root));
    btr_page_cur_tuple_insert(mtr, root, &mut first, index, &node_ptr, &mut Vec::new(), offsets)
        .expect("room in an empty page");
    if !index.is_clustered() && !index.table.is_temporary() && level == 0 {
        ibuf_reset_free_bits(mtr.id(new))?;
    }
    cursor.block = new;
    cursor.rec = page_cur_search(mtr.page(new), index, tuple, PAGE_CUR_LE);
    btr_page_split_and_insert(mtr, index, cursor, offsets, tuple)
}

/// `btr_page_get_split_rec_to_left`: where to split if records come in falling order: the first record of the right half
pub fn btr_page_get_split_rec_to_left(page: &[u8], insert_point: usize) -> Option<usize> {
    if page_header_get_field(page, PAGE_LAST_INSERT) != page_rec_get_next(page, insert_point) {
        return None;
    }
    let infimum = page_get_infimum_offset(page);
    // The record before the new one goes to the right half too, so that both halves have some.
    Some(
        if infimum != insert_point && page_rec_get_next(page, infimum) != insert_point {
            insert_point
        } else {
            page_rec_get_next(page, insert_point)
        },
    )
}

/// `btr_page_get_split_rec_to_right`: the same for rising order; `Some(None)`: the new record alone goes right.
pub fn btr_page_get_split_rec_to_right(page: &[u8], insert_point: usize) -> Option<Option<usize>> {
    if page_header_get_field(page, PAGE_LAST_INSERT) != insert_point {
        return None;
    }
    let next = page_rec_get_next(page, insert_point);
    if page_rec_is_supremum(next) {
        return Some(None);
    }
    // One record stays behind the new one, for the next of the same row of keys to be inserted before it.
    let next_next = page_rec_get_next(page, next);
    Some((!page_rec_is_supremum(next_next)).then_some(next_next))
}

/// `btr_page_get_split_rec`: where the halves are about equal, with the new record. `None`: it begins the right half.
fn btr_page_get_split_rec(page: &[u8], index: &dict_index_t, ins_rec: usize, tuple: &dtuple_t) -> Option<usize> {
    let insert_size = rec_get_converted_size(index, tuple);
    let mut free_space = page_get_free_space_of_empty(page.len(), page_is_comp(page));
    if index.table.zip_size() != 0 {
        free_space = free_space.min(page_zip_empty_size(index.n_fields, index.table.zip_size()));
    }
    let total_data = page_get_data_size(page) + insert_size;
    let total_space = total_data + page_dir_calc_reserved_space(page_get_n_recs(page) + 1);
    let (mut n, mut incl_data) = (0, 0);
    let mut rec = Some(page_get_infimum_offset(page));
    let mut offsets = Offsets::new();
    loop {
        rec = match rec {
            Some(r) if r == ins_rec => None,
            None => Some(page_rec_get_next(page, ins_rec)),
            Some(r) => Some(page_rec_get_next(page, r)),
        };
        incl_data += match rec {
            None => insert_size,
            Some(r) => {
                rec_get_offsets(page, r, index, &mut offsets, ULINT_UNDEFINED);
                offsets.size()
            }
        };
        n += 1;
        if incl_data + page_dir_calc_reserved_space(n) >= total_space / 2 {
            break;
        }
    }
    if incl_data + page_dir_calc_reserved_space(n) <= free_space {
        // The record in the middle stays left.
        let next = match rec {
            Some(r) if r == ins_rec => return None,
            None => page_rec_get_next(page, ins_rec),
            Some(r) => page_rec_get_next(page, r),
        };
        if !page_rec_is_supremum(next) {
            return Some(next);
        }
    }
    rec
}

/// `btr_page_insert_fits`: whether the new record fits its half
fn btr_page_insert_fits(
    page: &[u8],
    index: &dict_index_t,
    cursor_rec: usize,
    split_rec: Option<usize>,
    tuple: &dtuple_t,
) -> bool {
    let free_space = page_get_free_space_of_empty(page.len(), page_is_comp(page));
    let mut total_data = page_get_data_size(page) + rec_get_converted_size(index, tuple);
    let mut total_n_recs = page_get_n_recs(page) + 1;
    let mut offsets = Offsets::new();
    let first = page_rec_get_next(page, page_get_infimum_offset(page));
    // The records that go to the other half
    let (mut rec, end) = match split_rec {
        None => (first, page_rec_get_next(page, cursor_rec)),
        Some(s) => {
            rec_get_offsets(page, s, index, &mut offsets, tuple.n_fields_cmp);
            if cmp_dtuple_rec(tuple, page, s, index, &offsets).is_ge() {
                (first, s)
            } else {
                (s, page_get_supremum_offset(page))
            }
        }
    };
    loop {
        if total_data + page_dir_calc_reserved_space(total_n_recs) <= free_space {
            return true;
        }
        if rec == end {
            return false;
        }
        rec_get_offsets(page, rec, index, &mut offsets, ULINT_UNDEFINED);
        total_data -= offsets.size();
        total_n_recs -= 1;
        rec = page_rec_get_next(page, rec);
    }
}

/// `page_copy_rec_list_end` with the locks; returns the first record of the new page before (`orig_succ`).
/// `None` if the compressed form of the page has no room; nothing is changed then.
fn btr_copy_rec_list_end(mtr: &mut mtr_t, new: block_t, b: block_t, rec: usize, index: &dict_index_t) -> Option<usize> {
    let before = mtr.change_mark(new);
    let (page, new_page, log) = mtr.pages(b, new);
    let orig_succ = page_rec_get_next(new_page, page_get_infimum_offset(new_page));
    let pos = page_rec_get_n_recs_before(new_page, orig_succ);
    let n_before = page_get_n_recs(new_page);
    let done = page_copy_rec_list_end(new_page, page, rec, index, log);
    let n_moved = page_get_n_recs(new_page) - n_before;
    let orig_succ = if log.zip.is_some() && done {
        page_rec_get_nth(new_page, pos + n_moved)
    } else {
        orig_succ
    };
    if !done {
        mtr.unchanged_since(new, before);
        return None;
    }
    btr_zip_move_locks(mtr, new, index);
    if !index.table.is_intrinsic() {
        lock_move_rec_list_end(mtr, new, b, rec);
    }
    Some(orig_succ)
}

/// `page_zip_copy_recs`: all records of page `b`, byte for byte, when they cannot be compressed in another way
fn btr_zip_copy_recs(mtr: &mut mtr_t, new: block_t, b: block_t, index: &dict_index_t) {
    let src = mtr
        .zip(b)
        .expect("only a compressed page has no room for what it should have");
    let (page, new_page, log) = mtr.pages(b, new);
    let zip = log.zip.clone().expect("both are compressed");
    page_zip_copy_recs(&mut zip.lock(), new_page, &src.lock(), page, index, log);
}

/// `page_copy_rec_list_start` with the locks; returns the last record of the new page before (`orig_pred`).
fn btr_copy_rec_list_start(
    mtr: &mut mtr_t,
    new: block_t,
    b: block_t,
    rec: usize,
    index: &dict_index_t,
) -> Option<usize> {
    let before = mtr.change_mark(new);
    let (page, new_page, log) = mtr.pages(b, new);
    let n_before = page_get_n_recs(new_page);
    if !page_copy_rec_list_start(new_page, page, rec, index, log) {
        mtr.unchanged_since(new, before);
        return None;
    }
    let orig_pred = page_rec_get_nth(new_page, n_before);
    btr_zip_move_locks(mtr, new, index);
    if !index.table.is_intrinsic() {
        lock_move_rec_list_start(mtr, new, b, rec, orig_pred);
    }
    Some(orig_pred)
}

/// `btr_attach_half_pages`: `new` becomes a neighbour of `b` on its level, and gets a pointer above. `upper_ptr` is the
/// pointer to the right one of the two.
fn btr_attach_half_pages(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    b: block_t,
    upper_ptr: dtuple_t,
    new: block_t,
    direction: u8,
) -> DbResult<()> {
    let down = direction == FSP_DOWN;
    let (page_no, new_no) = (mtr.id(b).page_no, mtr.id(new).page_no);
    let page = mtr.page(b);
    let (level, prev, next) = (page_get_level(page), btr_page_get_prev(page), btr_page_get_next(page));
    let (lower, upper, lower_no, upper_no) = if down {
        (new, b, new_no, page_no)
    } else {
        (b, new, page_no, new_no)
    };
    if down {
        // The pointer of the old page is now that of the new one, which has the smaller keys.
        let father = btr_page_get_father(mtr, index, b)?;
        btr_node_ptr_set_child_page_no(mtr, index, &father, new_no);
    }
    let outer_no = if down { prev } else { next };
    let outer = match outer_no {
        FIL_NULL => None,
        n => Some(btr_block_get(mtr, index, n, RW_X_LATCH)?),
    };
    btr_insert_on_non_leaf_level(mtr, index, level + 1, upper_ptr)?;
    if let Some(o) = outer {
        if down {
            btr_page_set_next(mtr, o, lower_no);
        } else {
            btr_page_set_prev(mtr, o, upper_no);
        }
    }
    if down {
        btr_page_set_prev(mtr, lower, prev);
    }
    btr_page_set_next(mtr, lower, upper_no);
    btr_page_set_prev(mtr, upper, lower_no);
    if !down {
        btr_page_set_next(mtr, upper, next);
    }
    Ok(())
}

/// `btr_page_tuple_smaller`: whether `tuple` is smaller than every record of the page
fn btr_page_tuple_smaller(page: &[u8], index: &dict_index_t, tuple: &dtuple_t) -> bool {
    let first = page_rec_get_next(page, page_get_infimum_offset(page));
    let mut offsets = Offsets::new();
    rec_get_offsets(page, first, index, &mut offsets, tuple.n_fields_cmp);
    cmp_dtuple_rec(tuple, page, first, index, &offsets) == Ordering::Less
}

/// `btr_insert_into_right_sibling`: a record that would be the last of its page goes to the next one if there is room.
fn btr_insert_into_right_sibling(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    cursor: &mut btr_cur_t,
    offsets: &mut Offsets,
    tuple: &dtuple_t,
) -> DbResult<Option<usize>> {
    let b = cursor.block;
    let page = mtr.page(b);
    let next_no = btr_page_get_next(page);
    if next_no == FIL_NULL || !page_rec_is_supremum(page_rec_get_next(page, cursor.rec)) {
        return Ok(None);
    }
    let next = btr_block_get(mtr, index, next_no, RW_X_LATCH)?;
    let mut father = btr_page_get_father(mtr, index, next)?;
    let page = mtr.page(next);
    let (leaf, level) = (page_is_leaf(page), page_get_level(page));
    let mut after = page_cur_search(page, index, tuple, PAGE_CUR_LE);
    let max_size = page_get_max_insert_size_after_reorganize(page, 1);
    if !index.table.is_intrinsic() {
        lock_update_split_point(mtr, next, b);
    }
    let inserted = btr_page_cur_tuple_insert(mtr, next, &mut after, index, tuple, &mut Vec::new(), offsets);
    let Some(rec) = inserted else {
        if leaf && index.table.zip_ssize() != 0 && !index.is_clustered() && !index.table.is_temporary() {
            ibuf_reset_free_bits(mtr.id(next))?;
        }
        return Ok(None);
    };
    (cursor.block, cursor.rec) = (next, after);
    // The record is the first of its page now: the pointer to the page has to be its key.
    if !btr_cur_pessimistic_delete(mtr, true, index, &mut father, BTR_CREATE_FLAG, false)? {
        btr_cur_compress_if_useful(mtr, index, &mut father, false)?;
    }
    let node_ptr = dict_index_build_node_ptr(index, mtr.page(next), rec, next_no, level);
    btr_insert_on_non_leaf_level(mtr, index, level + 1, node_ptr)?;
    if leaf && !index.is_clustered() && !index.table.is_temporary() {
        if index.table.zip_ssize() != 0 {
            ibuf_update_free_bits_zip(mtr, next)?;
        } else {
            ibuf_update_free_bits_if_full(mtr, next, max_size, offsets.size() + PAGE_DIR_SLOT_SIZE)?;
        }
    }
    Ok(Some(rec))
}

/// `btr_page_split_and_insert`: splits the page and inserts `tuple` in one of the halves. The cursor ends on the record
/// before the new one, which is returned.
pub fn btr_page_split_and_insert(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    cursor: &mut btr_cur_t,
    offsets: &mut Offsets,
    tuple: &dtuple_t,
) -> DbResult<usize> {
    if index.is_spatial() {
        return rtr_page_split_and_insert(mtr, index, cursor, offsets, tuple);
    }
    let sec = !index.is_clustered() && !index.table.is_temporary();
    let locks = !index.table.is_intrinsic();
    let mut n_iterations = 0;
    loop {
        // Not after a split, as MySQL does: the pages above were latched for new pointers only, and the one that goes
        // here could make its page so empty that a level higher changes too.
        if n_iterations == 0
            && let Some(rec) = btr_insert_into_right_sibling(mtr, index, cursor, offsets, tuple)?
        {
            return Ok(rec);
        }
        let b = cursor.block;
        let page = mtr.page(b);
        let page_no = mtr.id(b).page_no;
        let level = page_get_level(page);
        let mut insert_left = false;
        let (mut direction, mut hint) = (FSP_UP, page_no + 1);
        let zip = index.table.zip_ssize() != 0;
        // 1. Where to split. `None`: at the new record, which goes left if `insert_left`.
        let mut split_rec = if n_iterations > 0 {
            let r = btr_page_get_split_rec(page, index, cursor.rec, tuple);
            insert_left = r.is_none() && btr_page_tuple_smaller(page, index, tuple);
            r
        } else if let Some(r) = btr_page_get_split_rec_to_right(page, cursor.rec) {
            r
        } else if let Some(r) = btr_page_get_split_rec_to_left(page, cursor.rec) {
            (direction, hint) = (FSP_DOWN, page_no.wrapping_sub(1));
            Some(r)
        } else if page_get_n_recs(page) > 1 {
            Some(page_get_middle_rec(page))
        } else if btr_page_tuple_smaller(page, index, tuple) {
            Some(page_rec_get_next(page, page_get_infimum_offset(page)))
        } else {
            None
        };
        // 2. The new page
        let new = btr_page_alloc(mtr, index, hint, direction, level)?;
        btr_page_create(mtr, new, index, level);
        // 3. The first record of the upper half, and the first or last to be moved
        let page = mtr.page(b);
        let upper_no = if direction == FSP_DOWN {
            page_no
        } else {
            mtr.id(new).page_no
        };
        let first_rec = |r| dict_index_build_node_ptr(index, page, r, upper_no, level);
        if let Some(s) = split_rec {
            rec_get_offsets(page, s, index, offsets, tuple.n_fields_cmp);
            insert_left = cmp_dtuple_rec(tuple, page, s, index, offsets).is_lt();
            if !insert_left && zip && n_iterations > 0 {
                split_rec = None;
            }
        }
        let (upper_ptr, move_limit) = match split_rec {
            Some(s) => (first_rec(s), s),
            None if insert_left => (
                first_rec(page_rec_get_next(page, page_get_infimum_offset(page))),
                page_rec_get_next(page, cursor.rec),
            ),
            None => {
                let mut buf = vec![0; rec_get_converted_size(index, tuple)];
                let r = rec_convert_dtuple_to_rec(&mut buf, index, tuple);
                (
                    dict_index_build_node_ptr(index, &buf, r, upper_no, level),
                    page_rec_get_next(page, cursor.rec),
                )
            }
        };
        // 4. The levels above and the neighbours
        btr_attach_half_pages(mtr, index, b, upper_ptr, new, direction)?;
        if level == 0 && locks && !zip && btr_page_insert_fits(mtr.page(b), index, cursor.rec, split_rec, tuple) {
            // Nothing above changes any more.
            mtr.release_index_lock(index);
        }
        // 5. The records
        let (left, right) = if direction == FSP_DOWN {
            if btr_copy_rec_list_start(mtr, new, b, move_limit, index).is_none() {
                btr_zip_copy_recs(mtr, new, b, index);
                let (page, log) = mtr.page_mut(new);
                page_delete_rec_list_end(page, move_limit, index, false, log);
                if locks {
                    lock_move_rec_list_start(mtr, new, b, move_limit, PAGE_NEW_INFIMUM);
                }
            }
            let (page, log) = mtr.page_mut(b);
            page_delete_rec_list_start(page, move_limit, index, false, log);
            if locks {
                lock_update_split_left(mtr, b, new);
            }
            (new, b)
        } else {
            if btr_copy_rec_list_end(mtr, new, b, move_limit, index).is_none() {
                btr_zip_copy_recs(mtr, new, b, index);
                let (page, log) = mtr.page_mut(new);
                page_delete_rec_list_start(page, move_limit, index, false, log);
                if locks {
                    lock_move_rec_list_end(mtr, new, b, move_limit);
                }
            }
            let (page, log) = mtr.page_mut(b);
            page_delete_rec_list_end(page, move_limit, index, false, log);
            if locks {
                lock_update_split_right(mtr, new, b);
            }
            (b, new)
        };
        mtr.modify_clock_inc(b);
        // 6. The new one
        cursor.block = if insert_left { left } else { right };
        cursor.rec = page_cur_search(mtr.page(cursor.block), index, tuple, PAGE_CUR_LE);
        for reorganized in [false, true] {
            if reorganized && (zip || !btr_page_reorganize(mtr, cursor.block, &mut cursor.rec, index)) {
                break;
            }
            let (b, buf) = (cursor.block, &mut Vec::new());
            if let Some(rec) = btr_page_cur_tuple_insert(mtr, b, &mut cursor.rec, index, tuple, buf, offsets) {
                if sec && level == 0 {
                    ibuf_update_free_bits_for_two_pages_low(mtr, left, right)?;
                }
                return Ok(rec);
            }
        }
        if sec && level == 0 {
            ibuf_reset_free_bits(mtr.id(new))?;
            ibuf_reset_free_bits(mtr.id(b))?;
        }
        n_iterations += 1;
        assert!(
            n_iterations < 2 || page_get_n_recs(mtr.page(b)) > 0,
            "a page that cannot be split"
        );
    }
}

pub(crate) fn btr_level_list_remove(mtr: &mut mtr_t, index: &dict_index_t, b: block_t) -> DbResult<()> {
    let page = mtr.page(b);
    let (prev, next) = (btr_page_get_prev(page), btr_page_get_next(page));
    if prev != FIL_NULL {
        let p = btr_block_get(mtr, index, prev, RW_X_LATCH)?;
        btr_page_set_next(mtr, p, next);
    }
    if next != FIL_NULL {
        let n = btr_block_get(mtr, index, next, RW_X_LATCH)?;
        btr_page_set_prev(mtr, n, prev);
    }
    Ok(())
}

/// `btr_unset_min_rec_mark`
pub fn btr_unset_min_rec_mark(page: &mut [u8], rec: usize, log: &mut mlog_t) {
    let comp = page_is_comp(page);
    let o = rec
        - if comp {
            REC_N_NEW_EXTRA_BYTES
        } else {
            REC_N_OLD_EXTRA_BYTES
        };
    let bits = page[o] & !REC_INFO_MIN_REC_FLAG;
    mlog_write_1(page, o, bits as usize, log);
}

/// `btr_node_ptr_delete`: the pointer to page `b`
pub fn btr_node_ptr_delete(mtr: &mut mtr_t, index: &dict_index_t, b: block_t) -> DbResult<()> {
    let mut cursor = btr_page_get_father(mtr, index, b)?;
    if !btr_cur_pessimistic_delete(mtr, true, index, &mut cursor, BTR_CREATE_FLAG, false)? {
        btr_cur_compress_if_useful(mtr, index, &mut cursor, false)?;
    }
    Ok(())
}

/// `btr_lift_page_up`: the only page of a level takes the place of its father. Returns the page its records are in.
fn btr_lift_page_up(mtr: &mut mtr_t, index: &dict_index_t, orig: block_t) -> DbResult<block_t> {
    let mut b = orig;
    let mut father = btr_page_get_father(mtr, index, b)?.block;
    let mut page_level = page_get_level(mtr.page(b));
    // The pages from the father's father up to the root, one on each level
    let mut blocks = Vec::new();
    let mut top = father;
    while mtr.id(top).page_no != index.page {
        top = btr_page_get_father(mtr, index, top)?.block;
        blocks.push(top);
        if blocks.len() > BTR_MAX_LEVELS {
            return Err(dberr_t::DB_INDEX_CORRUPT);
        }
    }
    // Leaves stay in their segment: then the father is lifted instead.
    let lift_father_up = !blocks.is_empty() && page_level == 0;
    if lift_father_up {
        b = father;
        page_level = page_get_level(mtr.page(b));
        father = blocks[0];
    }
    btr_page_empty(mtr, father, index, page_level);
    let infimum = page_get_infimum_offset(mtr.page(b));
    if btr_copy_rec_list_end(mtr, father, b, infimum, index).is_none() {
        btr_zip_copy_recs(mtr, father, b, index);
        lock_move_rec_list_end(mtr, father, b, infimum);
    }
    if !index.table.is_intrinsic() {
        lock_update_copy_and_discard(mtr, father, b);
    }
    if index.is_spatial() {
        lock_prdt_rec_move(mtr.id(father), mtr.id(b));
        rtr_check_discard_page(index, mtr.id(b));
    }
    for (i, &up) in blocks[lift_father_up as usize..].iter().enumerate() {
        let (page, log) = mtr.page_mut(up);
        btr_page_set_level(page, page_level + 1 + i, log);
    }
    btr_page_free(mtr, index, b)?;
    if !index.is_clustered() && !index.table.is_temporary() && page_is_leaf(mtr.page(father)) {
        ibuf_reset_free_bits(mtr.id(father))?;
    }
    Ok(if lift_father_up { orig } else { father })
}

/// `btr_can_merge_with_page`: the neighbour, if it has room for all records of `b`
pub(crate) fn btr_can_merge_with_page(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    b: block_t,
    page_no: page_no_t,
) -> DbResult<Option<block_t>> {
    if page_no == FIL_NULL {
        return Ok(None);
    }
    let m = btr_block_get(mtr, index, page_no, RW_X_LATCH)?;
    let (page, mpage) = (mtr.page(b), mtr.page(m));
    let (n_recs, data_size) = (page_get_n_recs(page), page_get_data_size(page));
    if data_size > page_get_max_insert_size_after_reorganize(mpage, n_recs) {
        return Ok(None);
    }
    if index.table.zip_ssize() != 0
        && page_is_leaf(mpage)
        && page_get_data_size(mpage) + data_size >= dict_index_zip_pad_optimal_page_size(index)
    {
        return Ok(None);
    }
    if data_size > page_get_max_insert_size(mpage, n_recs) {
        let mut rec = page_get_infimum_offset(mpage);
        if !btr_page_reorganize(mtr, m, &mut rec, index) {
            return Ok(None);
        }
        if data_size > page_get_max_insert_size(mtr.page(m), n_recs) {
            return Ok(None);
        }
    }
    Ok(Some(m))
}

/// `btr_compress`: joins the page with its left or right neighbour, or lifts it up if it has none. With `adjust` the
/// cursor stays on its record. False if no neighbour has room.
pub fn btr_compress(mtr: &mut mtr_t, index: &dict_index_t, cursor: &mut btr_cur_t, adjust: bool) -> DbResult<bool> {
    let b = cursor.block;
    let page = mtr.page(b);
    let (left_no, right_no) = (btr_page_get_prev(page), btr_page_get_next(page));
    let (leaf, locks) = (page_is_leaf(page), !index.table.is_intrinsic());
    let mut nth_rec = if adjust {
        page_rec_get_n_recs_before(page, cursor.rec)
    } else {
        0
    };
    let father = btr_page_get_father(mtr, index, b)?;
    let merge = if left_no == FIL_NULL && right_no == FIL_NULL {
        let up = mtr.id(father.block).page_no;
        if index.is_spatial() && up != index.page && rtr_page_is_wanted(index, up) {
            return Ok(false);
        }
        btr_lift_page_up(mtr, index, b)?
    } else {
        let merge = if index.is_spatial() {
            debug_assert!(!adjust, "no value of an R-tree is stored externally");
            match rtr_compress(mtr, index, b, &father)? {
                Some(m) => m,
                None => return Ok(false),
            }
        } else if let Some(m) = btr_can_merge_with_page(mtr, index, b, left_no)? {
            let supremum = page_get_supremum_offset(mtr.page(b));
            let Some(orig_pred) = btr_copy_rec_list_start(mtr, m, b, supremum, index) else {
                return Ok(false);
            };
            btr_level_list_remove(mtr, index, b)?;
            btr_node_ptr_delete(mtr, index, b)?;
            if locks {
                lock_update_merge_left(mtr, m, orig_pred, b);
            }
            if adjust {
                nth_rec += page_rec_get_n_recs_before(mtr.page(m), orig_pred);
            }
            m
        } else if let Some(m) = btr_can_merge_with_page(mtr, index, b, right_no)? {
            let mut cursor2 = btr_page_get_father(mtr, index, m)?;
            let infimum = page_get_infimum_offset(mtr.page(b));
            let before = mtr.change_mark(m);
            if left_no == FIL_NULL && index.table.zip_ssize() != 0 {
                // The page is compressed as what it will be: the first of its level. If that fails it is made from the old one again.
                mtr.page_mut(m).0[FIL_PAGE_PREV..FIL_PAGE_PREV + 4].fill(0xff);
            }
            let Some(orig_succ) = btr_copy_rec_list_end(mtr, m, b, infimum, index) else {
                mtr.unchanged_since(m, before);
                return Ok(false);
            };
            btr_level_list_remove(mtr, index, b)?;
            // The pointer of the page that goes is that of the joined one; the other one's goes.
            btr_node_ptr_set_child_page_no(mtr, index, &father, right_no);
            if !btr_cur_pessimistic_delete(mtr, true, index, &mut cursor2, BTR_CREATE_FLAG, false)? {
                btr_cur_compress_if_useful(mtr, index, &mut cursor2, false)?;
            }
            if locks {
                lock_update_merge_right(mtr, m, orig_succ, b);
            }
            m
        } else {
            return Ok(false);
        };
        if leaf && !index.is_clustered() && !index.table.is_temporary() {
            // How much room there was does not matter: the bits may only go down here.
            ibuf_update_free_bits_if_full(mtr, merge, srv_page_size(), usize::MAX)?;
        }
        btr_page_free(mtr, index, b)?;
        merge
    };
    if adjust {
        cursor.block = merge;
        cursor.rec = page_rec_get_nth(mtr.page(merge), nth_rec);
    }
    Ok(true)
}

/// `btr_discard_only_page_on_level`: the tree becomes empty.
fn btr_discard_only_page_on_level(mtr: &mut mtr_t, index: &dict_index_t, mut b: block_t) -> DbResult<()> {
    let max_trx_id = page_get_max_trx_id(mtr.page(b));
    while mtr.id(b).page_no != index.page {
        if page_get_n_recs(mtr.page(b)) != 1 {
            return Err(dberr_t::DB_INDEX_CORRUPT);
        }
        let father = btr_page_get_father(mtr, index, b)?.block;
        if !index.table.is_intrinsic() {
            lock_update_discard(mtr, father, PAGE_HEAP_NO_SUPREMUM, b);
        }
        if index.is_spatial() {
            rtr_check_discard_page(index, mtr.id(b));
        }
        btr_page_free(mtr, index, b)?;
        b = father;
    }
    btr_page_empty(mtr, b, index, 0);
    if !index.is_clustered() && !index.table.is_temporary() {
        ibuf_reset_free_bits(mtr.id(b))?;
        let (page, log) = mtr.page_mut(b);
        page_set_max_trx_id(page, max_trx_id, log);
    }
    Ok(())
}

/// `btr_discard_page`: takes a page with its last record out of the tree.
pub fn btr_discard_page(mtr: &mut mtr_t, index: &dict_index_t, b: block_t) -> DbResult<()> {
    let page = mtr.page(b);
    let (left, right) = (btr_page_get_prev(page), btr_page_get_next(page));
    let leaf = page_is_leaf(page);
    let merge = match (left, right) {
        (FIL_NULL, FIL_NULL) => return btr_discard_only_page_on_level(mtr, index, b),
        (FIL_NULL, n) | (n, _) => btr_block_get(mtr, index, n, RW_X_LATCH)?,
    };
    if left == FIL_NULL && !leaf {
        // The page to the right becomes the first of the level.
        let (page, log) = mtr.page_mut(merge);
        let node_ptr = page_rec_get_next(page, page_get_infimum_offset(page));
        btr_set_min_rec_mark(page, node_ptr, log);
    }
    btr_node_ptr_delete(mtr, index, b)?;
    btr_level_list_remove(mtr, index, b)?;
    if !index.table.is_intrinsic() {
        let heap_no = if left != FIL_NULL {
            PAGE_HEAP_NO_SUPREMUM
        } else {
            lock_get_min_heap_no(mtr, merge)
        };
        lock_update_discard(mtr, merge, heap_no, b);
    }
    if index.is_spatial() {
        rtr_check_discard_page(index, mtr.id(b));
    }
    btr_page_free(mtr, index, b)
}

/// `btr_validate_index`: checks the whole tree, with X on it. The error says what is wrong.
pub fn btr_validate_index(index: &dict_index_t) -> Result<(), String> {
    let err = |e: dberr_t| format!("index {}: {e}", index.name);
    let mut mtr = mtr_t::start_for(true);
    mtr.x_lock_index(index);
    if index.is_spatial() {
        return rtr_validate_index(&mut mtr, index);
    }
    let root = btr_root_block_get(&mut mtr, index, RW_S_LATCH).map_err(err)?;
    let height = page_get_level(mtr.page(root));
    let mut first = index.page;
    let mut offsets = Offsets::new();
    // What the pointers of the level above say of this one: first page of each, whether it begins the level
    let mut expected: Vec<(page_no_t, Vec<u8>, usize)> = Vec::new();
    let mut parents: Vec<(page_no_t, Vec<u8>, usize)>;
    for level in (0..=height).rev() {
        let (mut page_no, mut prev) = (first, FIL_NULL);
        let mut last_rec: Option<(Vec<u8>, usize)> = None;
        parents = std::mem::take(&mut expected);
        let mut n_page = 0;
        while page_no != FIL_NULL {
            let savepoint = mtr.get_savepoint();
            let b = btr_block_get(&mut mtr, index, page_no, RW_S_LATCH).map_err(err)?;
            let page = mtr.page(b);
            let bad = |what: &str| Err(format!("index {}, page {page_no}, level {level}: {what}", index.name));
            page_simple_validate(page)
                .map_err(|e| format!("index {}, page {page_no}, level {level}: {e}", index.name))?;
            if page_get_index_id(page) != index.id
                || page_get_level(page) != level
                || btr_page_get_prev(page) != prev
                || page_is_comp(page) != index.table.is_comp()
            {
                return bad("header");
            }
            if page_is_empty(page) && page_no != index.page {
                return bad("empty");
            }
            let max = page_get_max_trx_id(page);
            if level == 0
                && index.is_sec_or_ibuf()
                && !index.table.is_temporary()
                && !page_is_empty(page)
                && !(1..trx_sys().next_trx_id()).contains(&max)
            {
                return bad(&format!("PAGE_MAX_TRX_ID out of bounds: {max}"));
            }
            if level < height {
                match parents.get(n_page) {
                    Some((child, _, _)) if *child == page_no => (),
                    _ => return bad("the pointers above lead to other pages"),
                }
            }
            let mut rec = page_rec_get_next(page, page_get_infimum_offset(page));
            let comp = page_is_comp(page);
            while !page_rec_is_supremum(rec) {
                rec_get_offsets(page, rec, index, &mut offsets, ULINT_UNDEFINED);
                let (copy, origin) = (rec_copy(page, rec, &offsets), offsets.extra_size());
                let is_min = rec_get_info_bits(page, rec, comp) & REC_INFO_MIN_REC_FLAG != 0;
                if is_min != (level > 0 && last_rec.is_none()) {
                    return bad(&format!(
                        "minimum record mark {is_min} level {level} first {} prev {} rec {rec}, zip {:?}",
                        last_rec.is_none(),
                        btr_page_get_prev(page),
                        mtr.zip(b).map(|z| page_zip_validate(&z.lock(), page))
                    ));
                }
                if let Some((l, lo)) = &last_rec {
                    let mut o2 = Offsets::new();
                    rec_get_offsets(l, *lo, index, &mut o2, ULINT_UNDEFINED);
                    if cmp_rec_rec((l, *lo, &o2), (&copy, origin, &offsets), index).is_ge() {
                        return bad("records out of order");
                    }
                }
                if page_rec_is_first(page, rec) && level < height && n_page > 0 {
                    let (_, p, po) = &parents[n_page];
                    let key = dict_index_build_node_ptr(index, p, *po, 0, level + 1);
                    let r = cmp_dtuple_rec(&key, page, rec, index, &offsets);
                    // A leaf's first record may have gone, never a pointer's.
                    if r.is_gt() || r.is_ne() && level > 0 {
                        return bad("the pointer above has another key");
                    }
                }
                if level > 0 {
                    let child = btr_node_ptr_get_child_page_no(page, rec, &offsets);
                    expected.push((child, copy.clone(), origin));
                }
                last_rec = Some((copy, origin));
                rec = page_rec_get_next(page, rec);
            }
            (prev, page_no) = (page_no, btr_page_get_next(page));
            n_page += 1;
            mtr.release_between(savepoint, mtr.get_savepoint());
        }
        if level < height && n_page != parents.len() {
            return Err(format!(
                "index {}, level {level}: {n_page} pages, {} pointers",
                index.name,
                parents.len()
            ));
        }
        if level > 0 {
            first = expected.first().ok_or("a level without pointers")?.0;
        }
    }
    Ok(())
}
