// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/gis/gis0sea.cc, storage/innobase/include/gis0type.h, and from
// storage/innobase/btr/btr0cur.cc and storage/innobase/row/row0sel.cc what concerns R-trees.
//! Searches in an R-tree: for the leaf that grows least by an insert, for one entry, for all that lie to a rectangle as wanted.
//!
//! Whoever goes from page to page has S on the tree. A reading search gives it up between two leaves, and the pages it has still to look
//! at are known to all ([`rtr_info_t::path`]): who splits a page adds the new one there, and who joins pages leaves these alone. C++ finds the
//! new page by the numbers of splits in the pages, which are kept here for its sake only.

use std::sync::{Arc, Weak};

use gis::Mbr;
use gis::rtree_support::*;
use parking_lot::Mutex;

use crate::btr0btr::*;
use crate::btr0cur::*;
use crate::data0data::*;
use crate::db0err::*;
use crate::dict0mem::*;
use crate::gis0rtree::*;
use crate::lock0lock::*;
use crate::lock0prdt::*;
use crate::mtr0mtr::*;
use crate::page0cur::*;
use crate::page0page::*;
use crate::rem0rec::*;
use crate::sync0rw::*;
use crate::trx0trx::*;
use crate::univ::*;

/// `rtr_node_path_t`: pages that a search has still to look at, the next one last
pub type rtr_node_path_t = Mutex<Vec<page_no_t>>;

/// `rtr_info_t`: how far a reading search has come
#[derive(Default)]
pub struct rtr_info_t {
    path: Arc<rtr_node_path_t>,
    /// `matched_recs`: records of the leaf last read, each with its origin; the next one last
    matches: Vec<(Vec<u8>, usize)>,
    /// `PAGE_MAX_TRX_ID` of that leaf
    max_trx_id: trx_id_t,
}

impl rtr_info_t {
    /// `rtr_create_rtr_info`
    fn new(index: &dict_index_t) -> Self {
        let info = rtr_info_t::default();
        info.path.lock().push(index.page);
        let mut active = index.state.rtr_active.lock();
        active.retain(|p| p.strong_count() > 0);
        active.push(Arc::downgrade(&info.path));
        info
    }
}

fn for_paths(index: &dict_index_t, f: &mut dyn FnMut(&mut Vec<page_no_t>)) {
    for path in index.state.rtr_active.lock().iter().filter_map(Weak::upgrade) {
        f(&mut path.lock());
    }
}

/// Whether a search has still to come to the page. The caller has X on the tree.
pub(crate) fn rtr_page_is_wanted(index: &dict_index_t, page_no: page_no_t) -> bool {
    let mut wanted = false;
    for_paths(index, &mut |path| wanted |= path.contains(&page_no));
    wanted
}

/// Entries of page `page_no` have gone to page `new`.
pub(crate) fn rtr_page_was_split(index: &dict_index_t, page_no: page_no_t, new: page_no_t) {
    for_paths(index, &mut |path| {
        if let Some(i) = path.iter().position(|&p| p == page_no) {
            path.insert(i, new);
        }
    });
}

/// `rtr_check_discard_page`: the page goes, and has nothing that a search wants.
pub(crate) fn rtr_check_discard_page(index: &dict_index_t, page: page_id_t) {
    for_paths(index, &mut |path| path.retain(|&p| p != page.page_no));
    lock_prdt_page_free_from_discard(page);
}

/// Latches a page of the tree. The root may be a leaf: `latch` is for leaves, others are read only.
fn get_node(mtr: &mut mtr_t, index: &dict_index_t, page_no: page_no_t, latch: u32) -> DbResult<block_t> {
    let b = btr_block_get(mtr, index, page_no, RW_S_LATCH)?;
    let page = mtr.page(b);
    if !is_page_of(page, index) {
        return Err(dberr_t::DB_INDEX_CORRUPT);
    }
    if !page_is_leaf(page) || latch == RW_S_LATCH {
        return Ok(b);
    }
    mtr.release_page(b);
    btr_block_get(mtr, index, page_no, latch)
}

/// Takes the tree latch for a search that ends on a leaf to be changed, or with `tree` for one that may change the shape.
fn latch_tree(mtr: &mut mtr_t, index: &dict_index_t, tree: bool) {
    if tree {
        mtr.x_lock_index(index);
    } else {
        mtr.s_lock_index(index);
    }
}

/// `PAGE_CUR_RTREE_INSERT` in `rtr_cur_search_with_match`: the entry that covers the rectangle, or the one that grows least, and whether
/// it has to grow
fn pick_for_insert(page: &[u8], index: &dict_index_t, tuple: &dtuple_t) -> Option<(usize, bool)> {
    let srs = index.rtr_srs.as_deref();
    let mbr = rtr_get_mbr_from_tuple(tuple);
    let mut offsets = Offsets::new();
    let first = user_recs(page).next()?;
    rec_get_offsets(page, first, index, &mut offsets, tuple.n_fields_cmp);
    // The first entry is taken only if no other can be: it stands for the smallest key.
    let not_first = offsets.size() < rec_get_converted_size(index, tuple);
    let (mut best, mut least) = (first, f64::MAX);
    for rec in user_recs(page) {
        let node = rtr_get_mbr_from_rec(page, rec, index);
        if mbr_within_cmp(srs, &mbr, &node) {
            return Some((rec, false));
        }
        let (mut increase, area) = rtree_area_increase(srs, &node, &mbr);
        if increase >= f64::MAX || increase == 0.0 && area.is_finite() {
            increase = f64::MAX / 2.0;
        }
        if increase < least || not_first && best == first {
            (least, best) = (increase, rec);
        }
    }
    Some((best, true))
}

/// `btr_cur_search_to_nth_level` with `PAGE_CUR_RTREE_INSERT`: puts the cursor on the leaf that the entry belongs in. True: rectangles above
/// it have to grow after the insert, see [`rtr_ins_enlarge_mbr`]. Without `tree` that is `DB_FAIL`.
pub fn rtr_cur_search_insert(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    tuple: &dtuple_t,
    tree: bool,
    cursor: &mut btr_cur_t,
) -> DbResult<bool> {
    latch_tree(mtr, index, tree);
    let mut path = Vec::new();
    let mut page_no = index.page;
    let mut mbr_adj = false;
    let b = loop {
        let b = get_node(mtr, index, page_no, RW_X_LATCH)?;
        let page = mtr.page(b);
        if path.is_empty() {
            rtr_init_ssn_id(index, page);
            btr_remember_segs(page, index);
            path.resize(page_get_level(page) + 1, FIL_NULL);
        }
        let level = page_get_level(page);
        *path.get_mut(level).ok_or(dberr_t::DB_INDEX_CORRUPT)? = page_no;
        if level == 0 {
            break b;
        }
        let (rec, grows) = pick_for_insert(page, index, tuple).ok_or(dberr_t::DB_INDEX_CORRUPT)?;
        if grows && !tree {
            return Err(dberr_t::DB_FAIL);
        }
        mbr_adj |= grows;
        page_no = child_of(page, rec, index);
        mtr.release_page(b);
    };
    if tree {
        latch_neighbours(mtr, index, b)?;
    }
    set_on_leaf(mtr, index, tuple, b, path.len(), cursor);
    if tree {
        *index.state.rtr_path.lock() = path;
    } else {
        mtr.release_index_lock(index);
    }
    Ok(mbr_adj)
}

/// What `btr_cur_latch_leaves` does for `BTR_MODIFY_TREE`: latches the neighbours of a leaf before the latch on the tablespace is taken. A
/// reader that holds one of them may wait for a page whose owner wants that one.
fn latch_neighbours(mtr: &mut mtr_t, index: &dict_index_t, b: block_t) -> DbResult<()> {
    let page = mtr.page(b);
    for no in [btr_page_get_prev(page), btr_page_get_next(page)] {
        if no != FIL_NULL {
            btr_block_get(mtr, index, no, RW_X_LATCH)?;
        }
    }
    Ok(())
}

fn set_on_leaf(
    mtr: &mtr_t,
    index: &dict_index_t,
    tuple: &dtuple_t,
    b: block_t,
    tree_height: usize,
    cursor: &mut btr_cur_t,
) {
    let (mut m, mut offsets) = (page_match_t::default(), Offsets::new());
    let rec = page_cur_search_with_match(mtr.page(b), index, tuple, PAGE_CUR_LE, &mut m, &mut offsets);
    *cursor = btr_cur_t {
        block: b,
        rec,
        up_match: m.up_match,
        low_match: m.low_match,
        tree_height,
        left_block: None,
    };
}

/// What [`rtr_cur_locate`] finds
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum rtr_found_t {
    RTR_FOUND,
    RTR_NOT_FOUND,
    /// `fd_del`: only records that are marked deleted
    RTR_FOUND_DELETED,
}
pub use rtr_found_t::*;

/// `btr_cur_search_to_nth_level` with `PAGE_CUR_RTREE_LOCATE`, `rtr_pcur_open`: puts the cursor on the entry in a leaf, or nowhere. The same
/// entry can be in two leaves if one is marked deleted; `skip_deleted` (`BTR_RTREE_DELETE_MARK`, `BTR_RTREE_UNDO_INS`) wants the other.
/// With `tree` the tree stays latched, for changes of its shape.
pub fn rtr_cur_locate(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    tuple: &dtuple_t,
    tree: bool,
    skip_deleted: bool,
    cursor: &mut btr_cur_t,
) -> DbResult<rtr_found_t> {
    latch_tree(mtr, index, tree);
    let srs = index.rtr_srs.as_deref();
    let mbr = rtr_get_mbr_from_tuple(tuple);
    let mut path = Vec::new();
    let mut left = vec![index.page];
    let mut found = RTR_NOT_FOUND;
    while let Some(page_no) = left.pop() {
        let b = get_node(mtr, index, page_no, RW_X_LATCH)?;
        let page = mtr.page(b);
        if path.is_empty() {
            rtr_init_ssn_id(index, page);
            btr_remember_segs(page, index);
            path.resize(page_get_level(page) + 1, FIL_NULL);
        }
        // All below a page comes before its neighbours: these are the pages above it.
        let level = page_get_level(page);
        *path.get_mut(level).ok_or(dberr_t::DB_INDEX_CORRUPT)? = page_no;
        if level > 0 {
            let below = user_recs(page).filter(|&r| mbr_within_cmp(srs, &mbr, &rtr_get_mbr_from_rec(page, r, index)));
            left.extend(below.map(|r| child_of(page, r, index)));
            mtr.release_page(b);
            continue;
        }
        set_on_leaf(mtr, index, tuple, b, path.len(), cursor);
        if cursor.low_match == tuple.n_fields_cmp && page_rec_is_user_rec(cursor.rec) {
            if !skip_deleted || !rec_get_deleted_flag(page, cursor.rec, page_is_comp(page)) {
                if tree {
                    latch_neighbours(mtr, index, b)?;
                    *index.state.rtr_path.lock() = path;
                } else {
                    mtr.release_index_lock(index);
                }
                return Ok(RTR_FOUND);
            }
            found = RTR_FOUND_DELETED;
        }
        mtr.release_page(b);
    }
    mtr.release_index_lock(index);
    *cursor = btr_cur_t::default();
    Ok(found)
}

/// `cmp_dtuple_rec_with_gis`, and on the levels above the leaves what `rtr_cur_search_with_match` makes of it: whether a rectangle below can
/// be one that is looked for
fn matches(index: &dict_index_t, mode: page_cur_mode_t, leaf: bool, key: &Mbr, rec: &Mbr) -> bool {
    let srs = index.rtr_srs.as_deref();
    let contain = || mbr_contain_cmp(srs, key, rec);
    let intersect = || mbr_intersect_cmp(srs, key, rec);
    match (mode, leaf) {
        (PAGE_CUR_CONTAIN, true) => contain(),
        (PAGE_CUR_INTERSECT, true) => intersect(),
        (PAGE_CUR_MBR_EQUAL, true) => mbr_equal_physically(key, rec),
        (PAGE_CUR_DISJOINT, true) => mbr_disjoint_cmp(srs, key, rec),
        (PAGE_CUR_WITHIN, _) => mbr_within_cmp(srs, key, rec),
        (PAGE_CUR_DISJOINT, false) => mbr_disjoint_cmp(srs, key, rec) || intersect(),
        _ => contain() || intersect(),
    }
}

/// How a reading search locks
pub(crate) struct rtr_locks_t {
    /// `LOCK_NONE`: not at all
    pub lock_type: u32,
    pub mode: select_mode,
    /// `need_prdt_lock`: nobody may insert what the search would find
    pub need_prdt: bool,
}

impl rtr_info_t {
    /// `rtr_pcur_getnext_from_path`: goes on to the next leaf with records that match. False: there is none. With locks every record found is
    /// locked (`sel_set_rtr_rec_lock`); on `DB_LOCK_WAIT` the leaf will be read again.
    fn next_leaf(
        &mut self,
        index: &dict_index_t,
        key: &Mbr,
        mode: page_cur_mode_t,
        locks: &rtr_locks_t,
        trx: &trx_t,
    ) -> DbResult<bool> {
        let locking = locks.lock_type != LOCK_NONE && !index.table.is_temporary();
        let mut offsets = Offsets::new();
        loop {
            let mut mtr = mtr_t::start();
            mtr.s_lock_index(index);
            let Some(page_no) = self.path.lock().pop() else {
                return Ok(false);
            };
            let b = get_node(&mut mtr, index, page_no, RW_S_LATCH)?;
            let page = mtr.page(b);
            if locks.need_prdt && locking {
                lock_prdt_lock(mtr.id(b), key, mode, &trx.shared);
            }
            let leaf = page_is_leaf(page);
            let found = user_recs(page)
                .filter(|&r| matches(index, mode, leaf, key, &rtr_get_mbr_from_rec(page, r, index)))
                .collect::<Vec<_>>();
            if !leaf {
                self.path.lock().extend(found.iter().map(|&r| child_of(page, r, index)));
                continue;
            }
            // Nobody can split the page or take it out of the tree while it is latched.
            mtr.release_index_lock(index);
            let page = mtr.page(b);
            self.max_trx_id = page_get_max_trx_id(page);
            for rec in found {
                rec_get_offsets(page, rec, index, &mut offsets, ULINT_UNDEFINED);
                if locking {
                    let (sel, lock) = (locks.mode, locks.lock_type);
                    match lock_rec_read_check_and_lock(&mtr, b, rec, index, &offsets, sel, lock, LOCK_REC_NOT_GAP, trx)
                    {
                        Ok(_) => (),
                        Err(dberr_t::DB_SKIP_LOCKED) => continue,
                        Err(e) => {
                            self.matches.clear();
                            self.path.lock().push(page_no);
                            return Err(e);
                        }
                    }
                }
                self.matches.push((rec_copy(page, rec, &offsets), offsets.extra_size()));
            }
            if !self.matches.is_empty() {
                return Ok(true);
            }
        }
    }

    /// `rtr_pcur_move_to_next`: the next record, a copy with its origin, and `PAGE_MAX_TRX_ID` of its page
    pub(crate) fn move_to_next(
        &mut self,
        index: &dict_index_t,
        key: &Mbr,
        mode: page_cur_mode_t,
        locks: &rtr_locks_t,
        trx: &trx_t,
    ) -> DbResult<Option<(Vec<u8>, usize, trx_id_t)>> {
        if self.matches.is_empty() && !self.next_leaf(index, key, mode, locks, trx)? {
            return Ok(None);
        }
        Ok(self.matches.pop().map(|(v, o)| (v, o, self.max_trx_id)))
    }

    /// The record last given is to come again.
    pub(crate) fn push_back(&mut self, rec: Vec<u8>, origin: usize) {
        self.matches.push((rec, origin));
    }

    /// For another search
    pub(crate) fn restart(&mut self, index: &dict_index_t) {
        *self = Self::new(index);
    }
}
