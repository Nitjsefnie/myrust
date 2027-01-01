// Copyright (c) 1994, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/btr/btr0cur.cc, storage/innobase/include/btr0cur.h,
// storage/innobase/include/btr0cur.ic, storage/innobase/include/btr0types.h.
//! Finding a place in a B-tree, and changing records there.

//!
//! Latches: a tree has a latch, a page has one. Who looks for a record or changes a leaf page has S on the tree while he
//! goes down with S on each page, and gives up both when he has the leaf. Who changes the shape of the tree has SX on
//! it, so that he is the only one, and X on those pages above the leaves that he may change; S on the others only while
//! he reads them, as others may read them too.

use crate::btr0btr::*;
use crate::btr0pcur::*;
use crate::data0data::*;
use crate::data0type::*;
use crate::db0err::*;
use crate::dict0dict::*;
use crate::dict0mem::*;
use crate::fil0fil::*;
use crate::fil0types::*;
use crate::fsp0fsp::*;
use crate::gis0rtree::*;
use crate::gis0sea::*;
use crate::ibuf0ibuf::*;
use crate::lob0impl::*;
use crate::lob0purge::*;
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
use crate::row0row::*;
use crate::row0upd::*;
use crate::sync0rw::*;
use crate::sync0types::*;
use crate::trx0rec::*;
use crate::trx0trx::*;
use crate::univ::*;

/// Flags of the functions that change records
pub const BTR_NO_UNDO_LOG_FLAG: u32 = 1;
pub const BTR_NO_LOCKING_FLAG: u32 = 2;
/// The update writes the system columns itself: rollback and online DDL.
pub const BTR_KEEP_SYS_FLAG: u32 = 4;
pub const BTR_KEEP_POS_FLAG: u32 = 8;
pub const BTR_CREATE_FLAG: u32 = 16;
pub const BTR_KEEP_IBUF_BITMAP: u32 = 32;

/// `btr_cur_del_mark_set_clust_rec_log`
pub fn btr_cur_del_mark_set_clust_rec_log(
    page: &[u8],
    rec: usize,
    index: &dict_index_t,
    trx_id: trx_id_t,
    roll_ptr: roll_ptr_t,
    log: &mut mlog_t,
) {
    if let Some(b) = mlog_open_and_write_index(log, page, index, MLOG_REC_CLUST_DELETE_MARK) {
        b.extend_from_slice(&[0, 1]);
        row_upd_write_sys_vals_to_log(b, index, trx_id, roll_ptr);
        b.extend_from_slice(&(rec as u16).to_be_bytes());
    }
}

fn parse_offset(r: &mut Reader<'_>) -> Option<usize> {
    r.u16().filter(|&o| o < srv_page_size())
}

pub fn btr_cur_parse_del_mark_set_clust_rec(
    r: &mut Reader<'_>,
    page: Option<&mut [u8]>,
    index: &dict_index_t,
    zip: Option<&zip_ref>,
) -> Option<()> {
    let (flags, val) = (r.u8()? as u32, r.u8()?);
    let (pos, trx_id, roll_ptr) = row_upd_parse_sys_vals(r)?;
    let rec = parse_offset(r)?;
    if let Some(p) = page {
        btr_rec_set_deleted_flag(p, rec, index.table.is_comp(), val != 0, zip);
        if flags & BTR_KEEP_SYS_FLAG == 0 {
            let mut offsets = Offsets::new();
            rec_get_offsets(p, rec, index, &mut offsets, ULINT_UNDEFINED);
            row_upd_rec_sys_fields_in_recovery(p, rec, &offsets, pos, trx_id, roll_ptr);
            write_sys_fields_zip(p, rec, index, &offsets, zip);
        }
    }
    Some(())
}

/// `btr_rec_set_deleted_flag`
fn btr_rec_set_deleted_flag(page: &mut [u8], rec: usize, comp: bool, val: bool, zip: Option<&zip_ref>) {
    rec_set_deleted_flag(page, rec, comp, val);
    if let Some(zip) = zip {
        page_zip_rec_set_deleted(&mut zip.lock(), rec, val);
    }
}

/// `DB_TRX_ID` and `DB_ROLL_PTR` of the page go into its compressed form.
fn write_sys_fields_zip(page: &[u8], rec: usize, index: &dict_index_t, offsets: &Offsets, zip: Option<&zip_ref>) {
    if let Some(zip) = zip {
        let at = offsets.nth(index, index.get_sys_col_pos(DATA_TRX_ID)).0;
        page_zip_write_trx_id_and_roll_ptr(&mut zip.lock(), page, rec, at);
    }
}

/// `btr_rec_set_deleted_flag` with `btr_cur_del_mark_set_sec_rec_log`
pub fn btr_cur_del_mark_set_sec_rec_low(page: &mut [u8], rec: usize, val: bool, log: &mut mlog_t) {
    let comp = crate::page0page::page_is_comp(page);
    btr_rec_set_deleted_flag(page, rec, comp, val, log.zip.as_ref());
    if let Some(b) = mlog_open(log, page, MLOG_REC_SEC_DELETE_MARK) {
        b.push(val as u8);
        b.extend_from_slice(&(rec as u16).to_be_bytes());
    }
}

pub fn btr_cur_parse_del_mark_set_sec_rec(
    r: &mut Reader<'_>,
    page: Option<&mut [u8]>,
    zip: Option<&zip_ref>,
) -> Option<()> {
    let val = r.u8()? != 0;
    let rec = parse_offset(r)?;
    if let Some(p) = page {
        btr_rec_set_deleted_flag(p, rec, page_is_comp(p), val, zip);
    }
    Some(())
}

/// `btr_cur_update_in_place_log`
#[allow(clippy::too_many_arguments)]
pub fn btr_cur_update_in_place_log(
    flags: u32,
    page: &[u8],
    rec: usize,
    index: &dict_index_t,
    update: &upd_t,
    trx_id: trx_id_t,
    roll_ptr: roll_ptr_t,
    log: &mut mlog_t,
) {
    let Some(b) = mlog_open_and_write_index(log, page, index, MLOG_REC_UPDATE_IN_PLACE) else {
        return;
    };
    b.push(flags as u8);
    if index.is_clustered() {
        row_upd_write_sys_vals_to_log(b, index, trx_id, roll_ptr);
    } else {
        // Position 0, roll pointer 0, transaction 0
        b.extend_from_slice(&[0; 1 + 7 + 5]);
    }
    b.extend_from_slice(&(rec as u16).to_be_bytes());
    row_upd_index_write_log(b, update);
}

pub fn btr_cur_parse_update_in_place(
    r: &mut Reader<'_>,
    page: Option<&mut [u8]>,
    index: &dict_index_t,
    zip: Option<&zip_ref>,
) -> Option<()> {
    let flags = r.u8()? as u32;
    let (pos, trx_id, roll_ptr) = row_upd_parse_sys_vals(r)?;
    let rec = parse_offset(r)?;
    let update = row_upd_index_parse(r, index)?;
    if let Some(p) = page {
        let mut offsets = Offsets::new();
        rec_get_offsets(p, rec, index, &mut offsets, ULINT_UNDEFINED);
        if flags & BTR_KEEP_SYS_FLAG == 0 {
            row_upd_rec_sys_fields_in_recovery(p, rec, &offsets, pos, trx_id, roll_ptr);
            write_sys_fields_zip(p, rec, index, &offsets, zip);
        }
        row_upd_rec_in_place(p, rec, index, &offsets, &update);
        if let Some(zip) = zip {
            page_zip_write_rec(&mut zip.lock(), p, rec, index, &offsets, false);
        }
    }
    Some(())
}

/// Latch modes
pub const BTR_SEARCH_LEAF: u32 = RW_S_LATCH;
pub const BTR_MODIFY_LEAF: u32 = RW_X_LATCH;
/// Start modifying the whole tree.
pub const BTR_MODIFY_TREE: u32 = 33;
/// Go on with it.
pub const BTR_CONT_MODIFY_TREE: u32 = 34;
/// The leaf and the one to its left
pub const BTR_SEARCH_PREV: u32 = 35;
pub const BTR_MODIFY_PREV: u32 = 36;
pub const BTR_SEARCH_TREE: u32 = 37;
pub const BTR_CONT_SEARCH_TREE: u32 = 38;
/// Flags of a latch mode. The caller has S on the tree and keeps it.
pub const BTR_ALREADY_S_LATCHED: u32 = 16384;
/// With `BTR_MODIFY_TREE`: only an insert, or only a delete, will follow.
pub const BTR_LATCH_FOR_INSERT: u32 = 32768;
pub const BTR_LATCH_FOR_DELETE: u32 = 65536;
/// With `BTR_MODIFY_LEAF`: pages of LOBs will be allocated or freed.
pub const BTR_MODIFY_EXTERNAL: u32 = 262144;
/// The entry of an R-tree that is not marked deleted: `row_search_index_entry`
pub const BTR_RTREE_DELETE_MARK: u32 = 524288;
const BTR_MODE_MASK: u32 = 255;

pub fn BTR_LATCH_MODE_WITHOUT_FLAGS(mode: u32) -> u32 {
    mode & BTR_MODE_MASK
}

/// `btr_intention_t`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum btr_intention_t {
    DELETE,
    BOTH,
    INSERT,
}

/// A place in a tree. The page is held by the mini-transaction that searched.
#[derive(Clone, Copy, Debug)]
pub struct btr_cur_t {
    pub block: block_t,
    pub rec: usize,
    /// How far the key searched for agrees with the record after the place and with the one before
    pub up_match: usize,
    pub low_match: usize,
    /// Levels of the tree
    pub tree_height: usize,
    /// The page to the left, for `BTR_SEARCH_PREV` and `BTR_MODIFY_PREV`
    pub left_block: Option<block_t>,
}

impl Default for btr_cur_t {
    fn default() -> Self {
        btr_cur_t {
            block: block_t::NONE,
            rec: 0,
            up_match: 0,
            low_match: 0,
            tree_height: 0,
            left_block: None,
        }
    }
}

impl btr_cur_t {
    pub fn at(block: block_t, rec: usize) -> Self {
        btr_cur_t {
            block,
            rec,
            ..Default::default()
        }
    }

    /// `rec_get_offsets` of the record it is on
    pub fn get_offsets(&self, mtr: &mtr_t, index: &dict_index_t, offsets: &mut Offsets) {
        rec_get_offsets(mtr.page(self.block), self.rec, index, offsets, ULINT_UNDEFINED);
    }
}

/// `btr_path_t`: where a search went through a level, for estimates of the number of rows
#[derive(Clone, Copy, Debug)]
pub struct btr_path_t {
    pub nth_rec: usize,
    pub n_recs: usize,
    pub page_no: page_no_t,
    pub page_level: usize,
}

/// What a descent looks for
#[derive(Clone, Copy)]
enum Target<'a> {
    Tuple(&'a dtuple_t, page_cur_mode_t),
    /// Before the first record, or behind the last
    Side {
        left: bool,
    },
    Random,
}

struct Descent<'a, 'p> {
    index: &'a dict_index_t,
    level: usize,
    target: Target<'a>,
    m: page_match_t,
    offsets: Offsets,
    path: Option<&'p mut Vec<btr_path_t>>,
}

pub fn btr_page_get_next(page: &[u8]) -> page_no_t {
    mach_read_from_4(page, FIL_PAGE_NEXT)
}

pub fn btr_page_get_prev(page: &[u8]) -> page_no_t {
    mach_read_from_4(page, FIL_PAGE_PREV)
}

impl Descent<'_, '_> {
    fn id(&self, page_no: page_no_t) -> page_id_t {
        page_id_t::new(self.index.space, page_no)
    }

    fn get(&self, mtr: &mut mtr_t, page_no: page_no_t, latch: u32) -> DbResult<block_t> {
        let b = mtr.page_get_level(self.id(page_no), latch, SYNC_TREE_NODE)?;
        // `btr_assert_not_corrupted`
        let page = mtr.page(b);
        if !fil_page_index_page_check(page) || page_get_index_id(page) != self.index.id {
            mtr.release_page(b);
            return Err(dberr_t::DB_INDEX_CORRUPT);
        }
        Ok(b)
    }

    /// The place in the page; on the way down (`!last`) that of the pointer to follow
    fn pick(&mut self, page: &[u8], last: bool) -> usize {
        let rec = match self.target {
            Target::Tuple(tuple, mode) => {
                let mode = match mode {
                    PAGE_CUR_GE if !last => PAGE_CUR_L,
                    PAGE_CUR_G if !last => PAGE_CUR_LE,
                    m => m,
                };
                page_cur_search_with_match(page, self.index, tuple, mode, &mut self.m, &mut self.offsets)
            }
            Target::Side { left } => {
                let end = if left {
                    page_get_infimum_offset(page)
                } else {
                    page_get_supremum_offset(page)
                };
                match (last, left) {
                    (true, _) => end,
                    (false, true) => page_rec_get_next(page, end),
                    (false, false) => page_rec_get_prev(page, end),
                }
            }
            Target::Random => page_cur_open_on_rnd_user_rec(page),
        };
        if let Some(path) = &mut self.path {
            // `btr_cur_add_path_info`
            path.push(btr_path_t {
                nth_rec: page_rec_get_n_recs_before(page, rec),
                n_recs: page_get_n_recs(page),
                page_no: page_get_page_no(page),
                page_level: page_get_level(page),
            });
        }
        rec
    }

    fn child(&mut self, page: &[u8], rec: usize) -> DbResult<page_no_t> {
        if !page_rec_is_user_rec(rec) {
            return Err(dberr_t::DB_INDEX_CORRUPT);
        }
        rec_get_offsets(page, rec, self.index, &mut self.offsets, ULINT_UNDEFINED);
        Ok(btr_node_ptr_get_child_page_no(page, rec, &self.offsets))
    }

    fn done(&self, cursor: &mut btr_cur_t, block: block_t, rec: usize, root_height: usize) {
        *cursor = btr_cur_t {
            block,
            rec,
            up_match: self.m.up_match,
            low_match: self.m.low_match,
            tree_height: root_height + 1,
            left_block: cursor.left_block,
        };
    }

    /// Down to a page that is read, or to a leaf that is changed
    fn go_to_leaf(&mut self, mtr: &mut mtr_t, latch_mode: u32, cursor: &mut btr_cur_t) -> DbResult<()> {
        let mode = BTR_LATCH_MODE_WITHOUT_FLAGS(latch_mode);
        let by_caller = latch_mode & BTR_ALREADY_S_LATCHED != 0;
        let external = latch_mode & BTR_MODIFY_EXTERNAL != 0;
        let savepoint = mtr.get_savepoint();
        if external {
            mtr.sx_lock_index(self.index);
        } else if !by_caller {
            mtr.s_lock_index(self.index);
        }
        let want = match mode {
            BTR_MODIFY_LEAF | BTR_MODIFY_PREV => RW_X_LATCH,
            _ => RW_S_LATCH,
        };
        let prev = matches!(mode, BTR_SEARCH_PREV | BTR_MODIFY_PREV);
        cursor.left_block = None;
        let mut held = [block_t::NONE; BTR_MAX_LEVELS];
        let mut n_held = 0;
        let upper = if external { RW_SX_LATCH } else { RW_S_LATCH };
        let mut root_latch = upper;
        let mut page_no = self.index.page;
        let mut height = None;
        let mut root_height = 0;
        let block = loop {
            let b = match height {
                None => self.get(mtr, page_no, root_latch)?,
                Some(0) if prev => self.latch_prev(mtr, page_no, want, cursor)?,
                Some(0) => self.get(mtr, page_no, want)?,
                Some(_) => self.get(mtr, page_no, RW_S_LATCH)?,
            };
            let page = mtr.page(b);
            if height.is_none() {
                // The tree can have grown while the root was not latched.
                let right = if page_is_leaf(page) { want } else { upper };
                if root_latch != right {
                    mtr.release_page(b);
                    root_latch = right;
                    continue;
                }
                btr_remember_segs(page, self.index);
                root_height = page_get_level(page);
                if root_height < self.level {
                    return Err(dberr_t::DB_INDEX_CORRUPT);
                }
                height = Some(root_height);
            }
            let h = height.unwrap();
            if page_get_level(mtr.page(b)) != h || n_held == BTR_MAX_LEVELS {
                return Err(dberr_t::DB_INDEX_CORRUPT);
            }
            if h == self.level {
                break b;
            }
            let page = mtr.page(b);
            let rec = self.pick(page, false);
            page_no = self.child(page, rec)?;
            held[n_held] = b;
            n_held += 1;
            height = Some(h - 1);
        };
        if self.level == 0 || by_caller {
            if self.level == 0 && !by_caller && !external {
                mtr.release_between(savepoint, savepoint + 1);
            }
            for &b in &held[(external as usize).min(n_held)..n_held] {
                mtr.release_page(b);
            }
        }
        let rec = self.pick(mtr.page(block), true);
        self.done(cursor, block, rec, root_height);
        Ok(())
    }

    /// Latches a leaf and the one to its left, which may hang on another page above: that can change meanwhile.
    fn latch_prev(&self, mtr: &mut mtr_t, page_no: page_no_t, want: u32, cursor: &mut btr_cur_t) -> DbResult<block_t> {
        loop {
            let b = self.get(mtr, page_no, RW_S_LATCH)?;
            let left = btr_page_get_prev(mtr.page(b));
            mtr.release_page(b);
            cursor.left_block = match left {
                FIL_NULL => None,
                _ => Some(self.get(mtr, left, want)?),
            };
            let b = self.get(mtr, page_no, want)?;
            if btr_page_get_prev(mtr.page(b)) == left {
                return Ok(b);
            }
            mtr.release_page(b);
            if let Some(l) = cursor.left_block.take() {
                mtr.release_page(l);
            }
        }
    }

    /// Down with SX on the tree, to change its shape
    fn go_to_tree(&mut self, mtr: &mut mtr_t, latch_mode: u32, cursor: &mut btr_cur_t) -> DbResult<()> {
        let mode = BTR_LATCH_MODE_WITHOUT_FLAGS(latch_mode);
        let mut intention = match latch_mode & (BTR_LATCH_FOR_INSERT | BTR_LATCH_FOR_DELETE) {
            BTR_LATCH_FOR_INSERT => btr_intention_t::INSERT,
            BTR_LATCH_FOR_DELETE => btr_intention_t::DELETE,
            _ => btr_intention_t::BOTH,
        };
        let modify = mode == BTR_MODIFY_TREE;
        if modify {
            mtr.sx_lock_index(self.index);
        }
        let node_ptr_max_size = if modify {
            dict_index_node_ptr_max_size(self.index)
        } else {
            0
        };
        // With this on the way down more will be latched than the change itself needs, but nothing after it began.
        let mut path: Vec<page_no_t> = Vec::with_capacity(8);
        loop {
            path.clear();
            self.m = page_match_t::default();
            if let Some(p) = &mut self.path {
                p.clear();
            }
            let mut n_releases = 0;
            let mut same_key_root = false;
            let mut page_no = self.index.page;
            let mut height = None;
            let mut opposite = false;
            let mut root_height = 0;
            let mut latched: Vec<block_t> = Vec::new();
            while height != Some(self.level) {
                let b = self.get(mtr, page_no, RW_S_LATCH)?;
                let page = mtr.page(b);
                let h = *height.get_or_insert(page_get_level(page));
                if page_get_level(page) != h || h < self.level || path.len() >= BTR_MAX_LEVELS {
                    return Err(dberr_t::DB_INDEX_CORRUPT);
                }
                if path.is_empty() {
                    btr_remember_segs(page, self.index);
                    root_height = h;
                }
                if h == self.level {
                    mtr.release_page(b);
                    break;
                }
                let rec = self.pick(page, false);
                let child = self.child(page, rec)?;
                if modify && self.need_opposite_intention(page, intention, rec) {
                    opposite = true;
                } else if modify {
                    if !same_key_root && intention == btr_intention_t::BOTH && !self.index.is_unique() {
                        same_key_root = self.is_same_key_root(page, rec);
                    }
                    if !same_key_root && !self.will_modify_tree(page, intention, rec, node_ptr_max_size) {
                        n_releases = path.len();
                    }
                }
                mtr.release_page(b);
                if opposite {
                    break;
                }
                path.push(page_no);
                page_no = child;
                height = Some(h - 1);
            }
            if opposite {
                intention = btr_intention_t::BOTH;
                continue;
            }
            // Nobody else can change these pages: they are as they were read.
            if modify && !path.is_empty() {
                if n_releases > 0 {
                    latched.push(self.get(mtr, path[0], RW_SX_LATCH)?);
                }
                for &p in &path[n_releases..] {
                    latched.push(self.get(mtr, p, RW_X_LATCH)?);
                }
            }
            let mut siblings = (FIL_NULL, FIL_NULL);
            if modify && self.level == 0 {
                let b = self.get(mtr, page_no, RW_S_LATCH)?;
                siblings = (btr_page_get_prev(mtr.page(b)), btr_page_get_next(mtr.page(b)));
                mtr.release_page(b);
            }
            if siblings.0 != FIL_NULL {
                latched.push(self.get(mtr, siblings.0, RW_X_LATCH)?);
            }
            let latch = if mode == BTR_CONT_SEARCH_TREE {
                RW_SX_LATCH
            } else {
                RW_X_LATCH
            };
            // Who reads may hold this page and wait for one below that is latched already.
            debug_assert!(
                mode != BTR_CONT_MODIFY_TREE
                    || mtr
                        .memo_contains_page(self.id(page_no))
                        .is_none_or(|b| mtr.latch_of(b) == RW_X_LATCH),
                "page {page_no} of index {} was not to be changed",
                self.index.name
            );
            let block = self.get(mtr, page_no, latch)?;
            if siblings.1 != FIL_NULL {
                latched.push(self.get(mtr, siblings.1, RW_X_LATCH)?);
            }
            let page = mtr.page(block);
            let rec = self.pick(page, true);
            if modify
                && matches!(self.target, Target::Tuple(..))
                && intention == btr_intention_t::INSERT
                && btr_page_get_next(page) != FIL_NULL
                && page_rec_is_last(page, rec)
            {
                // The record may go to the page to the right, and the pointer to that one then changes.
                intention = btr_intention_t::BOTH;
                mtr.release_page(block);
                latched.iter().rev().for_each(|&b| mtr.release_page(b));
                continue;
            }
            cursor.left_block = None;
            self.done(cursor, block, rec, root_height);
            return Ok(());
        }
    }

    /// `btr_cur_need_opposite_intention`: whether an insert will also delete a pointer, or the other way round
    fn need_opposite_intention(&self, page: &[u8], intention: btr_intention_t, rec: usize) -> bool {
        let last = || btr_page_get_next(page) != FIL_NULL && page_rec_is_last(page, rec);
        match intention {
            btr_intention_t::DELETE => btr_page_get_prev(page) != FIL_NULL && page_rec_is_first(page, rec) || last(),
            btr_intention_t::INSERT => last(),
            btr_intention_t::BOTH => false,
        }
    }

    /// `btr_cur_will_modify_tree`: whether a change below may change this page, or a page above
    fn will_modify_tree(&self, page: &[u8], intention: btr_intention_t, rec: usize, rec_size: usize) -> bool {
        use btr_intention_t::*;
        if intention != INSERT {
            let mut margin = rec_size;
            if intention == BOTH {
                // How many pointers of this page can go when a leaf goes
                let level = page_get_level(page);
                let max_nodes_deleted = match level {
                    0 => 0,
                    1..=7 => 1 << (level - 1),
                    _ => 64,
                };
                if page_get_n_recs(page) <= max_nodes_deleted * 2 || page_rec_is_first(page, rec) {
                    return true;
                }
                let at_most = |l, r| page_rec_distance_is_at_most(page, l, r, max_nodes_deleted);
                if btr_page_get_prev(page) != FIL_NULL && at_most(page_get_infimum_offset(page), rec)
                    || btr_page_get_next(page) != FIL_NULL && at_most(rec, page_get_supremum_offset(page))
                {
                    return true;
                }
                margin = rec_size.saturating_mul(max_nodes_deleted);
            }
            if page_get_data_size(page) < margin.saturating_add(BTR_CUR_PAGE_COMPRESS_LIMIT(self.index))
                || btr_page_get_next(page) == FIL_NULL && btr_page_get_prev(page) == FIL_NULL
            {
                return true;
            }
        }
        if intention != DELETE {
            let zip_size = self.index.table.zip_size();
            if zip_size != 0 {
                let used = page_get_data_size(page) + page_dir_calc_reserved_space(page_get_n_recs(page) + 2) + 1;
                if page_zip_empty_size(self.index.n_fields, zip_size) < rec_size.saturating_mul(2).saturating_add(used)
                {
                    return true;
                }
            }
            // The node pointers of a split and those that follow from it
            let max_size = page_get_max_insert_size_after_reorganize(page, 2);
            if max_size < rec_size.saturating_add(BTR_CUR_PAGE_REORGANIZE_LIMIT())
                || max_size < rec_size.saturating_mul(2)
            {
                return true;
            }
        }
        false
    }

    /// Whether so many equal keys follow each other that the way down for a pointer may be another one than that for
    /// the key
    fn is_same_key_root(&self, page: &[u8], rec: usize) -> bool {
        let n = self.offsets.n_fields() - 1;
        if self.m.up_match < n && self.m.low_match < n {
            return false;
        }
        let first = page_rec_get_next(page, page_get_infimum_offset(page));
        let last = page_rec_get_prev(page, page_get_supremum_offset(page));
        let mut offsets = Offsets::new();
        rec == first
            || rec == last
            || [first, last].into_iter().any(|r| {
                rec_get_offsets(page, r, self.index, &mut offsets, ULINT_UNDEFINED);
                let (a, b) = ((page, rec, &self.offsets), (page, r, &offsets));
                cmp_rec_rec_with_match(a, b, self.index, false, false, false).1 >= n
            })
    }

    fn go(mut self, mtr: &mut mtr_t, latch_mode: u32, cursor: &mut btr_cur_t) -> DbResult<()> {
        if self.index.is_spatial() {
            return Err(dberr_t::DB_UNSUPPORTED);
        }
        match BTR_LATCH_MODE_WITHOUT_FLAGS(latch_mode) {
            BTR_MODIFY_TREE | BTR_CONT_MODIFY_TREE | BTR_CONT_SEARCH_TREE => self.go_to_tree(mtr, latch_mode, cursor),
            _ => self.go_to_leaf(mtr, latch_mode, cursor),
        }
    }
}

/// `BTR_MAX_LEVELS`
pub const BTR_MAX_LEVELS: usize = 100;

/// `BTR_CUR_PAGE_REORGANIZE_LIMIT`: less room than this is not worth a reorganization.
pub fn BTR_CUR_PAGE_REORGANIZE_LIMIT() -> usize {
    srv_page_size() / 32
}

/// `BTR_CUR_PAGE_COMPRESS_LIMIT`: a page with less data than this is merged with another.
pub fn BTR_CUR_PAGE_COMPRESS_LIMIT(index: &dict_index_t) -> usize {
    srv_page_size() * index.merge_threshold as usize / 100
}

/// Searches the tree for `tuple` and puts the cursor on a record of level `level`, as `mode` says. Level 0 are the
/// leaves; on the levels above `mode` has to be `PAGE_CUR_LE`. `BTR_MODIFY_TREE` and what goes on with it leave all pages
/// latched that a change can reach.
pub fn btr_cur_search_to_nth_level(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    level: usize,
    tuple: &dtuple_t,
    mode: page_cur_mode_t,
    latch_mode: u32,
    cursor: &mut btr_cur_t,
) -> DbResult<()> {
    btr_cur_search_path(mtr, index, level, tuple, mode, latch_mode, cursor, None)
}

/// The same, with the way it went: `BTR_ESTIMATE`
#[allow(clippy::too_many_arguments)]
pub(crate) fn btr_cur_search_path(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    level: usize,
    tuple: &dtuple_t,
    mode: page_cur_mode_t,
    latch_mode: u32,
    cursor: &mut btr_cur_t,
    path: Option<&mut Vec<btr_path_t>>,
) -> DbResult<()> {
    debug_assert!(level == 0 || mode == PAGE_CUR_LE);
    let target = Target::Tuple(tuple, mode);
    descent(index, level, target, path).go(mtr, latch_mode, cursor)
}

fn descent<'a, 'p>(
    index: &'a dict_index_t,
    level: usize,
    target: Target<'a>,
    path: Option<&'p mut Vec<btr_path_t>>,
) -> Descent<'a, 'p> {
    Descent {
        index,
        level,
        target,
        m: Default::default(),
        offsets: Offsets::new(),
        path,
    }
}

/// `btr_cur_open_at_index_side`: before the first record of a level, or behind its last
pub fn btr_cur_open_at_index_side(
    mtr: &mut mtr_t,
    from_left: bool,
    index: &dict_index_t,
    level: usize,
    mut latch_mode: u32,
    cursor: &mut btr_cur_t,
    path: Option<&mut Vec<btr_path_t>>,
) -> DbResult<()> {
    latch_mode = match BTR_LATCH_MODE_WITHOUT_FLAGS(latch_mode) {
        BTR_SEARCH_PREV => latch_mode & !BTR_MODE_MASK | BTR_SEARCH_LEAF,
        BTR_MODIFY_PREV => latch_mode & !BTR_MODE_MASK | BTR_MODIFY_LEAF,
        _ => latch_mode,
    };
    descent(index, level, Target::Side { left: from_left }, path).go(mtr, latch_mode, cursor)
}

/// `btr_cur_open_at_rnd_pos`: a random record
pub fn btr_cur_open_at_rnd_pos(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    latch_mode: u32,
    cursor: &mut btr_cur_t,
) -> DbResult<()> {
    descent(index, 0, Target::Random, None).go(mtr, latch_mode, cursor)
}

/// `btr_cur_insert_if_possible`: after the record of the cursor, if need be after a reorganization. The cursor stays.
fn btr_cur_insert_if_possible(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    cursor: &mut btr_cur_t,
    tuple: &dtuple_t,
    offsets: &mut Offsets,
) -> Option<usize> {
    let (b, buf) = (cursor.block, &mut Vec::new());
    // Nothing is changed, and nothing logged, if it does not fit.
    let r = btr_page_cur_tuple_insert(mtr, b, &mut cursor.rec, index, tuple, buf, offsets);
    if r.is_some() || index.table.zip_ssize() != 0 || !btr_page_reorganize(mtr, b, &mut cursor.rec, index) {
        return r;
    }
    btr_page_cur_tuple_insert(mtr, b, &mut cursor.rec, index, tuple, buf, offsets)
}

/// Whether [`page_cur_insert_rec_low`] will find `size` bytes: on the free list or at the top of the heap
pub(crate) fn page_has_room(page: &[u8], index: &dict_index_t, size: usize) -> bool {
    if page_get_max_insert_size(page, 1) >= size {
        return true;
    }
    let free = page_header_get_field(page, PAGE_FREE);
    free != 0 && {
        let mut offsets = Offsets::new();
        rec_get_offsets(page, free, index, &mut offsets, ULINT_UNDEFINED);
        offsets.size() >= size
    }
}

/// `btr_cur_ins_lock_and_undo`. Returns whether the record inherits gap locks.
fn btr_cur_ins_lock_and_undo(
    mtr: &mut mtr_t,
    flags: u32,
    index: &dict_index_t,
    cursor: &btr_cur_t,
    entry: &mut dtuple_t,
    mut trx: Option<&mut trx_t>,
) -> DbResult<bool> {
    let mut inherit = false;
    if flags & BTR_NO_LOCKING_FLAG == 0 && !index.table.is_intrinsic() {
        let trx = trx.as_deref_mut().expect("a transaction to lock for");
        if index.is_spatial() {
            lock_prdt_insert_check_and_lock(mtr, cursor.block, &rtr_get_mbr_from_tuple(entry), trx)?;
        } else {
            inherit = lock_rec_insert_check_and_lock(mtr, cursor.block, cursor.rec, index, trx)?;
        }
    }
    if !index.is_clustered() || index.is_ibuf() {
        return Ok(inherit);
    }
    let roll_ptr = if flags & BTR_NO_UNDO_LOG_FLAG != 0 {
        0
    } else {
        let trx = trx.expect("a transaction to undo for");
        trx_undo_report_row_operation(trx, index, UndoOp::Insert(entry))?
    };
    if flags & BTR_KEEP_SYS_FLAG == 0 && !index.table.is_intrinsic() {
        row_upd_index_entry_sys_field(entry, index, DATA_ROLL_PTR, roll_ptr);
    }
    Ok(inherit)
}

/// Inserts `entry` after the cursor's record if that changes no other page. `Err(DB_FAIL)` if not; other errors are the
/// transaction's: a wait for a lock, a full undo tablespace. The mini-transaction may have only the leaf latched.
/// Returns the record, and the values that did not fit and are to be stored externally.
pub fn btr_cur_optimistic_insert(
    mtr: &mut mtr_t,
    flags: u32,
    index: &dict_index_t,
    cursor: &mut btr_cur_t,
    offsets: &mut Offsets,
    entry: &mut dtuple_t,
    trx: Option<&mut trx_t>,
) -> DbResult<(usize, Option<big_rec_t>)> {
    let b = cursor.block;
    let mut big_rec = None;
    let mut rec_size = rec_get_converted_size(index, entry);
    let zip_size = index.table.zip_size();
    if page_zip_rec_needs_ext(rec_size, index.table.is_comp(), entry.fields.len(), zip_size) {
        let vec = dtuple_convert_big_rec(index, entry, |_| None).ok_or(dberr_t::DB_TOO_BIG_RECORD)?;
        big_rec = Some(vec);
        rec_size = rec_get_converted_size(index, entry);
    }
    let undo = |entry: &mut dtuple_t, big_rec| {
        if let Some(v) = big_rec {
            dtuple_convert_back_big_rec(entry, v);
        }
    };
    if zip_size != 0 && page_zip_is_too_big(index, entry, zip_size) {
        undo(entry, big_rec);
        return Err(dberr_t::DB_TOO_BIG_RECORD);
    }
    let page = mtr.page(b);
    let leaf = page_is_leaf(page);
    let max_size = page_get_max_insert_size_after_reorganize(page, 1);
    // A page with little room is split even if the record would fit after a reorganization: the next one would not.
    let no_room = if page_has_garbage(page) {
        (max_size < rec_size || max_size < BTR_CUR_PAGE_REORGANIZE_LIMIT())
            && page_get_n_recs(page) > 1
            && page_get_max_insert_size(page, 1) < rec_size
    } else {
        max_size < rec_size
    };
    // Records that come in order leave a share of the page free, for later updates.
    let keep_free = leaf
        && zip_size == 0
        && index.is_clustered()
        && page_get_n_recs(page) >= 2
        && srv_page_size() / 16 + rec_size > max_size
        && (btr_page_get_split_rec_to_right(page, cursor.rec).is_some()
            || btr_page_get_split_rec_to_left(page, cursor.rec).is_some());
    let would_not_compress =
        leaf && zip_size != 0 && page_get_data_size(page) + rec_size >= dict_index_zip_pad_optimal_page_size(index);
    if no_room || keep_free || would_not_compress {
        undo(entry, big_rec);
        return Err(dberr_t::DB_FAIL);
    }
    let inherit = match btr_cur_ins_lock_and_undo(mtr, flags, index, cursor, entry, trx) {
        Ok(i) => i,
        Err(e) => {
            undo(entry, big_rec);
            return Err(e);
        }
    };
    let inserted = btr_cur_insert_if_possible(mtr, index, cursor, entry, offsets);
    if inserted.is_none() && zip_size != 0 {
        if leaf && !index.is_clustered() {
            ibuf_reset_free_bits(mtr.id(b))?;
        }
        undo(entry, big_rec);
        return Err(dberr_t::DB_FAIL);
    }
    let Some(rec) = inserted else {
        panic!(
            "a record of {rec_size} bytes does not fit {}, which has room for {max_size}",
            mtr.id(b)
        );
    };
    if flags & BTR_NO_LOCKING_FLAG == 0 && inherit {
        lock_update_insert(mtr, b, rec);
    }
    if leaf && !index.is_clustered() && !index.table.is_temporary() {
        if zip_size != 0 {
            ibuf_update_free_bits_zip(mtr, b)?;
        } else {
            ibuf_update_free_bits_if_full(mtr, b, max_size, rec_size + PAGE_DIR_SLOT_SIZE)?;
        }
    }
    Ok((rec, big_rec))
}

/// Inserts `entry` by splitting the page. The tree and the pages have to be latched as `BTR_MODIFY_TREE` does it. The
/// optimistic insert must have failed. Leaves the cursor on the record before the new one.
pub fn btr_cur_pessimistic_insert(
    mtr: &mut mtr_t,
    flags: u32,
    index: &dict_index_t,
    cursor: &mut btr_cur_t,
    offsets: &mut Offsets,
    entry: &mut dtuple_t,
    trx: Option<&mut trx_t>,
) -> DbResult<(usize, Option<big_rec_t>)> {
    let trx_id = trx.as_deref().map_or(0, |t| t.id);
    let mut inherit = btr_cur_ins_lock_and_undo(mtr, flags, index, cursor, entry, trx)?;
    let mut n_reserved = 0;
    if flags & BTR_NO_UNDO_LOG_FLAG == 0 || index.table.is_intrinsic() {
        let n_ext = (cursor.tree_height / 16 + 3) as u32;
        n_reserved = fsp_reserve_free_extents(mtr, index.space, n_ext, FSP_NORMAL, 2)?;
    }
    let r = btr_cur_pessimistic_insert_low(mtr, index, cursor, offsets, entry);
    if n_reserved > 0 {
        fil_space_release_free_extents(&*fil_space_acquire(index.space)?, n_reserved);
    }
    let (rec, big_rec) = r?;
    if flags & BTR_NO_LOCKING_FLAG == 0 {
        let b = cursor.block;
        if !index.is_clustered() {
            let (page, log) = mtr.page_mut(b);
            page_update_max_trx_id(page, trx_id, log);
        }
        let page = mtr.page(b);
        // At the start of a page the locks have been set by the split.
        inherit |= !page_rec_is_infimum(cursor.rec) || btr_page_get_prev(page) == FIL_NULL;
        if inherit {
            lock_update_insert(mtr, b, rec);
        }
    }
    Ok((rec, big_rec))
}

fn btr_cur_pessimistic_insert_low(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    cursor: &mut btr_cur_t,
    offsets: &mut Offsets,
    entry: &mut dtuple_t,
) -> DbResult<(usize, Option<big_rec_t>)> {
    let mut big_rec = None;
    let (size, comp) = (rec_get_converted_size(index, entry), index.table.is_comp());
    if page_zip_rec_needs_ext(size, comp, entry.fields.len(), index.table.zip_size()) {
        big_rec = Some(dtuple_convert_big_rec(index, entry, |_| None).ok_or(dberr_t::DB_TOO_BIG_RECORD)?);
    }
    let rec = if mtr.id(cursor.block).page_no == index.page {
        btr_root_raise_and_insert(mtr, index, cursor, offsets, entry)?
    } else {
        btr_page_split_and_insert(mtr, index, cursor, offsets, entry)?
    };
    Ok((rec, big_rec))
}

/// `btr_cur_upd_lock_and_undo`; returns the roll pointer for a record of the clustered index.
fn btr_cur_upd_lock_and_undo(
    mtr: &mut mtr_t,
    flags: u32,
    index: &dict_index_t,
    cursor: &btr_cur_t,
    offsets: &Offsets,
    update: &upd_t,
    cmpl_info: u32,
    trx: Option<&mut trx_t>,
) -> DbResult<roll_ptr_t> {
    let (b, rec) = (cursor.block, cursor.rec);
    let locks = flags & BTR_NO_LOCKING_FLAG == 0 && !index.table.is_intrinsic();
    let undo = index.is_clustered() && flags & BTR_NO_UNDO_LOG_FLAG == 0;
    if !locks && !undo {
        return Ok(0);
    }
    let trx = trx.expect("a transaction to change a record for");
    if locks {
        if !index.is_clustered() {
            lock_sec_rec_modify_check_and_lock(mtr, b, rec, index, trx)?;
        } else {
            lock_clust_rec_modify_check_and_lock(mtr, b, rec, index, offsets, trx)?;
        }
    }
    if !undo {
        return Ok(0);
    }
    let op = UndoOp::Update {
        page: mtr.page(b),
        rec,
        offsets,
        update,
        cmpl_info,
    };
    trx_undo_report_row_operation(trx, index, op)
}

/// `btr_cur_update_alloc_zip`: sees to it that the modification log of a compressed page has room for a record of `length` bytes.
/// The cursor goes with its record. False if it cannot be had.
fn btr_cur_update_alloc_zip(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    cursor: &mut btr_cur_t,
    length: usize,
    create: bool,
) -> DbResult<bool> {
    let b = cursor.block;
    let Some(zip) = mtr.zip(b) else { return Ok(true) };
    let has_room = || page_zip_available(&zip.lock(), index.is_clustered(), length, create);
    if has_room() {
        return Ok(true);
    }
    let page = mtr.page(b);
    if !zip.lock().m_nonempty && !page_has_garbage(page) {
        // It was compressed just now.
        return Ok(false);
    }
    let leaf = page_is_leaf(page);
    if create && leaf && length + page_get_data_size(page) >= dict_index_zip_pad_optimal_page_size(index) {
        return Ok(false);
    }
    if btr_page_reorganize(mtr, b, &mut cursor.rec, index) && has_room() {
        return Ok(true);
    }
    if !index.is_clustered() && !index.table.is_temporary() && leaf {
        ibuf_reset_free_bits(mtr.id(b))?;
    }
    Ok(false)
}

/// `btr_cur_update_in_place`: all new values are as long as the old ones, and none is external.
#[allow(clippy::too_many_arguments)]
pub fn btr_cur_update_in_place(
    mtr: &mut mtr_t,
    flags: u32,
    index: &dict_index_t,
    cursor: &mut btr_cur_t,
    offsets: &mut Offsets,
    update: &upd_t,
    cmpl_info: u32,
    trx: Option<&mut trx_t>,
    trx_id: trx_id_t,
) -> DbResult<()> {
    if !btr_cur_update_alloc_zip(mtr, index, cursor, offsets.size(), false)? {
        return Err(dberr_t::DB_ZIP_OVERFLOW);
    }
    let (b, rec) = (cursor.block, cursor.rec);
    let roll_ptr = btr_cur_upd_lock_and_undo(mtr, flags, index, cursor, offsets, update, cmpl_info, trx)?;
    let comp = offsets.comp();
    let (page, log) = mtr.page_mut(b);
    if flags & BTR_KEEP_SYS_FLAG == 0 && index.is_clustered() && !index.table.is_intrinsic() {
        row_upd_rec_sys_fields(page, rec, index, offsets, trx_id, roll_ptr);
        write_sys_fields_zip(page, rec, index, offsets, log.zip.as_ref());
    }
    let was_delete_marked = rec_get_deleted_flag(page, rec, comp);
    row_upd_rec_in_place(page, rec, index, offsets, update);
    if let Some(zip) = &log.zip {
        page_zip_write_rec(&mut zip.lock(), page, rec, index, offsets, false);
    }
    btr_cur_update_in_place_log(flags, page, rec, index, update, trx_id, roll_ptr, log);
    if was_delete_marked && !rec_get_deleted_flag(page, rec, comp) {
        btr_cur_unmark_extern_fields(page, rec, index, offsets, log);
    }
    let leaf = page_is_leaf(page);
    if index.table.zip_ssize() != 0 && flags & BTR_KEEP_IBUF_BITMAP == 0 && !index.is_clustered() && leaf {
        ibuf_update_free_bits_zip(mtr, b)?;
    }
    Ok(())
}

/// `materialize_instant_default`: whether a changed record gets all fields, those too that were defaults before
fn materialize_instant_default(index: &dict_index_t) -> bool {
    index.row_versions || !index.instant_cols
}

/// The record with the new values
fn btr_cur_updated_entry(
    page: &[u8],
    rec: usize,
    index: &dict_index_t,
    offsets: &Offsets,
    update: &mut upd_t,
) -> dtuple_t {
    let mut entry = dtuple_t::default();
    row_rec_to_index_entry(&mut entry, page, rec, index, offsets);
    row_upd_index_replace_new_col_vals_index_pos(&mut entry, index, update, false);
    if !materialize_instant_default(index) {
        entry.ignore_trailing_default(index);
    }
    entry
}

/// `btr_cur_optimistic_update`: changes a record if that needs no other page and no external values are involved.
/// `DB_OVERFLOW`: it becomes too large for the page. `DB_UNDERFLOW`: the page would become too empty.
#[allow(clippy::too_many_arguments)]
pub fn btr_cur_optimistic_update(
    mtr: &mut mtr_t,
    flags: u32,
    index: &dict_index_t,
    cursor: &mut btr_cur_t,
    offsets: &mut Offsets,
    update: &mut upd_t,
    cmpl_info: u32,
    trx: Option<&mut trx_t>,
    trx_id: trx_id_t,
) -> DbResult<()> {
    let b = cursor.block;
    cursor.get_offsets(mtr, index, offsets);
    if !row_upd_changes_field_size_or_external(index, offsets, update) {
        return btr_cur_update_in_place(mtr, flags, index, cursor, offsets, update, cmpl_info, trx, trx_id);
    }
    if offsets.any_extern() || update.vals.has_ext() {
        return Err(dberr_t::DB_OVERFLOW);
    }
    let page = mtr.page(b);
    let mut entry = btr_cur_updated_entry(page, cursor.rec, index, offsets, update);
    let old_rec_size = offsets.size();
    let new_rec_size = rec_get_converted_size(index, &entry);
    if !btr_cur_update_alloc_zip(mtr, index, cursor, new_rec_size, true)? {
        return Err(dberr_t::DB_ZIP_OVERFLOW);
    }
    let page = mtr.page(b);
    let max_ins_size = page_get_max_insert_size_after_reorganize(page, 1);
    let max_size = match index.table.zip_ssize() {
        0 => old_rec_size + max_ins_size,
        _ => page_get_max_insert_size(page, 1),
    };
    let fits = if new_rec_size >= REC_MAX_DATA_SIZE
        || new_rec_size >= page_get_free_space_of_empty(page.len(), page_is_comp(page)) / 2
    {
        Err(dberr_t::DB_OVERFLOW)
    } else if page_get_data_size(page) - old_rec_size + new_rec_size < BTR_CUR_PAGE_COMPRESS_LIMIT(index) {
        Err(dberr_t::DB_UNDERFLOW)
    } else if !(max_size >= BTR_CUR_PAGE_REORGANIZE_LIMIT() && max_size >= new_rec_size || page_get_n_recs(page) <= 1) {
        Err(dberr_t::DB_OVERFLOW)
    } else {
        Ok(())
    };
    fits?;
    let roll_ptr = btr_cur_upd_lock_and_undo(mtr, flags, index, cursor, offsets, update, cmpl_info, trx)?;
    let locks = !index.table.is_intrinsic();
    if locks {
        lock_rec_store_on_page_infimum(mtr, b, cursor.rec);
    }
    btr_cur_delete_and_step_back(mtr, index, cursor, offsets);
    if flags & BTR_KEEP_SYS_FLAG == 0 && index.is_clustered() && !index.table.is_intrinsic() {
        row_upd_index_entry_sys_field(&mut entry, index, DATA_ROLL_PTR, roll_ptr);
        row_upd_index_entry_sys_field(&mut entry, index, DATA_TRX_ID, trx_id);
    }
    let rec = btr_cur_insert_if_possible(mtr, index, cursor, &entry, offsets).expect("room was made sure of");
    if locks {
        lock_rec_restore_from_page_infimum(mtr, b, rec, mtr.id(b));
    }
    cursor.rec = rec;
    if flags & BTR_KEEP_IBUF_BITMAP == 0
        && !index.is_clustered()
        && !index.table.is_temporary()
        && page_is_leaf(mtr.page(b))
    {
        ibuf_update_free_bits_low(mtr, b, max_ins_size)?;
    }
    Ok(())
}

/// Deletes the cursor's record and puts the cursor on the one before.
fn btr_cur_delete_and_step_back(mtr: &mut mtr_t, index: &dict_index_t, cursor: &mut btr_cur_t, offsets: &Offsets) {
    let (page, log) = mtr.page_mut(cursor.block);
    let next = page_cur_delete_rec(page, cursor.rec, index, offsets, false, log);
    cursor.rec = page_rec_get_prev(page, next);
    mtr.modify_clock_inc(cursor.block);
}

/// `btr_cur_pess_upd_restore_supremum`: the record became the first of its page, and its locks lay on the supremum of
/// the page before.
fn btr_cur_pess_upd_restore_supremum(mtr: &mtr_t, b: block_t, rec: usize) {
    let page = mtr.page(b);
    if !page_rec_is_first(page, rec) {
        return;
    }
    let prev = page_id_t::new(page_get_space_id(page), btr_page_get_prev(page));
    lock_rec_reset_and_inherit_gap_locks(prev, PAGE_HEAP_NO_SUPREMUM, mtr.id(b), page_rec_get_heap_no(page, rec));
}

/// `btr_cur_pessimistic_update`: changes a record where [`btr_cur_optimistic_update`] cannot. The tree and the pages are
/// latched as `BTR_MODIFY_TREE` does it. With `BTR_KEEP_POS_FLAG` the cursor is on the record afterwards. Returns the
/// values to be stored externally, once this mini-transaction has committed or in it.
#[allow(clippy::too_many_arguments)]
pub fn btr_cur_pessimistic_update(
    mtr: &mut mtr_t,
    flags: u32,
    index: &dict_index_t,
    pcur: &mut btr_pcur_t,
    offsets: &mut Offsets,
    update: &mut upd_t,
    cmpl_info: u32,
    mut trx: Option<&mut trx_t>,
    trx_id: trx_id_t,
    undo_no: undo_no_t,
) -> DbResult<Option<big_rec_t>> {
    let optim_err = match btr_cur_optimistic_update(
        mtr,
        flags | BTR_KEEP_IBUF_BITMAP,
        index,
        &mut pcur.btr_cur,
        offsets,
        update,
        cmpl_info,
        trx.as_deref_mut(),
        trx_id,
    ) {
        Ok(()) => return Ok(None),
        Err(e @ (dberr_t::DB_UNDERFLOW | dberr_t::DB_OVERFLOW | dberr_t::DB_ZIP_OVERFLOW)) => e,
        Err(e) => return Err(e),
    };
    let intrinsic = index.table.is_intrinsic();
    let cursor = &pcur.btr_cur;
    cursor.get_offsets(mtr, index, offsets);
    let page = mtr.page(cursor.block);
    let mut entry = btr_cur_updated_entry(page, cursor.rec, index, offsets, update);
    let mut big_rec = None;
    let (size, n_fields) = (rec_get_converted_size(index, &entry), index.n_fields);
    if page_zip_rec_needs_ext(size, offsets.comp(), n_fields, index.table.zip_size()) {
        // A new value that is stored externally keeps the reference of the old one until its own is written.
        let (rec, offs) = (cursor.rec, &*offsets);
        let old_ref = |n: usize| {
            let f = update.find(n).map(|i| update.fields[i])?;
            f.ext_in_old.then(|| {
                let v = rec_get_nth_field(page, rec, offs, index, n).expect("an external value");
                v[v.len() - BTR_EXTERN_FIELD_REF_SIZE..].try_into().unwrap()
            })
        };
        big_rec = Some(dtuple_convert_big_rec(index, &mut entry, old_ref).ok_or(dberr_t::DB_TOO_BIG_RECORD)?);
    }
    let roll_ptr = btr_cur_upd_lock_and_undo(
        mtr,
        flags,
        index,
        cursor,
        offsets,
        update,
        cmpl_info,
        trx.as_deref_mut(),
    )?;
    let last_undo = trx.as_deref().map_or((0, 0), trx_t::last_undo);
    // Purge may free the whole of a value that no part of was kept.
    if offsets.any_extern() {
        mark_not_partially_updatable(mtr, index, cursor.block, cursor.rec, offsets, update, last_undo)?;
    }
    if flags & BTR_NO_UNDO_LOG_FLAG != 0 && offsets.any_extern() && !intrinsic {
        // A rollback: the values the record has now go.
        free_updated_extern_fields(mtr, index, pcur, offsets, trx_id, undo_no, update, big_rec.as_ref())?;
        pcur.btr_cur.get_offsets(mtr, index, offsets);
    }
    let cursor = &mut pcur.btr_cur;
    let mut n_reserved = 0;
    if optim_err == dberr_t::DB_OVERFLOW {
        let n_ext = (cursor.tree_height / 16 + 3) as u32;
        let typ = if flags & BTR_NO_UNDO_LOG_FLAG != 0 {
            FSP_CLEANING
        } else {
            FSP_NORMAL
        };
        n_reserved = fsp_reserve_free_extents(mtr, index.space, n_ext, typ, 2)?;
    }
    if flags & BTR_KEEP_SYS_FLAG == 0 && index.is_clustered() && !intrinsic {
        row_upd_index_entry_sys_field(&mut entry, index, DATA_ROLL_PTR, roll_ptr);
        row_upd_index_entry_sys_field(&mut entry, index, DATA_TRX_ID, trx_id);
    }
    let r = btr_cur_pessimistic_update_low(
        mtr,
        flags,
        index,
        cursor,
        offsets,
        &mut entry,
        big_rec.is_some(),
        trx_id,
    );
    if n_reserved > 0 {
        fil_space_release_free_extents(&*fil_space_acquire(index.space)?, n_reserved);
    }
    r.map(|()| big_rec)
}

#[allow(clippy::too_many_arguments)]
fn btr_cur_pessimistic_update_low(
    mtr: &mut mtr_t,
    flags: u32,
    index: &dict_index_t,
    cursor: &mut btr_cur_t,
    offsets: &mut Offsets,
    entry: &mut dtuple_t,
    has_big_rec: bool,
    trx_id: trx_id_t,
) -> DbResult<()> {
    let (b, locks) = (cursor.block, !index.table.is_intrinsic());
    let old_id = mtr.id(b);
    let sec = !index.is_clustered() && !index.table.is_temporary();
    let leaf = page_is_leaf(mtr.page(b));
    let max_ins_size = page_get_max_insert_size_after_reorganize(mtr.page(b), 1);
    if locks {
        lock_rec_store_on_page_infimum(mtr, b, cursor.rec);
    }
    btr_cur_delete_and_step_back(mtr, index, cursor, offsets);
    if let Some(rec) = btr_cur_insert_if_possible(mtr, index, cursor, entry, offsets) {
        cursor.rec = rec;
        if locks {
            lock_rec_restore_from_page_infimum(mtr, b, rec, old_id);
        }
        let (page, log) = mtr.page_mut(b);
        if !rec_get_deleted_flag(page, rec, offsets.comp()) {
            btr_cur_unmark_extern_fields(page, rec, index, offsets, log);
        }
        let adjust = has_big_rec && flags & BTR_KEEP_POS_FLAG != 0;
        if btr_cur_compress_if_useful(mtr, index, cursor, adjust)? {
            // The page is gone, or has another's records too.
        } else if sec && leaf {
            ibuf_update_free_bits_low(mtr, b, max_ins_size)?;
        }
        if !has_big_rec && leaf {
            // The shape of the tree is as it will be.
            mtr.release_index_lock(index);
        }
        return Ok(());
    }
    if sec && leaf {
        ibuf_reset_free_bits(old_id)?;
    }
    if has_big_rec && locks {
        // The split gives the latch up; the writer of the external values needs it.
        mtr.sx_lock_index(index);
    }
    let was_first = page_rec_is_infimum(cursor.rec);
    let flags = BTR_NO_UNDO_LOG_FLAG | BTR_NO_LOCKING_FLAG | BTR_KEEP_SYS_FLAG;
    let (rec, big_rec) = btr_cur_pessimistic_insert(mtr, flags, index, cursor, offsets, entry, None)?;
    debug_assert!(big_rec.is_none());
    cursor.rec = rec;
    let b = cursor.block;
    let (page, log) = mtr.page_mut(b);
    if index.is_sec_or_ibuf() && !index.table.is_temporary() {
        page_update_max_trx_id(page, trx_id, log);
    }
    if !rec_get_deleted_flag(page, rec, offsets.comp()) {
        btr_cur_unmark_extern_fields(page, rec, index, offsets, log);
    }
    if locks {
        lock_rec_restore_from_page_infimum(mtr, b, rec, old_id);
        if !was_first {
            btr_cur_pess_upd_restore_supremum(mtr, b, rec);
        }
    }
    Ok(())
}

/// `btr_cur_del_mark_set_clust_rec`: marks a record of the clustered index as deleted, with its undo record.
#[allow(clippy::too_many_arguments)]
pub fn btr_cur_del_mark_set_clust_rec(
    mtr: &mut mtr_t,
    flags: u32,
    index: &dict_index_t,
    b: block_t,
    rec: usize,
    offsets: &Offsets,
    entry: Option<&dtuple_t>,
    trx: &mut trx_t,
) -> DbResult<()> {
    if rec_get_deleted_flag(mtr.page(b), rec, offsets.comp()) {
        // A delete that a foreign key cascades to may come here twice.
        return Ok(());
    }
    let mut roll_ptr = 0;
    if flags & BTR_NO_UNDO_LOG_FLAG == 0 {
        let op = UndoOp::DeleteMark {
            page: mtr.page(b),
            rec,
            offsets,
            entry,
        };
        roll_ptr = trx_undo_report_row_operation(trx, index, op)?;
    }
    let (page, log) = mtr.page_mut(b);
    btr_rec_set_deleted_flag(page, rec, offsets.comp(), true, log.zip.as_ref());
    if index.table.is_intrinsic() {
        // No undo and no redo: nothing to say to the log.
        return Ok(());
    }
    row_upd_rec_sys_fields(page, rec, index, offsets, trx.id, roll_ptr);
    write_sys_fields_zip(page, rec, index, offsets, log.zip.as_ref());
    btr_cur_del_mark_set_clust_rec_log(page, rec, index, trx.id, roll_ptr, log);
    Ok(())
}

/// `btr_cur_del_mark_set_sec_rec`
pub fn btr_cur_del_mark_set_sec_rec(
    mtr: &mut mtr_t,
    flags: u32,
    index: &dict_index_t,
    cursor: &btr_cur_t,
    val: bool,
    trx: Option<&mut trx_t>,
) -> DbResult<()> {
    if flags & BTR_NO_LOCKING_FLAG == 0 && !index.table.is_intrinsic() {
        let trx = trx.expect("a transaction to lock for");
        lock_sec_rec_modify_check_and_lock(mtr, cursor.block, cursor.rec, index, trx)?;
    }
    let (page, log) = mtr.page_mut(cursor.block);
    btr_cur_del_mark_set_sec_rec_low(page, cursor.rec, val, log);
    Ok(())
}

/// `btr_cur_compress_recommendation`
fn btr_cur_compress_recommendation(page: &[u8], index: &dict_index_t) -> bool {
    (page_get_data_size(page) < BTR_CUR_PAGE_COMPRESS_LIMIT(index)
        || btr_page_get_next(page) == FIL_NULL && btr_page_get_prev(page) == FIL_NULL)
        && page_get_page_no(page) != index.page
}

/// `btr_cur_compress_if_useful`: joins the page with a neighbour if it has become too empty. With `adjust` the cursor
/// stays on its record. True if it did.
pub fn btr_cur_compress_if_useful(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    cursor: &mut btr_cur_t,
    adjust: bool,
) -> DbResult<bool> {
    if index.table.is_intrinsic() || !btr_cur_compress_recommendation(mtr.page(cursor.block), index) {
        return Ok(false);
    }
    // Who reads the tree by rectangles must still find all entries of the page there.
    if index.is_spatial() && rtr_page_is_wanted(index, mtr.id(cursor.block).page_no) {
        return Ok(false);
    }
    btr_compress(mtr, index, cursor, adjust)
}

/// `btr_cur_optimistic_delete`: removes the cursor's record if the page does not become too empty and nothing of the
/// record is stored externally. False if it did not.
pub fn btr_cur_optimistic_delete(mtr: &mut mtr_t, index: &dict_index_t, cursor: &mut btr_cur_t) -> DbResult<bool> {
    let b = cursor.block;
    let mut offsets = Offsets::new();
    cursor.get_offsets(mtr, index, &mut offsets);
    let page = mtr.page(b);
    let too_empty = page_get_data_size(page) - offsets.size() < BTR_CUR_PAGE_COMPRESS_LIMIT(index)
        || btr_page_get_next(page) == FIL_NULL && btr_page_get_prev(page) == FIL_NULL
        || page_get_n_recs(page) < 2;
    // In the root nothing can become too empty.
    if offsets.any_extern() || too_empty && page_get_page_no(page) != index.page {
        return Ok(false);
    }
    lock_update_delete(mtr, b, cursor.rec);
    let max_ins = page_get_max_insert_size_after_reorganize(page, 1);
    let (page, log) = mtr.page_mut(b);
    cursor.rec = page_cur_delete_rec(page, cursor.rec, index, &offsets, false, log);
    mtr.modify_clock_inc(b);
    if !index.is_clustered() && !index.table.is_temporary() && !index.is_ibuf() {
        ibuf_update_free_bits_low(mtr, b, max_ins)?;
    }
    Ok(true)
}

/// `btr_cur_pessimistic_delete`: removes the cursor's record, and its page if it was the last there; joins a page that
/// has become too empty. The tree and the pages are latched as `BTR_MODIFY_TREE` does it. The record has no external
/// values: [`free_externally_stored_fields`] comes first. True if a page went.
pub fn btr_cur_pessimistic_delete(
    mtr: &mut mtr_t,
    has_reserved_extents: bool,
    index: &dict_index_t,
    cursor: &mut btr_cur_t,
    flags: u32,
    rollback: bool,
) -> DbResult<bool> {
    let mut n_reserved = 0;
    if !has_reserved_extents && !rollback {
        // Deleting can need pages: a new pointer above may be longer than the old one.
        let n_ext = (cursor.tree_height / 32 + 1) as u32;
        n_reserved = fsp_reserve_free_extents(mtr, index.space, n_ext, FSP_CLEANING, 2)?;
    }
    let r = btr_cur_pessimistic_delete_low(mtr, index, cursor, flags);
    if n_reserved > 0 {
        fil_space_release_free_extents(&*fil_space_acquire(index.space)?, n_reserved);
    }
    r
}

fn btr_cur_pessimistic_delete_low(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    cursor: &mut btr_cur_t,
    flags: u32,
) -> DbResult<bool> {
    let b = cursor.block;
    let mut offsets = Offsets::new();
    cursor.get_offsets(mtr, index, &mut offsets);
    let page = mtr.page(b);
    let (level, n_recs) = (page_get_level(page), page_get_n_recs(page));
    let done = if n_recs < 2 && page_get_page_no(page) != index.page {
        btr_discard_page(mtr, index, b)?;
        true
    } else {
        if flags == 0 {
            lock_update_delete(mtr, b, cursor.rec);
        }
        let page = mtr.page(b);
        if level > 0 && page_rec_is_first(page, cursor.rec) {
            let next = page_rec_get_next(page, cursor.rec);
            if btr_page_get_prev(page) == FIL_NULL {
                // The first pointer of a level stands for everything smaller.
                let (page, log) = mtr.page_mut(b);
                btr_set_min_rec_mark(page, next, log);
            } else if index.is_spatial() {
                let info_bits = rec_get_info_bits(page, next, page_is_comp(page));
                let mut father = rtr_page_get_father_block(mtr, index, b)?;
                let mbr = rtr_get_mbr_from_rec(mtr.page(father.block), father.rec, index);
                rtr_update_mbr_field(mtr, index, &mut father, None, &mbr, info_bits)?;
            } else {
                // The pointer to this page has to be the key of its new first record.
                let node_ptr = dict_index_build_node_ptr(index, page, next, page_get_page_no(page), level);
                btr_node_ptr_delete(mtr, index, b)?;
                btr_insert_on_non_leaf_level(mtr, index, level + 1, node_ptr)?;
            }
        }
        let (page, log) = mtr.page_mut(b);
        cursor.rec = page_cur_delete_rec(page, cursor.rec, index, &offsets, false, log);
        mtr.modify_clock_inc(b);
        btr_cur_compress_if_useful(mtr, index, cursor, false)?
    };
    if level == 0 {
        mtr.release_index_lock(index);
    }
    Ok(done)
}

/// `rows_in_range_max_retries`, `rows_in_range_arbitrary_ret_val`
const ROWS_IN_RANGE_MAX_RETRIES: u32 = 4;
const ROWS_IN_RANGE_ARBITRARY_RET_VAL: u64 = 10;

/// `btr_estimate_n_rows_in_range_on_level`: records of a level between two places, and whether they were counted
fn btr_estimate_n_rows_in_range_on_level(
    index: &dict_index_t,
    slot1: &btr_path_t,
    slot2: &btr_path_t,
    n_rows_on_prev_level: u64,
) -> DbResult<(u64, bool)> {
    let mut n_rows = slot1.n_recs.saturating_sub(slot1.nth_rec) as u64 + slot2.nth_rec.saturating_sub(1) as u64;
    let mut n_pages_read = 0;
    let mut page_no = slot1.page_no;
    let inexact = |n_rows: u64, n_pages_read: u64| {
        (n_rows_on_prev_level * n_rows)
            .checked_div(n_pages_read)
            .unwrap_or(ROWS_IN_RANGE_ARBITRARY_RET_VAL)
    };
    loop {
        let mut mtr = mtr_t::start();
        let id = page_id_t::new(index.space, page_no);
        // The page can have been freed meanwhile, but is still there.
        let b = mtr.page_get(id, RW_S_LATCH)?;
        let page = mtr.page(b);
        if !fil_page_index_page_check(page)
            || page_get_index_id(page) != index.id
            || page_get_level(page) != slot1.page_level
        {
            return Ok((inexact(n_rows, n_pages_read), false));
        }
        n_pages_read += 1;
        if page_no != slot1.page_no {
            n_rows += page_get_n_recs(page) as u64;
        }
        page_no = btr_page_get_next(page);
        if n_pages_read == 10 || page_no == FIL_NULL {
            return Ok((inexact(n_rows, n_pages_read), false));
        }
        if page_no == slot2.page_no {
            return Ok((n_rows, true));
        }
    }
}

/// `btr_estimate_n_rows_in_range`: how many records about are from one key to another. A tuple without fields is the start or
/// the end of the index.
pub fn btr_estimate_n_rows_in_range(
    index: &dict_index_t,
    (tuple1, mode1): (&dtuple_t, page_cur_mode_t),
    (tuple2, mode2): (&dtuple_t, page_cur_mode_t),
    table_n_rows: u64,
) -> DbResult<u64> {
    'attempt: for _ in 0..=ROWS_IN_RANGE_MAX_RETRIES {
        let (mut path1, mut path2) = (Vec::new(), Vec::new());
        let mut cursor = btr_cur_t::default();
        let mut mtr = mtr_t::start();
        let (mut left_border, mut right_border) = (false, false);
        if tuple1.n_fields() > 0 {
            let p = Some(&mut path1);
            btr_cur_search_path(&mut mtr, index, 0, tuple1, mode1, BTR_SEARCH_LEAF, &mut cursor, p)?;
            left_border = !page_rec_is_supremum(cursor.rec);
        } else {
            btr_cur_open_at_index_side(&mut mtr, true, index, 0, BTR_SEARCH_LEAF, &mut cursor, Some(&mut path1))?;
        }
        mtr.restart();
        if tuple2.n_fields() > 0 {
            let p = Some(&mut path2);
            btr_cur_search_path(&mut mtr, index, 0, tuple2, mode2, BTR_SEARCH_LEAF, &mut cursor, p)?;
            right_border = mode2 == PAGE_CUR_LE && cursor.low_match >= tuple2.n_fields()
                || mode2 == PAGE_CUR_L && !page_rec_is_infimum(cursor.rec);
        } else {
            btr_cur_open_at_index_side(
                &mut mtr,
                false,
                index,
                0,
                BTR_SEARCH_LEAF,
                &mut cursor,
                Some(&mut path2),
            )?;
        }
        drop(mtr);
        let (mut n_rows, mut exact, mut diverged, mut diverged_lot) = (0, true, false, false);
        let mut divergence_level = usize::MAX - 1;
        let levels = path1.len().min(path2.len());
        for (i, (s1, s2)) in path1.iter().zip(&path2).enumerate() {
            if !diverged && s1.nth_rec != s2.nth_rec {
                if (s1.page_no, s1.page_level) != (s2.page_no, s2.page_level) {
                    // The tree has changed between the two searches.
                    continue 'attempt;
                }
                diverged = true;
                if s1.nth_rec < s2.nth_rec {
                    n_rows = (s2.nth_rec - s1.nth_rec - 1) as u64;
                    if n_rows > 0 {
                        (diverged_lot, divergence_level) = (true, i);
                    }
                } else {
                    (left_border, right_border) = (false, false);
                }
            } else if diverged_lot {
                (n_rows, exact) = btr_estimate_n_rows_in_range_on_level(index, s1, s2, n_rows)?;
            } else if diverged && (s1.nth_rec < s1.n_recs || s2.nth_rec > 1) {
                (diverged_lot, divergence_level) = (true, i);
                n_rows = s1.n_recs.saturating_sub(s1.nth_rec) as u64 + s2.nth_rec.saturating_sub(1) as u64;
            }
        }
        if exact && let (Some(l1), Some(l2)) = (path1.get(levels - 1), path2.get(levels - 1)) {
            if (l1.page_no, l1.nth_rec) == (l2.page_no, l2.nth_rec) {
                n_rows = (left_border && right_border) as u64;
            } else {
                n_rows += left_border as u64 + right_border as u64;
            }
        }
        if levels > divergence_level + 1 && !exact {
            // Pages near the borders are read, and are less full than others.
            n_rows *= 2;
        }
        if n_rows > table_n_rows / 2 && !exact {
            n_rows = if table_n_rows / 2 == 0 {
                table_n_rows
            } else {
                table_n_rows / 2
            };
        }
        return Ok(n_rows);
    }
    Ok(ROWS_IN_RANGE_ARBITRARY_RET_VAL)
}
