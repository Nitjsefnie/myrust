// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/lock/lock0lock.cc, storage/innobase/include/lock0lock.h.
//! Locks on records and tables. Here so far only the places in the B-tree where they will have to move with their
//! records: there are no locks yet, so none moves.

use crate::db0err::*;
use crate::dict0mem::*;
use crate::mtr0mtr::*;
use crate::rem0rec::*;
use crate::trx0trx::*;
use crate::univ::*;

const NOT_YET: &str = "lock0lock.cc: record locks";

/// The page was reorganized; `old` is what it was before.
pub fn lock_move_reorganize_page(_mtr: &mtr_t, _b: block_t, _old: &[u8]) {}

/// Records from `rec` on were copied to the start of `new`.
pub fn lock_move_rec_list_end(_mtr: &mtr_t, _new: block_t, _b: block_t, _rec: usize) {}

/// Records before `rec` were copied behind `old_end` of `new`.
pub fn lock_move_rec_list_start(_mtr: &mtr_t, _new: block_t, _b: block_t, _rec: usize, _old_end: usize) {}

pub fn lock_update_split_right(_mtr: &mtr_t, _right: block_t, _left: block_t) {}

pub fn lock_update_split_left(_mtr: &mtr_t, _right: block_t, _left: block_t) {}

pub fn lock_update_split_point(_mtr: &mtr_t, _right: block_t, _left: block_t) {}

pub fn lock_update_merge_right(_mtr: &mtr_t, _right: block_t, _orig_succ: usize, _left: block_t) {}

pub fn lock_update_merge_left(_mtr: &mtr_t, _left: block_t, _orig_pred: usize, _right: block_t) {}

pub fn lock_update_root_raise(_mtr: &mtr_t, _b: block_t, _root: block_t) {}

pub fn lock_update_copy_and_discard(_mtr: &mtr_t, _new: block_t, _b: block_t) {}

/// All records of `b` go; `heir_heap_no` of `heir` gets their locks as gap locks.
pub fn lock_update_discard(_mtr: &mtr_t, _heir: block_t, _heir_heap_no: usize, _b: block_t) {}

pub fn lock_update_insert(_mtr: &mtr_t, _b: block_t, _rec: usize) {}

pub fn lock_update_delete(_mtr: &mtr_t, _b: block_t, _rec: usize) {}

/// Keeps the locks of a record on the infimum while it is out of the page.
pub fn lock_rec_store_on_page_infimum(_mtr: &mtr_t, _b: block_t, _rec: usize) {}

pub fn lock_rec_restore_from_page_infimum(_mtr: &mtr_t, _b: block_t, _rec: usize, _donator: page_id_t) {}

pub fn lock_rec_reset_and_inherit_gap_locks(_heir: page_id_t, _heir_heap_no: usize, _id: page_id_t, _heap_no: usize) {}

/// Lowest heap number of a record in use: `lock_get_min_heap_no`
pub fn lock_get_min_heap_no(mtr: &mtr_t, b: block_t) -> usize {
    use crate::page0page::*;
    let page = mtr.page(b);
    page_rec_get_heap_no(page, page_rec_get_next(page, page_get_infimum_offset(page)))
}

/// Whether the insert after `rec` has to wait. Returns whether the new record inherits gap locks.
pub fn lock_rec_insert_check_and_lock(
    _mtr: &mtr_t,
    _b: block_t,
    _rec: usize,
    _index: &dict_index_t,
    _trx: &mut trx_t,
) -> DbResult<bool> {
    todo!("{NOT_YET}")
}

pub fn lock_clust_rec_modify_check_and_lock(
    _mtr: &mtr_t,
    _b: block_t,
    _rec: usize,
    _index: &dict_index_t,
    _offsets: &Offsets,
    _trx: &mut trx_t,
) -> DbResult<()> {
    todo!("{NOT_YET}")
}

pub fn lock_sec_rec_modify_check_and_lock(
    _mtr: &mut mtr_t,
    _b: block_t,
    _rec: usize,
    _index: &dict_index_t,
    _trx: &mut trx_t,
) -> DbResult<()> {
    todo!("{NOT_YET}")
}
