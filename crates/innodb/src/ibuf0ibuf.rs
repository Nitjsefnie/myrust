// Copyright (c) 1997, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/ibuf/ibuf0ibuf.cc, storage/innobase/include/ibuf0ibuf.ic.
//! The bitmap pages, which tell how much room leaf pages of secondary indexes have. Nothing is buffered here
//! (`innodb_change_buffering=none`, MySQL's default), but another server may buffer changes on the word of the bitmap.

use crate::db0err::*;
use crate::fil0fil::fil_space_get;
use crate::fil0types::*;
use crate::fsp0types::*;
use crate::mtr0log::*;
use crate::mtr0mtr::*;
use crate::mtr0types::*;
use crate::page0page::*;
use crate::page0zip::*;
use crate::sync0rw::*;
use crate::univ::*;

const IBUF_BITMAP: usize = PAGE_DATA;
const IBUF_BITS_PER_PAGE: usize = 4;
const IBUF_PAGE_SIZE_PER_FREE_SPACE: usize = 32;

/// `ibuf_bitmap_page_init`
pub fn ibuf_bitmap_page_init(page: &mut [u8], log: &mut mlog_t) {
    fil_page_set_type(page, FIL_PAGE_IBUF_BITMAP);
    let n = UT_BITS_IN_BYTES(page.len() * IBUF_BITS_PER_PAGE);
    page[IBUF_BITMAP..IBUF_BITMAP + n].fill(0);
    mlog_open(log, page, MLOG_IBUF_BITMAP_INIT);
}

pub fn ibuf_index_page_calc_free_bits(page_size: usize, max_ins_size: usize) -> usize {
    match max_ins_size / (page_size / IBUF_PAGE_SIZE_PER_FREE_SPACE) {
        n @ 0..=2 => n,
        3 => 2,
        _ => 3,
    }
}

/// How much room a page has, in the bitmap's measure
pub fn ibuf_index_page_calc_free(page: &[u8]) -> usize {
    ibuf_index_page_calc_free_bits(page.len(), page_get_max_insert_size_after_reorganize(page, 1))
}

/// The same of a page in the pool: of a compressed one, what its modification log takes (`ibuf_index_page_calc_free_zip`)
fn calc_free(mtr: &mtr_t, b: block_t) -> usize {
    let page = mtr.page(b);
    let Some(zip) = mtr.zip(b) else {
        return ibuf_index_page_calc_free(page);
    };
    let zip = zip.lock();
    let room = page_zip_max_ins_size(&zip, false).max(0) as usize;
    ibuf_index_page_calc_free_bits(zip.size(), room.min(page_get_max_insert_size(page, 1)))
}

/// `ibuf_update_free_bits_zip`
pub fn ibuf_update_free_bits_zip(mtr: &mut mtr_t, b: block_t) -> DbResult<()> {
    let (id, after) = (mtr.id(b), calc_free(mtr, b));
    ibuf_set_free_bits_low(mtr, id, after)
}

fn ibuf_set_free_bits_low(mtr: &mut mtr_t, id: page_id_t, val: usize) -> DbResult<()> {
    // Each of these pages stands for as many as it has bytes in the file.
    let zip_size = fil_space_get(id.space).map_or(0, |s| s.zip_size());
    let size = if zip_size == 0 { srv_page_size() } else { zip_size } as page_no_t;
    let bitmap = page_id_t::new(id.space, (id.page_no & !(size - 1)) + FSP_IBUF_BITMAP_OFFSET);
    let b = mtr.page_get(bitmap, RW_X_LATCH)?;
    let bit = (id.page_no % size) as usize * IBUF_BITS_PER_PAGE;
    let (o, shift) = (IBUF_BITMAP + bit / 8, bit % 8);
    let old = mtr.page(b)[o];
    let new = old & !(3 << shift) | (((val / 2) | ((val % 2) << 1)) << shift) as u8;
    if new != old {
        let (p, log) = mtr.page_mut(b);
        mlog_write_1(p, o, new as usize, log);
    }
    Ok(())
}

/// `ibuf_set_free_bits`, in a mini-transaction of its own
pub fn ibuf_set_free_bits(id: page_id_t, val: usize) -> DbResult<()> {
    let mut mtr = mtr_t::start();
    ibuf_set_free_bits_low(&mut mtr, id, val)
}

/// `ibuf_reset_free_bits`: the page may be full. Before records are put on it by several mini-transactions.
pub fn ibuf_reset_free_bits(id: page_id_t) -> DbResult<()> {
    ibuf_set_free_bits(id, 0)
}

/// `ibuf_update_free_bits_low`: after a change of a page that had room for `max_ins_size` bytes before
pub fn ibuf_update_free_bits_low(mtr: &mut mtr_t, b: block_t, max_ins_size: usize) -> DbResult<()> {
    if mtr.zip(b).is_some() {
        return ibuf_update_free_bits_zip(mtr, b);
    }
    let page = mtr.page(b);
    let before = ibuf_index_page_calc_free_bits(page.len(), max_ins_size);
    let after = ibuf_index_page_calc_free(page);
    if before != after {
        let id = mtr.id(b);
        ibuf_set_free_bits_low(mtr, id, after)?;
    }
    Ok(())
}

/// `ibuf_update_free_bits_if_full`: after an insert of `increase` bytes in a page that had room for `max_ins_size`. In
/// a mini-transaction of its own, for the bits may only promise less than there is.
pub fn ibuf_update_free_bits_if_full(mtr: &mtr_t, b: block_t, max_ins_size: usize, increase: usize) -> DbResult<()> {
    let page = mtr.page(b);
    let before = ibuf_index_page_calc_free_bits(page.len(), max_ins_size);
    let after = match max_ins_size.checked_sub(increase) {
        Some(n) => ibuf_index_page_calc_free_bits(page.len(), n),
        None => ibuf_index_page_calc_free(page),
    };
    if before > after && page_is_leaf(page) {
        ibuf_set_free_bits(mtr.id(b), after)?;
    }
    Ok(())
}

/// `ibuf_update_free_bits_for_two_pages_low`
pub fn ibuf_update_free_bits_for_two_pages_low(mtr: &mut mtr_t, b1: block_t, b2: block_t) -> DbResult<()> {
    for b in [b1, b2] {
        let state = calc_free(mtr, b);
        let id = mtr.id(b);
        ibuf_set_free_bits_low(mtr, id, state)?;
    }
    Ok(())
}
