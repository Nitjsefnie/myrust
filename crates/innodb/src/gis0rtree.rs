// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/gis/gis0rtree.cc, storage/innobase/include/gis0rtree.h, storage/innobase/include/gis0rtree.ic,
// and from storage/innobase/gis/gis0sea.cc what finds the father of a page.
//! The shape of an R-tree: splitting and joining pages, and the rectangles in the pages above, each around all entries of its child.
//!
//! Who changes the shape has X on the tree, and then X on every page he looks at. Readers keep S on the tree as long as they go from page
//! to page, so that a way from a child up to its father can block nobody.
//!
//! shortcut: C++ lets readers in while an insert splits pages (SX on the tree), to be done when profiles show the wait.

use std::sync::atomic::Ordering::Relaxed;

use gis::Mbr;
use gis::rtree_support::*;

use crate::btr0btr::*;
use crate::btr0cur::*;
use crate::data0data::*;
use crate::data0type::*;
use crate::db0err::*;
use crate::dict0dict::*;
use crate::dict0mem::*;
use crate::fil0types::*;
use crate::fsp0types::*;
use crate::gis0geo::*;
use crate::gis0sea::*;
use crate::ibuf0ibuf::*;
use crate::lock0lock::*;
use crate::lock0prdt::*;
use crate::mach0data::*;
use crate::mtr0mtr::*;
use crate::page0cur::*;
use crate::page0page::*;
use crate::rem0cmp::*;
use crate::rem0rec::*;
use crate::row0upd::*;
use crate::sync0rw::*;
use crate::univ::*;

const FLAGS: u32 = BTR_NO_UNDO_LOG_FLAG | BTR_NO_LOCKING_FLAG | BTR_KEEP_SYS_FLAG;

/// `node_seq_t`: counts the splits of a tree, so that who comes to a page later sees that it was split.
pub type node_seq_t = u32;

pub fn page_get_ssn_id(page: &[u8]) -> node_seq_t {
    mach_read_from_8(page, FIL_RTREE_SPLIT_SEQ_NUM) as node_seq_t
}

pub(crate) fn page_set_ssn_id(mtr: &mut mtr_t, b: block_t, ssn: node_seq_t) {
    mtr.write_8(ptr_t::new(b, FIL_RTREE_SPLIT_SEQ_NUM), ssn as u64);
}

/// `rtr_get_current_ssn_id`
pub fn rtr_get_current_ssn_id(index: &dict_index_t) -> node_seq_t {
    index.state.rtr_ssn.load(Relaxed)
}

fn rtr_get_new_ssn_id(index: &dict_index_t) -> node_seq_t {
    index.state.rtr_ssn.fetch_add(1, Relaxed) + 1
}

/// The first who comes to the root after a start goes on counting from the number there.
pub(crate) fn rtr_init_ssn_id(index: &dict_index_t, root: &[u8]) {
    let next = page_get_ssn_id(root) + 1;
    let _ = index.state.rtr_ssn.compare_exchange(0, next, Relaxed, Relaxed);
}

/// `rtr_get_mbr_from_rec`; the rectangle is the first field of every record.
pub fn rtr_get_mbr_from_rec(page: &[u8], rec: usize, index: &dict_index_t) -> Mbr {
    let mut offsets = Offsets::new();
    rec_get_offsets(page, rec, index, &mut offsets, ULINT_UNDEFINED);
    read_mbr(rec_get_nth_field(page, rec, &offsets, index, 0).expect("a rectangle"))
}

/// `rtr_get_mbr_from_tuple`
pub fn rtr_get_mbr_from_tuple(tuple: &dtuple_t) -> Mbr {
    read_mbr(tuple.field(0).expect("a rectangle"))
}

/// The user records of a page, in order
pub(crate) fn user_recs(page: &[u8]) -> impl Iterator<Item = usize> + '_ {
    let first = page_rec_get_next(page, page_get_infimum_offset(page));
    let next = |&r: &usize| Some(page_rec_get_next(page, r));
    std::iter::successors(Some(first), next).take_while(|&r| !page_rec_is_supremum(r))
}

fn first_rec(page: &[u8]) -> usize {
    page_rec_get_next(page, page_get_infimum_offset(page))
}

/// `rtr_page_cal_mbr`: around all entries of a page
pub(crate) fn rtr_page_cal_mbr(page: &[u8], index: &dict_index_t) -> Mbr {
    let mut all = Mbr::default();
    user_recs(page).for_each(|r| all.join(&rtr_get_mbr_from_rec(page, r, index)));
    all
}

/// `rtr_index_build_node_ptr`: the entry for page `page_no`, with the info bits of its first record
pub(crate) fn rtr_index_build_node_ptr(index: &dict_index_t, mbr: &Mbr, info_bits: u8, page_no: page_no_t) -> dtuple_t {
    let n = DICT_INDEX_SPATIAL_NODEPTR_SIZE;
    let mut tuple = dtuple_t::new(n + 1);
    dict_index_copy_types(&mut tuple, index, n);
    tuple.set_field(0, Some(&write_mbr(mbr)));
    tuple.fields[n].typ = dtype_t::new(DATA_SYS_CHILD, DATA_NOT_NULL, 4);
    tuple.set_field(n, Some(&page_no.to_be_bytes()));
    tuple.info_bits = info_bits | REC_STATUS_NODE_PTR;
    tuple
}

pub(crate) fn child_of(page: &[u8], rec: usize, index: &dict_index_t) -> page_no_t {
    let mut offsets = Offsets::new();
    rec_get_offsets(page, rec, index, &mut offsets, ULINT_UNDEFINED);
    btr_node_ptr_get_child_page_no(page, rec, &offsets)
}

/// `rtr_check_same_block`: the entry of a page for its child `page_no`
fn find_child(page: &[u8], index: &dict_index_t, page_no: page_no_t) -> Option<usize> {
    user_recs(page).find(|&r| child_of(page, r, index) == page_no)
}

/// `rtr_page_get_father_block`: the entry for page `b` in the level above
pub(crate) fn rtr_page_get_father_block(mtr: &mut mtr_t, index: &dict_index_t, b: block_t) -> DbResult<btr_cur_t> {
    let (page_no, level) = (mtr.id(b).page_no, page_get_level(mtr.page(b)) + 1);
    let mbr = rtr_get_mbr_from_rec(mtr.page(b), first_rec(mtr.page(b)), index);
    // Where the last search came through, or the page that was split off there
    let hint = index.state.rtr_path.lock().get(level).copied();
    let mut next = hint.unwrap_or(FIL_NULL);
    for _ in 0..2 {
        if next == FIL_NULL {
            break;
        }
        let f = btr_block_get(mtr, index, next, RW_X_LATCH)?;
        let page = mtr.page(f);
        if !is_page_of(page, index) || page_get_level(page) != level {
            mtr.release_page(f);
            break;
        }
        if let Some(rec) = find_child(page, index, page_no) {
            return Ok(btr_cur_t::at(f, rec));
        }
        next = btr_page_get_next(page);
        mtr.release_page(f);
    }
    // An entry that was just put into `b` need not lie in the rectangle above yet: then every page is looked at.
    for everywhere in [false, true] {
        let mut path = vec![index.page];
        while let Some(no) = path.pop() {
            let f = btr_block_get(mtr, index, no, RW_X_LATCH)?;
            let page = mtr.page(f);
            if !is_page_of(page, index) || page_get_level(page) < level {
                return Err(dberr_t::DB_INDEX_CORRUPT);
            }
            if page_get_level(page) == level {
                if let Some(rec) = find_child(page, index, page_no) {
                    return Ok(btr_cur_t::at(f, rec));
                }
            } else {
                let srs = index.rtr_srs.as_deref();
                let may = |&r: &usize| everywhere || mbr_within_cmp(srs, &mbr, &rtr_get_mbr_from_rec(page, r, index));
                path.extend(user_recs(page).filter(may).map(|r| child_of(page, r, index)));
            }
            mtr.release_page(f);
        }
    }
    Err(dberr_t::DB_INDEX_CORRUPT)
}

pub(crate) fn is_page_of(page: &[u8], index: &dict_index_t) -> bool {
    fil_page_index_page_check(page) && page_get_index_id(page) == index.id
}

/// `rtr_update_mbr_field_in_place`
fn rtr_update_mbr_field_in_place(mtr: &mut mtr_t, index: &dict_index_t, cursor: &btr_cur_t, mbr: &Mbr) {
    let mut offsets = Offsets::new();
    cursor.get_offsets(mtr, index, &mut offsets);
    let (page, log) = mtr.page_mut(cursor.block);
    let (rec, mbr) = (cursor.rec, write_mbr(mbr));
    rec_set_nth_field(page, rec, &offsets, index, 0, Some(&mbr));
    let mut update = upd_t::new();
    update.info_bits = rec_get_info_bits(page, rec, offsets.comp());
    update.push(0, index.get_col(0).typ, Some(&mbr));
    btr_cur_update_in_place_log(FLAGS, page, rec, index, &update, 0, 0, log);
}

fn delete_rec(mtr: &mut mtr_t, index: &dict_index_t, b: block_t, rec: usize) {
    let mut offsets = Offsets::new();
    rec_get_offsets(mtr.page(b), rec, index, &mut offsets, ULINT_UNDEFINED);
    let (page, log) = mtr.page_mut(b);
    page_cur_delete_rec(page, rec, index, &offsets, false, log);
    mtr.modify_clock_inc(b);
}

/// Deletes an entry of a page above the leaves. The first of a level stands for everything smaller, and so does the next one then.
fn delete_node_ptr(mtr: &mut mtr_t, index: &dict_index_t, b: block_t, rec: usize) {
    let (page, log) = mtr.page_mut(b);
    if rec_get_info_bits(page, rec, page_is_comp(page)) & REC_INFO_MIN_REC_FLAG != 0 {
        let next = page_rec_get_next(page, rec);
        btr_set_min_rec_mark(page, next, log);
    }
    delete_rec(mtr, index, b, rec);
}

/// Inserts a node pointer into the cursor's page, or a half of it. The cursor is on the new record then.
fn insert_node_ptr(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    cursor: &mut btr_cur_t,
    node_ptr: &mut dtuple_t,
) -> DbResult<()> {
    cursor.rec = page_cur_search(mtr.page(cursor.block), index, node_ptr, PAGE_CUR_LE);
    let mut offsets = Offsets::new();
    let rec = match btr_cur_optimistic_insert(mtr, FLAGS, index, cursor, &mut offsets, node_ptr, None) {
        Err(dberr_t::DB_FAIL) => btr_cur_pessimistic_insert(mtr, FLAGS, index, cursor, &mut offsets, node_ptr, None)?.0,
        r => r?.0,
    };
    cursor.rec = rec;
    Ok(())
}

/// `rtr_update_mbr_field`: gives the cursor's entry a new rectangle, and deletes the entry `del` of the same page, if there is one. An
/// entry that moves takes the info bits `info_bits` of the first record of its child.
pub(crate) fn rtr_update_mbr_field(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    cursor: &mut btr_cur_t,
    del: Option<usize>,
    mbr: &Mbr,
    info_bits: u8,
) -> DbResult<()> {
    let b = cursor.block;
    let page = mtr.page(b);
    if rec_get_info_bits(page, cursor.rec, page_is_comp(page)) & REC_INFO_MIN_REC_FLAG != 0 {
        // It has to stay the first.
        rtr_update_mbr_field_in_place(mtr, index, cursor, mbr);
        if let Some(del) = del {
            delete_rec(mtr, index, b, del);
        }
        return Ok(());
    }
    let mut node_ptr = rtr_index_build_node_ptr(index, mbr, info_bits, child_of(page, cursor.rec, index));
    if page_get_n_recs(page) == 1 {
        // The page may not become empty.
        debug_assert!(del.is_none());
        insert_node_ptr(mtr, index, cursor, &mut node_ptr)?;
        let page = mtr.page(b);
        let old = user_recs(page).find(|&r| cursor.block != b || r != cursor.rec);
        delete_rec(mtr, index, b, old.ok_or(dberr_t::DB_INDEX_CORRUPT)?);
        return Ok(());
    }
    delete_rec(mtr, index, b, cursor.rec);
    let last = del.filter(|_| page_get_n_recs(mtr.page(b)) == 1);
    if let Some(del) = del.filter(|_| last.is_none()) {
        delete_node_ptr(mtr, index, b, del);
    }
    insert_node_ptr(mtr, index, cursor, &mut node_ptr)?;
    if last.is_some() {
        // A page with room for one entry more was not split, but may have been reorganized.
        let old = user_recs(mtr.page(b)).find(|&r| r != cursor.rec);
        delete_node_ptr(mtr, index, b, old.ok_or(dberr_t::DB_INDEX_CORRUPT)?);
        btr_cur_compress_if_useful(mtr, index, cursor, false)?;
    }
    Ok(())
}

fn first_info_bits(page: &[u8]) -> u8 {
    rec_get_info_bits(page, first_rec(page), page_is_comp(page))
}

/// `rtr_adjust_upper_level`: after a split the entry of the old page shrinks, and the new page gets one of its own.
fn rtr_adjust_upper_level(mtr: &mut mtr_t, index: &dict_index_t, b: block_t, new: block_t) -> DbResult<()> {
    let (mbr, new_mbr) = (
        rtr_page_cal_mbr(mtr.page(b), index),
        rtr_page_cal_mbr(mtr.page(new), index),
    );
    let (page_no, new_no) = (mtr.id(b).page_no, mtr.id(new).page_no);
    let mut father = rtr_page_get_father_block(mtr, index, b)?;
    let info_bits = first_info_bits(mtr.page(b));
    rtr_update_mbr_field(mtr, index, &mut father, None, &mbr, info_bits)?;
    let mut upper = rtr_index_build_node_ptr(index, &new_mbr, first_info_bits(mtr.page(new)), new_no);
    insert_node_ptr(mtr, index, &mut father, &mut upper)?;
    lock_prdt_update_parent(mtr.id(father.block), (mtr.id(b), &mbr), (mtr.id(new), &new_mbr));
    let next = btr_page_get_next(mtr.page(b));
    if next != FIL_NULL {
        let n = btr_block_get(mtr, index, next, RW_X_LATCH)?;
        btr_page_set_prev(mtr, n, new_no);
    }
    btr_page_set_next(mtr, b, new_no);
    btr_page_set_prev(mtr, new, page_no);
    btr_page_set_next(mtr, new, next);
    Ok(())
}

/// `rtr_split_page_move_rec_list`: the records of the other group than `stays` go to the new page.
fn rtr_split_page_move_rec_list(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    nodes: &[rtr_split_node_t],
    stays: u8,
    new: block_t,
    b: block_t,
) {
    let (page, new_page, log) = mtr.pages(b, new);
    let mut offsets = Offsets::new();
    let mut last = page_get_infimum_offset(new_page);
    let mut moved = Vec::new();
    for n in nodes.iter().filter(|n| n.n_node != stays) {
        rec_get_offsets(page, n.key, index, &mut offsets, ULINT_UNDEFINED);
        last = page_cur_insert_rec_low(new_page, last, index, page, n.key, &offsets, log).expect("room in a new page");
        moved.push((n.key, last));
    }
    if page_is_leaf(page) && !index.table.is_temporary() {
        page_update_max_trx_id(new_page, page_get_max_trx_id(page), log);
    }
    lock_rtr_move_rec_list(mtr, new, b, &moved);
    moved.iter().for_each(|m| delete_rec(mtr, index, b, m.0));
}

/// `rtr_page_split_and_insert`: splits the page and inserts `tuple` in one of the halves. The cursor ends before the new record, which is
/// returned.
pub(crate) fn rtr_page_split_and_insert(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    cursor: &mut btr_cur_t,
    offsets: &mut Offsets,
    tuple: &dtuple_t,
) -> DbResult<usize> {
    let srs = index.rtr_srs.as_deref();
    let insert_size = rec_get_converted_size(index, tuple);
    loop {
        let b = cursor.block;
        let page = mtr.page(b);
        let (page_no, level, ssn) = (mtr.id(b).page_no, page_get_level(page), page_get_ssn_id(page));
        let stay = (btr_page_get_prev(page) == FIL_NULL && level > 0).then(|| first_rec(page));
        // 1. Two groups
        let node = |r| rtr_split_node_t::new(r, rtr_get_mbr_from_rec(page, r, index));
        let mut nodes: Vec<_> = user_recs(page).map(node).collect();
        nodes.push(rtr_split_node_t::new(0, rtr_get_mbr_from_tuple(tuple)));
        let total = page_get_data_size(page) + insert_size;
        let stays = split_rtree_node(&mut nodes, total, insert_size, 0, (2, 2), stay, srs);
        let inserted = nodes.pop().expect("the new one");
        // 2. The new page. Who has an older number than `b` has now looks at the page to its right too.
        let new = btr_page_alloc(mtr, index, page_no + 1, FSP_UP, level)?;
        btr_page_create(mtr, new, index, level);
        page_set_ssn_id(mtr, new, ssn);
        let next_ssn = rtr_get_new_ssn_id(index);
        page_set_ssn_id(mtr, b, next_ssn);
        // 3. The records
        rtr_split_page_move_rec_list(mtr, index, &nodes, stays, new, b);
        cursor.block = if inserted.n_node == stays { b } else { new };
        cursor.rec = page_cur_search(mtr.page(cursor.block), index, tuple, PAGE_CUR_LE);
        let mut rec = None;
        for reorganized in [false, true] {
            if reorganized {
                btr_page_reorganize(mtr, cursor.block, &mut cursor.rec, index);
            }
            if page_has_room(mtr.page(cursor.block), index, insert_size) {
                let (page, log) = mtr.page_mut(cursor.block);
                rec = page_cur_tuple_insert(page, cursor.rec, index, tuple, &mut Vec::new(), offsets, log);
                break;
            }
        }
        lock_prdt_update_split(mtr.id(b), mtr.id(new), &rtr_page_cal_mbr(mtr.page(new), index));
        rtr_page_was_split(index, page_no, mtr.id(new).page_no);
        // 4. The level above, and the count in the root, where it is found after a restart
        rtr_adjust_upper_level(mtr, index, b, new)?;
        let root = btr_root_block_get(mtr, index, RW_X_LATCH)?;
        page_set_ssn_id(mtr, root, next_ssn);
        if level == 0 && !index.table.is_temporary() {
            ibuf_update_free_bits_for_two_pages_low(mtr, b, new)?;
        }
        if let Some(rec) = rec {
            return Ok(rec);
        }
        if level == 0 && !index.table.is_temporary() {
            ibuf_reset_free_bits(mtr.id(new))?;
            ibuf_reset_free_bits(mtr.id(b))?;
        }
        *cursor = btr_cur_t::at(b, first_rec(mtr.page(b)));
    }
}

/// `rtr_ins_enlarge_mbr`: after an insert into the leaf `b` the entries above grow until they cover the new rectangle, up to the root: a page
/// that was split just now has an entry that fits, and those above it may not.
pub fn rtr_ins_enlarge_mbr(mtr: &mut mtr_t, index: &dict_index_t, mut b: block_t, inserted: &Mbr) -> DbResult<()> {
    let srs = index.rtr_srs.as_deref();
    while mtr.id(b).page_no != index.page {
        let mut father = rtr_page_get_father_block(mtr, index, b)?;
        let old = rtr_get_mbr_from_rec(mtr.page(father.block), father.rec, index);
        if !mbr_within_cmp(srs, inserted, &old) {
            let mbr = rtr_page_cal_mbr(mtr.page(b), index);
            let info_bits = first_info_bits(mtr.page(b));
            rtr_update_mbr_field(mtr, index, &mut father, None, &mbr, info_bits)?;
        }
        b = father.block;
    }
    Ok(())
}

/// `rtr_page_copy_rec_list_end_no_locks`, `rtr_page_copy_rec_list_start_no_locks`, `lock_rtr_move_rec_list`: copies all records of `b`
/// between those of `to`, for two leaves or nodes have no order between them. Of two equal entries one stays, without the mark of deletion if
/// either has none.
fn rtr_page_copy_rec_list(mtr: &mut mtr_t, index: &dict_index_t, to: block_t, b: block_t) {
    let (page, to_page, log) = mtr.pages(b, to);
    let (leaf, comp) = (page_is_leaf(page), page_is_comp(page));
    let (mut o1, mut o2) = (Offsets::new(), Offsets::new());
    let mut before = page_get_infimum_offset(to_page);
    let mut moved = Vec::new();
    for rec in user_recs(page) {
        rec_get_offsets(page, rec, index, &mut o1, ULINT_UNDEFINED);
        let mut equal = None;
        loop {
            let next = page_rec_get_next(to_page, before);
            if page_rec_is_supremum(next) {
                break;
            }
            rec_get_offsets(to_page, next, index, &mut o2, ULINT_UNDEFINED);
            let order = cmp_rec_rec_with_match((page, rec, &o1), (to_page, next, &o2), index, !leaf, false, true).0;
            if order.is_lt() {
                break;
            }
            if order.is_eq() && leaf {
                equal = Some(next);
                break;
            }
            before = next;
        }
        if let Some(equal) = equal {
            if !rec_get_deleted_flag(page, rec, comp) && rec_get_deleted_flag(to_page, equal, comp) {
                btr_cur_del_mark_set_sec_rec_low(to_page, equal, false, log);
            }
            continue;
        }
        before = page_cur_insert_rec_low(to_page, before, index, page, rec, &o1, log).expect("room was made sure of");
        moved.push((rec, before));
    }
    if leaf && !index.table.is_temporary() {
        page_update_max_trx_id(to_page, page_get_max_trx_id(page), log);
    }
    lock_rtr_move_rec_list(mtr, to, b, &moved);
}

/// `rtr_merge_and_update_mbr`: two entries of a page become one, that of `keep`.
fn rtr_merge_and_update_mbr(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    b: block_t,
    (keep, del): (usize, usize),
    child: block_t,
) -> DbResult<()> {
    let page = mtr.page(b);
    let (kept, gone) = (
        rtr_get_mbr_from_rec(page, keep, index),
        rtr_get_mbr_from_rec(page, del, index),
    );
    if mbr_equal_physically(&kept, &gone) {
        // `rtr_node_ptr_delete`
        let mut cursor = btr_cur_t::at(b, del);
        if !btr_cur_pessimistic_delete(mtr, true, index, &mut cursor, BTR_CREATE_FLAG, false)? {
            btr_cur_compress_if_useful(mtr, index, &mut cursor, false)?;
        }
        return Ok(());
    }
    let mut all = kept;
    all.join(&gone);
    let info_bits = first_info_bits(mtr.page(child));
    rtr_update_mbr_field(mtr, index, &mut btr_cur_t::at(b, keep), Some(del), &all, info_bits)
}

/// What `btr_compress` does for an R-tree: the records of `b` go to a neighbour that has the same father, which is returned. `father` is
/// the entry of `b`. The caller frees the page.
pub(crate) fn rtr_compress(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    b: block_t,
    father: &btr_cur_t,
) -> DbResult<Option<block_t>> {
    let page = mtr.page(b);
    let (left_no, right_no) = (btr_page_get_prev(page), btr_page_get_next(page));
    for (no, is_left) in [(left_no, true), (right_no, false)] {
        if no == FIL_NULL {
            continue;
        }
        let Some(other) = find_child(mtr.page(father.block), index, no) else {
            continue;
        };
        if rtr_page_is_wanted(index, no) {
            continue;
        }
        let Some(m) = btr_can_merge_with_page(mtr, index, b, no)? else {
            continue;
        };
        rtr_page_copy_rec_list(mtr, index, m, b);
        btr_level_list_remove(mtr, index, b)?;
        let page = mtr.page(father.block);
        let is_first = rec_get_info_bits(page, father.rec, page_is_comp(page)) & REC_INFO_MIN_REC_FLAG != 0;
        let pair = if is_left || !is_first {
            (other, father.rec)
        } else {
            // The first entry of a level stays where it is, and gets the other child.
            btr_node_ptr_set_child_page_no(mtr, index, father, no);
            (father.rec, other)
        };
        rtr_merge_and_update_mbr(mtr, index, father.block, pair, m)?;
        lock_rec_free_all_from_discard_page(mtr.id(b));
        rtr_check_discard_page(index, mtr.id(b));
        return Ok(Some(m));
    }
    Ok(None)
}

/// `rtr_estimate_n_rows_in_range`: how many of `n_rows` rows lie to the rectangle as `mode` says, from the share of each entry of the root.
/// `None`: there is no telling.
pub fn rtr_estimate_n_rows_in_range(
    index: &dict_index_t,
    tuple: &dtuple_t,
    mode: page_cur_mode_t,
    n_rows: u64,
) -> DbResult<Option<u64>> {
    if tuple.n_fields() == 0 || index.is_geographic() || !(PAGE_CUR_CONTAIN..=PAGE_CUR_MBR_EQUAL).contains(&mode) {
        return Ok(None);
    }
    let srs = index.rtr_srs.as_deref();
    let range = rtr_get_mbr_from_tuple(tuple);
    let range_area = compute_area(srs, &range);
    let mut mtr = mtr_t::start();
    mtr.s_lock_index(index);
    let b = btr_block_get(&mut mtr, index, index.page, RW_S_LATCH)?;
    let page = mtr.page(b);
    let mut area = 0.0;
    for rec in user_recs(page) {
        let mbr = rtr_get_mbr_from_rec(page, rec, index);
        let rec_area = compute_area(srs, &mbr);
        let overlapping = || rtree_area_overlapping(srs, &range, &mbr) / rec_area;
        area += match mode {
            PAGE_CUR_CONTAIN | PAGE_CUR_INTERSECT if rec_area == 0.0 => 1.0,
            PAGE_CUR_CONTAIN | PAGE_CUR_INTERSECT => overlapping(),
            PAGE_CUR_DISJOINT if rec_area == 0.0 => 0.0,
            PAGE_CUR_DISJOINT => 1.0 - overlapping(),
            _ if !mbr_within_cmp(srs, &range, &mbr) => 0.0,
            _ if rec_area == 0.0 => 1.0,
            _ => range_area / rec_area,
        };
    }
    let n_recs = page_get_n_recs(page);
    Ok((n_recs > 0 && area.is_finite()).then_some((n_rows as f64 * area / n_recs as f64) as u64))
}

/// What `btr_validate_index` asks of an R-tree, with X on it: entries in order on a page, where equal ones may follow each other above the
/// leaves; every page of a level the child of one entry, whose rectangle is around all in the page.
pub(crate) fn rtr_validate_index(mtr: &mut mtr_t, index: &dict_index_t) -> Result<(), String> {
    let srs = index.rtr_srs.as_deref();
    let err = |e: dberr_t| format!("index {}: {e}", index.name);
    let mut level = None;
    let mut parents = vec![(index.page, Mbr::default())];
    loop {
        let (mut children, mut firsts) = (Vec::new(), 0);
        let mut links = std::collections::HashMap::new();
        for (page_no, around) in &parents {
            let b = btr_block_get(mtr, index, *page_no, RW_S_LATCH).map_err(err)?;
            let page = mtr.page(b);
            let bad = |what: &str| Err(format!("index {}, page {page_no}: {what}", index.name));
            page_simple_validate(page).map_err(|e| format!("index {}, page {page_no}: {e}", index.name))?;
            let this = *level.get_or_insert(page_get_level(page));
            if !is_page_of(page, index) || page_get_level(page) != this {
                return bad("header");
            }
            if page_get_n_recs(page) == 0 && *page_no != index.page {
                return bad("empty");
            }
            let (prev, next) = (btr_page_get_prev(page), btr_page_get_next(page));
            firsts += (prev == FIL_NULL) as usize;
            if links.insert(*page_no, (prev, next)).is_some() {
                return bad("the child of two entries");
            }
            let (mut o1, mut o2) = (Offsets::new(), Offsets::new());
            let mut last = None;
            for rec in user_recs(page) {
                rec_get_offsets(page, rec, index, &mut o2, ULINT_UNDEFINED);
                let is_min = rec_get_info_bits(page, rec, page_is_comp(page)) & REC_INFO_MIN_REC_FLAG != 0;
                if is_min != (this > 0 && last.is_none() && prev == FIL_NULL) {
                    return bad("minimum record mark");
                }
                if let Some(l) = last {
                    rec_get_offsets(page, l, index, &mut o1, ULINT_UNDEFINED);
                    let order =
                        cmp_rec_rec_with_match((page, l, &o1), (page, rec, &o2), index, this > 0, false, true).0;
                    if order.is_gt() || order.is_eq() && this == 0 {
                        return bad("records out of order");
                    }
                }
                let mbr = rtr_get_mbr_from_rec(page, rec, index);
                if *page_no != index.page && !mbr_within_cmp(srs, &mbr, around) {
                    return bad("an entry outside of the rectangle above");
                }
                if this > 0 {
                    children.push((child_of(page, rec, index), mbr));
                }
                last = Some(rec);
            }
            mtr.release_page(b);
        }
        let linked = |(no, (prev, next)): (&page_no_t, &(page_no_t, page_no_t))| {
            (*prev == FIL_NULL || links.get(prev).is_some_and(|l| l.1 == *no))
                && (*next == FIL_NULL || links.get(next).is_some_and(|l| l.0 == *no))
        };
        if firsts != 1 || !links.iter().all(linked) {
            return Err(format!(
                "index {}, level {level:?}: the links between the pages",
                index.name
            ));
        }
        match level {
            Some(l) if l > 0 => level = Some(l - 1),
            _ => return Ok(()),
        }
        parents = children;
    }
}
