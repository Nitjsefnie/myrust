// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/btr/btr0pcur.cc, storage/innobase/include/btr0pcur.h.
//! Persistent cursors: a place in a tree that outlives the mini-transaction. The record's key is remembered, and the
//! page with its modify clock, which most often shows that the record is where it was.

use crate::btr0btr::*;
use crate::btr0cur::*;
use crate::buf0buf::*;
use crate::data0data::*;
use crate::db0err::*;
use crate::dict0dict::*;
use crate::dict0mem::*;
use crate::mtr0mtr::*;
use crate::page0cur::*;
use crate::page0page::*;
use crate::rem0cmp::*;
use crate::rem0rec::*;
use crate::sync0rw::*;
use crate::univ::*;

/// Where the cursor is relative to the record it remembers
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum pcur_pos_t {
    #[default]
    BTR_PCUR_UNSET,
    BTR_PCUR_ON,
    BTR_PCUR_BEFORE,
    BTR_PCUR_AFTER,
    BTR_PCUR_BEFORE_FIRST_IN_TREE,
    BTR_PCUR_AFTER_LAST_IN_TREE,
}
pub use pcur_pos_t::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum pcur_state_t {
    #[default]
    BTR_PCUR_NOT_POSITIONED,
    BTR_PCUR_IS_POSITIONED,
    /// The page is as it was, and the cursor on the record next to the remembered one: `move_to_next` must not skip it.
    BTR_PCUR_IS_POSITIONED_OPTIMISTIC,
}
pub use pcur_state_t::*;

#[derive(Default)]
pub struct btr_pcur_t {
    pub btr_cur: btr_cur_t,
    pub latch_mode: u32,
    pub old_stored: bool,
    /// First fields of the record: those that tell it from every other
    old_rec: dtuple_t,
    pub rel_pos: pcur_pos_t,
    hint: Option<(page_id_t, buf_hint_t)>,
    pub pos_state: pcur_state_t,
}

fn without_intention(latch_mode: u32) -> u32 {
    latch_mode & !(BTR_LATCH_FOR_INSERT | BTR_LATCH_FOR_DELETE | BTR_MODIFY_EXTERNAL)
}

impl btr_pcur_t {
    /// `open_no_init`, `open`: on a record of the leaf level
    pub fn open(
        &mut self,
        mtr: &mut mtr_t,
        index: &dict_index_t,
        tuple: &dtuple_t,
        mode: page_cur_mode_t,
        latch_mode: u32,
    ) -> DbResult<()> {
        self.latch_mode = without_intention(latch_mode) & !BTR_ALREADY_S_LATCHED;
        self.old_stored = false;
        self.pos_state = BTR_PCUR_NOT_POSITIONED;
        btr_cur_search_to_nth_level(mtr, index, 0, tuple, mode, latch_mode, &mut self.btr_cur)?;
        self.pos_state = BTR_PCUR_IS_POSITIONED;
        Ok(())
    }

    /// `open_on_user_rec`: on the first record greater than the key, or as great with `PAGE_CUR_GE`. Behind the last
    /// record of the tree if there is none.
    pub fn open_on_user_rec(
        &mut self,
        mtr: &mut mtr_t,
        index: &dict_index_t,
        tuple: &dtuple_t,
        mode: page_cur_mode_t,
        latch_mode: u32,
    ) -> DbResult<()> {
        debug_assert!(matches!(mode, PAGE_CUR_G | PAGE_CUR_GE));
        self.open(mtr, index, tuple, mode, latch_mode)?;
        if self.is_after_last_on_page(mtr) {
            self.move_to_next_user_rec(mtr, index)?;
        }
        Ok(())
    }

    /// `open_at_side`
    pub fn open_at_side(
        &mut self,
        mtr: &mut mtr_t,
        from_left: bool,
        index: &dict_index_t,
        latch_mode: u32,
    ) -> DbResult<()> {
        self.latch_mode = without_intention(latch_mode) & !BTR_ALREADY_S_LATCHED;
        self.old_stored = false;
        btr_cur_open_at_index_side(mtr, from_left, index, 0, latch_mode, &mut self.btr_cur, None)?;
        self.pos_state = BTR_PCUR_IS_POSITIONED;
        Ok(())
    }

    #[inline]
    pub fn block(&self) -> block_t {
        self.btr_cur.block
    }

    #[inline]
    pub fn rec(&self) -> usize {
        self.btr_cur.rec
    }

    pub fn is_on_user_rec(&self) -> bool {
        page_rec_is_user_rec(self.rec())
    }

    pub fn is_after_last_on_page(&self, _mtr: &mtr_t) -> bool {
        page_rec_is_supremum(self.rec())
    }

    pub fn is_before_first_on_page(&self) -> bool {
        page_rec_is_infimum(self.rec())
    }

    pub fn is_after_last_in_tree(&self, mtr: &mtr_t) -> bool {
        page_rec_is_supremum(self.rec()) && btr_page_get_next(mtr.page(self.block())) == FIL_NULL
    }

    pub fn is_before_first_in_tree(&self, mtr: &mtr_t) -> bool {
        page_rec_is_infimum(self.rec()) && btr_page_get_prev(mtr.page(self.block())) == FIL_NULL
    }

    /// Remembers the place, before the mini-transaction ends. On the infimum or the supremum the record next to it is
    /// remembered.
    pub fn store_position(&mut self, mtr: &mtr_t, index: &dict_index_t) {
        let (b, page) = (self.block(), mtr.page(self.block()));
        let mut rec = self.rec();
        self.old_stored = true;
        if page_is_empty(page) {
            self.hint = None;
            self.rel_pos = if page_rec_is_supremum(rec) {
                BTR_PCUR_AFTER_LAST_IN_TREE
            } else {
                BTR_PCUR_BEFORE_FIRST_IN_TREE
            };
            return;
        }
        self.rel_pos = if page_rec_is_supremum(rec) {
            rec = page_rec_get_prev(page, rec);
            BTR_PCUR_AFTER
        } else if page_rec_is_infimum(rec) {
            rec = page_rec_get_next(page, rec);
            BTR_PCUR_BEFORE
        } else {
            BTR_PCUR_ON
        };
        // `dict_index_copy_rec_order_prefix`
        let n = index.n_unique_in_tree();
        self.old_rec.reset(n);
        dict_index_copy_types(&mut self.old_rec, index, n);
        rec_copy_prefix_to_dtuple(&mut self.old_rec, page, rec, index, n);
        self.hint = Some((mtr.id(b), mtr.hint(b)));
    }

    /// The remembered key
    pub fn old_rec(&self) -> &dtuple_t {
        &self.old_rec
    }

    /// `btr_cur_optimistic_latch_leaves`
    fn optimistic_latch(&mut self, mtr: &mut mtr_t, index: &dict_index_t, latch_mode: u32) -> DbResult<bool> {
        let Some((id, hint)) = self.hint else {
            return Ok(false);
        };
        let (latch, prev) = match latch_mode {
            BTR_SEARCH_LEAF | BTR_MODIFY_LEAF => (latch_mode, false),
            BTR_SEARCH_PREV => (RW_S_LATCH, true),
            BTR_MODIFY_PREV => (RW_X_LATCH, true),
            _ => return Ok(false),
        };
        if !prev {
            let Some(b) = mtr.page_optimistic_get(id, latch, hint) else {
                return Ok(false);
            };
            self.btr_cur.block = b;
            return Ok(true);
        }
        let Some(b) = mtr.page_optimistic_get(id, RW_S_LATCH, hint) else {
            return Ok(false);
        };
        let left = btr_page_get_prev(mtr.page(b));
        mtr.release_page(b);
        // The page to the left can have been freed meanwhile, but is still there.
        let left_block = match left {
            FIL_NULL => None,
            n => Some(btr_block_get(mtr, index, n, latch)?),
        };
        if let Some(b) = mtr.page_optimistic_get(id, latch, hint) {
            if btr_page_get_prev(mtr.page(b)) == left {
                self.btr_cur.block = b;
                self.btr_cur.left_block = left_block;
                return Ok(true);
            }
            mtr.release_page(b);
        }
        if let Some(l) = left_block {
            mtr.release_page(l);
        }
        Ok(false)
    }

    /// Goes back to the remembered place. True if the cursor was on a record and is on one with the same key again;
    /// otherwise it is where that record would be: on the record before for `BTR_PCUR_ON`.
    pub fn restore_position(&mut self, mtr: &mut mtr_t, index: &dict_index_t, latch_mode: u32) -> DbResult<bool> {
        debug_assert!(self.old_stored && self.rel_pos != BTR_PCUR_UNSET);
        if matches!(
            self.rel_pos,
            BTR_PCUR_AFTER_LAST_IN_TREE | BTR_PCUR_BEFORE_FIRST_IN_TREE
        ) {
            let from_left = self.rel_pos == BTR_PCUR_BEFORE_FIRST_IN_TREE;
            btr_cur_open_at_index_side(mtr, from_left, index, 0, latch_mode, &mut self.btr_cur, None)?;
            self.latch_mode = without_intention(latch_mode);
            self.pos_state = BTR_PCUR_IS_POSITIONED;
            self.hint = None;
            return Ok(false);
        }
        if !index.table.is_intrinsic() && self.optimistic_latch(mtr, index, latch_mode)? {
            self.latch_mode = match latch_mode {
                BTR_SEARCH_PREV => BTR_SEARCH_LEAF,
                BTR_MODIFY_PREV => BTR_MODIFY_LEAF,
                m => m,
            };
            self.pos_state = BTR_PCUR_IS_POSITIONED;
            if self.rel_pos == BTR_PCUR_ON {
                return Ok(true);
            }
            if self.is_on_user_rec() {
                self.pos_state = BTR_PCUR_IS_POSITIONED_OPTIMISTIC;
            }
            return Ok(false);
        }
        let mode = match self.rel_pos {
            BTR_PCUR_ON => PAGE_CUR_LE,
            BTR_PCUR_AFTER => PAGE_CUR_G,
            _ => PAGE_CUR_L,
        };
        let key = std::mem::take(&mut self.old_rec);
        let opened = self.open(mtr, index, &key, mode, latch_mode);
        self.old_rec = key;
        opened?;
        if self.rel_pos == BTR_PCUR_ON && self.is_on_user_rec() {
            let mut offsets = Offsets::new();
            self.btr_cur.get_offsets(mtr, index, &mut offsets);
            let page = mtr.page(self.block());
            if cmp_dtuple_rec(&self.old_rec, page, self.rec(), index, &offsets).is_eq() {
                self.hint = Some((mtr.id(self.block()), mtr.hint(self.block())));
                self.old_stored = true;
                return Ok(true);
            }
        }
        // The record has gone: the one the cursor is on now is remembered.
        self.store_position(mtr, index);
        Ok(false)
    }

    /// Whether the cursor stands beside the remembered record, on a page that has not changed: a move to the next record
    /// has been made already.
    pub fn is_positioned_optimistic(&self) -> bool {
        self.pos_state == BTR_PCUR_IS_POSITIONED_OPTIMISTIC
    }

    /// `move_to_next_page`: before the first record of the page to the right
    pub fn move_to_next_page(&mut self, mtr: &mut mtr_t, index: &dict_index_t) -> DbResult<()> {
        self.old_stored = false;
        let b = self.block();
        let next = btr_page_get_next(mtr.page(b));
        let latch = match self.latch_mode {
            BTR_SEARCH_TREE | BTR_SEARCH_LEAF | BTR_SEARCH_PREV => RW_S_LATCH,
            _ => RW_X_LATCH,
        };
        let n = btr_block_get(mtr, index, next, latch)?;
        if btr_page_get_prev(mtr.page(n)) != mtr.id(b).page_no {
            return Err(dberr_t::DB_INDEX_CORRUPT);
        }
        mtr.release_page(b);
        self.btr_cur.block = n;
        self.btr_cur.rec = page_get_infimum_offset(mtr.page(n));
        Ok(())
    }

    /// `move_backward_from_page`: behind the last record of the page to the left. Commits the mini-transaction and
    /// begins it anew, for pages are latched from left to right only.
    fn move_backward_from_page(&mut self, mtr: &mut mtr_t, index: &dict_index_t) -> DbResult<()> {
        let old_latch_mode = self.latch_mode;
        let latch_mode2 = match old_latch_mode {
            BTR_SEARCH_LEAF => BTR_SEARCH_PREV,
            BTR_MODIFY_LEAF => BTR_MODIFY_PREV,
            m => panic!("a cursor of latch mode {m} moves backwards"),
        };
        self.store_position(mtr, index);
        mtr.restart();
        self.restore_position(mtr, index, latch_mode2)?;
        let b = self.block();
        if let Some(left) = self.btr_cur.left_block.take() {
            if self.is_before_first_on_page() {
                mtr.release_page(b);
                self.btr_cur.block = left;
                self.btr_cur.rec = page_get_supremum_offset(mtr.page(left));
            } else {
                // Records came before the place meanwhile.
                mtr.release_page(left);
            }
        }
        self.latch_mode = old_latch_mode;
        self.old_stored = false;
        Ok(())
    }

    pub fn move_to_next_on_page(&mut self, mtr: &mtr_t) {
        self.btr_cur.rec = page_rec_get_next(mtr.page(self.block()), self.rec());
        self.old_stored = false;
    }

    pub fn move_to_prev_on_page(&mut self, mtr: &mtr_t) {
        self.btr_cur.rec = page_rec_get_prev(mtr.page(self.block()), self.rec());
        self.old_stored = false;
    }

    /// The next record, the supremum and the infimum counted. False at the end of the tree.
    pub fn move_to_next(&mut self, mtr: &mut mtr_t, index: &dict_index_t) -> DbResult<bool> {
        self.old_stored = false;
        if page_rec_is_supremum(self.rec()) {
            if self.is_after_last_in_tree(mtr) {
                return Ok(false);
            }
            self.move_to_next_page(mtr, index)?;
            return Ok(true);
        }
        self.move_to_next_on_page(mtr);
        Ok(true)
    }

    pub fn move_to_next_user_rec(&mut self, mtr: &mut mtr_t, index: &dict_index_t) -> DbResult<bool> {
        while self.move_to_next(mtr, index)? {
            if self.is_on_user_rec() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The record before, as [`Self::move_to_next`]
    pub fn move_to_prev(&mut self, mtr: &mut mtr_t, index: &dict_index_t) -> DbResult<bool> {
        self.old_stored = false;
        if self.is_before_first_on_page() {
            if self.is_before_first_in_tree(mtr) {
                return Ok(false);
            }
            self.move_backward_from_page(mtr, index)?;
            return Ok(true);
        }
        self.move_to_prev_on_page(mtr);
        Ok(true)
    }

    pub fn move_to_prev_user_rec(&mut self, mtr: &mut mtr_t, index: &dict_index_t) -> DbResult<bool> {
        while self.move_to_prev(mtr, index)? {
            if self.is_on_user_rec() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `commit_specify_mtr`
    pub fn commit(&mut self, mtr: &mut mtr_t) {
        self.latch_mode = 0;
        self.pos_state = BTR_PCUR_NOT_POSITIONED;
        mtr.commit();
    }

    /// `close`
    pub fn close(&mut self) {
        *self = Self::default();
    }
}
