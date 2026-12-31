// Copyright (c) 1994, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/page/page0page.cc, storage/innobase/include/page0page.h,
// storage/innobase/include/page0page.ic, storage/innobase/include/page0types.h.
//! Index pages: the header, the heap of records linked in key order, and the directory at the end, each slot of which
//! points at a record that owns 4 to 8 records before it.
//!
//! Nothing here writes redo: a caller that changes a page logs the whole operation.

use crate::fil0types::*;
use crate::mach0data::*;
use crate::rem0rec::*;
use crate::univ::*;

pub const FSEG_HEADER_SIZE: usize = 10;
pub const PAGE_HEADER: usize = FIL_PAGE_DATA;
pub const PAGE_N_DIR_SLOTS: usize = 0;
pub const PAGE_HEAP_TOP: usize = 2;
/// Number of records in the heap; bit 15 tells that the page is COMPACT.
pub const PAGE_N_HEAP: usize = 4;
pub const PAGE_FREE: usize = 6;
pub const PAGE_GARBAGE: usize = 8;
pub const PAGE_LAST_INSERT: usize = 10;
pub const PAGE_DIRECTION: usize = 12;
pub const PAGE_N_DIRECTION: usize = 14;
pub const PAGE_N_RECS: usize = 16;
/// Newest transaction that changed a leaf page of a secondary index.
pub const PAGE_MAX_TRX_ID: usize = 18;
pub const PAGE_HEADER_PRIV_END: usize = 26;
pub const PAGE_LEVEL: usize = 26;
pub const PAGE_INDEX_ID: usize = 28;
/// In the root page: headers of the segments of the leaves and of the other pages.
pub const PAGE_BTR_SEG_LEAF: usize = 36;
pub const PAGE_BTR_SEG_TOP: usize = 36 + FSEG_HEADER_SIZE;
pub const PAGE_BTR_IBUF_FREE_LIST: usize = PAGE_BTR_SEG_LEAF;
pub const PAGE_BTR_IBUF_FREE_LIST_NODE: usize = PAGE_BTR_SEG_LEAF;
pub const PAGE_DATA: usize = PAGE_HEADER + 36 + 2 * FSEG_HEADER_SIZE;
pub const PAGE_OLD_INFIMUM: usize = PAGE_DATA + 1 + REC_N_OLD_EXTRA_BYTES;
pub const PAGE_OLD_SUPREMUM: usize = PAGE_DATA + 2 + 2 * REC_N_OLD_EXTRA_BYTES + 8;
pub const PAGE_OLD_SUPREMUM_END: usize = PAGE_OLD_SUPREMUM + 9;
pub const PAGE_NEW_INFIMUM: usize = PAGE_DATA + REC_N_NEW_EXTRA_BYTES;
pub const PAGE_NEW_SUPREMUM: usize = PAGE_DATA + 2 * REC_N_NEW_EXTRA_BYTES + 8;
pub const PAGE_NEW_SUPREMUM_END: usize = PAGE_NEW_SUPREMUM + 8;
pub const PAGE_HEAP_NO_INFIMUM: usize = 0;
pub const PAGE_HEAP_NO_SUPREMUM: usize = 1;
pub const PAGE_HEAP_NO_USER_LOW: usize = 2;

pub const PAGE_LEFT: usize = 1;
pub const PAGE_RIGHT: usize = 2;
pub const PAGE_SAME_REC: usize = 3;
pub const PAGE_SAME_PAGE: usize = 4;
pub const PAGE_NO_DIRECTION: usize = 5;

pub const PAGE_DIR: usize = FIL_PAGE_DATA_END;
pub const PAGE_DIR_SLOT_SIZE: usize = 2;
pub const PAGE_EMPTY_DIR_START: usize = PAGE_DIR + 2 * PAGE_DIR_SLOT_SIZE;
pub const PAGE_DIR_SLOT_MAX_N_OWNED: usize = 8;
pub const PAGE_DIR_SLOT_MIN_N_OWNED: usize = 4;

const infimum_supremum_compact: [u8; 26] = *b"\x01\x00\x02\x00\x0dinfimum\x00\x01\x00\x0b\x00\x00supremum";
const infimum_supremum_redundant: [u8; 31] =
    *b"\x08\x01\x00\x00\x03\x00\x74infimum\x00\x09\x01\x00\x08\x03\x00\x00supremum\x00";

#[inline]
pub fn page_header_get_field(page: &[u8], field: usize) -> usize {
    mach_read_from_2(page, PAGE_HEADER + field)
}

#[inline]
pub fn page_header_set_field(page: &mut [u8], field: usize, val: usize) {
    mach_write_to_2(page, PAGE_HEADER + field, val);
}

pub fn page_get_max_trx_id(page: &[u8]) -> trx_id_t {
    mach_read_from_8(page, PAGE_HEADER + PAGE_MAX_TRX_ID)
}

#[inline]
pub fn page_is_comp(page: &[u8]) -> bool {
    page[PAGE_HEADER + PAGE_N_HEAP] & 0x80 != 0
}

#[inline]
pub fn page_is_leaf(page: &[u8]) -> bool {
    page_header_get_field(page, PAGE_LEVEL) == 0
}

pub fn page_is_empty(page: &[u8]) -> bool {
    page_get_n_recs(page) == 0
}

pub fn page_has_garbage(page: &[u8]) -> bool {
    page_header_get_field(page, PAGE_GARBAGE) != 0
}

pub fn page_is_root(page: &[u8]) -> bool {
    fil_page_index_page_check(page) && mach_read_from_8(page, FIL_PAGE_PREV) == u64::MAX
}

pub fn page_get_level(page: &[u8]) -> usize {
    page_header_get_field(page, PAGE_LEVEL)
}

pub fn page_get_index_id(page: &[u8]) -> index_id_t {
    mach_read_from_8(page, PAGE_HEADER + PAGE_INDEX_ID)
}

#[inline]
pub fn page_get_infimum_offset(page: &[u8]) -> usize {
    if page_is_comp(page) {
        PAGE_NEW_INFIMUM
    } else {
        PAGE_OLD_INFIMUM
    }
}

#[inline]
pub fn page_get_supremum_offset(page: &[u8]) -> usize {
    if page_is_comp(page) {
        PAGE_NEW_SUPREMUM
    } else {
        PAGE_OLD_SUPREMUM
    }
}

#[inline]
pub fn page_rec_is_supremum(rec: usize) -> bool {
    rec == PAGE_NEW_SUPREMUM || rec == PAGE_OLD_SUPREMUM
}

#[inline]
pub fn page_rec_is_infimum(rec: usize) -> bool {
    rec == PAGE_NEW_INFIMUM || rec == PAGE_OLD_INFIMUM
}

#[inline]
pub fn page_rec_is_user_rec(rec: usize) -> bool {
    !page_rec_is_supremum(rec) && !page_rec_is_infimum(rec)
}

/// Record after `rec`; 0 after the supremum
#[inline]
pub fn page_rec_get_next(page: &[u8], rec: usize) -> usize {
    rec_get_next_offs(page, rec, page_is_comp(page))
}

/// `page_rec_try_get_next_offs`: the same on a page that may be damaged
pub fn page_rec_try_get_next(page: &[u8], rec: usize) -> Option<usize> {
    let comp = page_is_comp(page);
    let next = rec_get_next_offs(page, rec, comp);
    let extra = if comp {
        REC_N_NEW_EXTRA_BYTES
    } else {
        REC_N_OLD_EXTRA_BYTES
    };
    (next >= page_get_supremum_offset(page)
        && next < page.len() - FIL_PAGE_DATA_END
        && next <= page_header_get_field(page, PAGE_HEAP_TOP)
        && next.abs_diff(rec) > extra)
        .then_some(next)
}

pub fn page_rec_set_next(page: &mut [u8], rec: usize, next: usize) {
    let comp = page_is_comp(page);
    rec_set_next_offs(page, rec, comp, next);
}

pub fn page_rec_get_next_non_del_marked(page: &[u8], rec: usize) -> usize {
    let comp = page_is_comp(page);
    let mut r = page_rec_get_next(page, rec);
    while !page_rec_is_supremum(r) && rec_get_deleted_flag(page, r, comp) {
        r = page_rec_get_next(page, r);
    }
    r
}

pub fn page_rec_get_heap_no(page: &[u8], rec: usize) -> usize {
    rec_get_heap_no(page, rec, page_is_comp(page))
}

#[inline]
pub fn page_get_n_recs(page: &[u8]) -> usize {
    page_header_get_field(page, PAGE_N_RECS)
}

#[inline]
pub fn page_dir_get_n_slots(page: &[u8]) -> usize {
    page_header_get_field(page, PAGE_N_DIR_SLOTS)
}

pub fn page_dir_get_n_heap(page: &[u8]) -> usize {
    page_header_get_field(page, PAGE_N_HEAP) & 0x7FFF
}

fn page_dir_set_n_heap(page: &mut [u8], n_heap: usize) {
    let comp = page_header_get_field(page, PAGE_N_HEAP) & 0x8000;
    page_header_set_field(page, PAGE_N_HEAP, n_heap | comp);
}

#[inline]
pub fn page_dir_get_nth_slot(page: &[u8], n: usize) -> usize {
    page.len() - PAGE_DIR - (n + 1) * PAGE_DIR_SLOT_SIZE
}

/// `page_dir_slot_get_rec`
#[inline]
pub fn page_dir_slot_get_rec(page: &[u8], n: usize) -> usize {
    mach_read_from_2(page, page_dir_get_nth_slot(page, n))
}

pub fn page_dir_slot_set_rec(page: &mut [u8], n: usize, rec: usize) {
    let slot = page_dir_get_nth_slot(page, n);
    mach_write_to_2(page, slot, rec);
}

pub fn page_dir_slot_get_n_owned(page: &[u8], n: usize) -> usize {
    rec_get_n_owned(page, page_dir_slot_get_rec(page, n), page_is_comp(page))
}

pub fn page_dir_slot_set_n_owned(page: &mut [u8], n: usize, n_owned: usize) {
    let (rec, comp) = (page_dir_slot_get_rec(page, n), page_is_comp(page));
    rec_set_n_owned(page, rec, comp, n_owned);
}

pub fn page_dir_calc_reserved_space(n_recs: usize) -> usize {
    (PAGE_DIR_SLOT_SIZE * n_recs).div_ceil(PAGE_DIR_SLOT_MIN_N_OWNED)
}

/// Slot of the record that owns `rec`
pub fn page_dir_find_owner_slot(page: &[u8], rec: usize) -> usize {
    let comp = page_is_comp(page);
    let mut r = rec;
    while rec_get_n_owned(page, r, comp) == 0 {
        r = rec_get_next_offs(page, r, comp);
    }
    (0..page_dir_get_n_slots(page))
        .rev()
        .find(|&n| page_dir_slot_get_rec(page, n) == r)
        .unwrap_or_else(|| {
            panic!(
                "no directory slot for the record at {rec} of page {}",
                page_get_page_id(page)
            )
        })
}

/// `page_rec_get_prev`
pub fn page_rec_get_prev(page: &[u8], rec: usize) -> usize {
    let slot = page_dir_find_owner_slot(page, rec);
    assert!(slot != 0);
    let mut r = page_dir_slot_get_rec(page, slot - 1);
    let mut prev = 0;
    while r != rec {
        prev = r;
        r = page_rec_get_next(page, r);
    }
    prev
}

/// The infimum is record 0.
pub fn page_rec_get_nth(page: &[u8], mut nth: usize) -> usize {
    if nth == 0 {
        return page_get_infimum_offset(page);
    }
    let mut i = 0;
    loop {
        let n_owned = page_dir_slot_get_n_owned(page, i);
        if n_owned > nth {
            break;
        }
        nth -= n_owned;
        i += 1;
    }
    let mut rec = page_dir_slot_get_rec(page, i - 1);
    for _ in 0..=nth {
        rec = page_rec_get_next(page, rec);
    }
    rec
}

pub fn page_get_middle_rec(page: &[u8]) -> usize {
    page_rec_get_nth(page, (page_get_n_recs(page) + PAGE_HEAP_NO_USER_LOW) / 2)
}

/// `page_rec_get_n_recs_before`: the infimum counts
pub fn page_rec_get_n_recs_before(page: &[u8], rec: usize) -> usize {
    let comp = page_is_comp(page);
    let mut n = 0isize;
    let mut r = rec;
    while rec_get_n_owned(page, r, comp) == 0 {
        r = rec_get_next_offs(page, r, comp);
        n -= 1;
    }
    for i in 0.. {
        let slot_rec = page_dir_slot_get_rec(page, i);
        n += rec_get_n_owned(page, slot_rec, comp) as isize;
        if slot_rec == r {
            break;
        }
    }
    n as usize - 1
}

/// Bytes that records take, without the infimum, the supremum and garbage
pub fn page_get_data_size(page: &[u8]) -> usize {
    let start = if page_is_comp(page) {
        PAGE_NEW_SUPREMUM_END
    } else {
        PAGE_OLD_SUPREMUM_END
    };
    page_header_get_field(page, PAGE_HEAP_TOP) - start - page_header_get_field(page, PAGE_GARBAGE)
}

pub fn page_get_free_space_of_empty(page_size: usize, comp: bool) -> usize {
    let start = if comp {
        PAGE_NEW_SUPREMUM_END
    } else {
        PAGE_OLD_SUPREMUM_END
    };
    page_size - start - PAGE_DIR - 2 * PAGE_DIR_SLOT_SIZE
}

/// Room at the top of the heap for `n_recs` new records, their directory slots counted
pub fn page_get_max_insert_size(page: &[u8], n_recs: usize) -> usize {
    let comp = page_is_comp(page);
    let start = if comp {
        PAGE_NEW_SUPREMUM_END
    } else {
        PAGE_OLD_SUPREMUM_END
    };
    let occupied = page_header_get_field(page, PAGE_HEAP_TOP) - start
        + page_dir_calc_reserved_space(n_recs + page_dir_get_n_heap(page) - 2);
    page_get_free_space_of_empty(page.len(), comp).saturating_sub(occupied)
}

pub fn page_get_max_insert_size_after_reorganize(page: &[u8], n_recs: usize) -> usize {
    let occupied = page_get_data_size(page) + page_dir_calc_reserved_space(n_recs + page_get_n_recs(page));
    page_get_free_space_of_empty(page.len(), page_is_comp(page)).saturating_sub(occupied)
}

/// `page_create_low`: an empty index page. The caller counts up the block's modify clock.
pub fn page_create_low(page: &mut [u8], comp: bool, page_type: page_type_t) {
    let size = page.len();
    fil_page_set_type(page, page_type);
    page[PAGE_HEADER..PAGE_HEADER + PAGE_HEADER_PRIV_END].fill(0);
    page_header_set_field(page, PAGE_N_DIR_SLOTS, 2);
    page_header_set_field(page, PAGE_DIRECTION, PAGE_NO_DIRECTION);
    let (infimum, supremum, end) = if comp {
        page[PAGE_DATA..PAGE_NEW_SUPREMUM_END].copy_from_slice(&infimum_supremum_compact);
        (PAGE_NEW_INFIMUM, PAGE_NEW_SUPREMUM, PAGE_NEW_SUPREMUM_END)
    } else {
        page[PAGE_DATA..PAGE_OLD_SUPREMUM_END].copy_from_slice(&infimum_supremum_redundant);
        (PAGE_OLD_INFIMUM, PAGE_OLD_SUPREMUM, PAGE_OLD_SUPREMUM_END)
    };
    page_header_set_field(page, PAGE_N_HEAP, PAGE_HEAP_NO_USER_LOW | (comp as usize) << 15);
    page_header_set_field(page, PAGE_HEAP_TOP, end);
    page[end..size - PAGE_DIR].fill(0);
    page_dir_slot_set_rec(page, 0, infimum);
    page_dir_slot_set_rec(page, 1, supremum);
}

/// Takes `need` bytes from the top of the heap; returns their offset and the heap number.
pub fn page_mem_alloc_heap(page: &mut [u8], need: usize) -> Option<(usize, usize)> {
    if page_get_max_insert_size(page, 1) < need {
        return None;
    }
    let block = page_header_get_field(page, PAGE_HEAP_TOP);
    page_header_set_field(page, PAGE_HEAP_TOP, block + need);
    let heap_no = page_dir_get_n_heap(page);
    page_dir_set_n_heap(page, heap_no + 1);
    Some((block, heap_no))
}

/// Takes the first record off the free list.
pub fn page_mem_alloc_free(page: &mut [u8], next_rec: usize, need: usize) {
    page_header_set_field(page, PAGE_FREE, next_rec);
    let garbage = page_header_get_field(page, PAGE_GARBAGE);
    page_header_set_field(page, PAGE_GARBAGE, garbage - need);
}

/// Puts a record, already out of the list, on the free list.
pub fn page_mem_free(page: &mut [u8], rec: usize, offsets: &Offsets) {
    let free = page_header_get_field(page, PAGE_FREE);
    page_rec_set_next(page, rec, free);
    page_header_set_field(page, PAGE_FREE, rec);
    let garbage = page_header_get_field(page, PAGE_GARBAGE);
    page_header_set_field(page, PAGE_GARBAGE, garbage + offsets.size());
    let n_recs = page_get_n_recs(page);
    page_header_set_field(page, PAGE_N_RECS, n_recs - 1);
}

/// Makes room for a slot after slot `start`.
fn page_dir_add_slot(page: &mut [u8], start: usize) {
    let n_slots = page_dir_get_n_slots(page);
    page_header_set_field(page, PAGE_N_DIR_SLOTS, n_slots + 1);
    let last = page_dir_get_nth_slot(page, n_slots - 1);
    let end = page_dir_get_nth_slot(page, start);
    page.copy_within(last..end, last - PAGE_DIR_SLOT_SIZE);
}

fn page_dir_delete_slot(page: &mut [u8], slot_no: usize) {
    let n_owned = page_dir_slot_get_n_owned(page, slot_no);
    page_dir_slot_set_n_owned(page, slot_no, 0);
    let up = page_dir_slot_get_n_owned(page, slot_no + 1);
    page_dir_slot_set_n_owned(page, slot_no + 1, n_owned + up);
    let n_slots = page_dir_get_n_slots(page);
    let last = page_dir_get_nth_slot(page, n_slots - 1);
    let end = page_dir_get_nth_slot(page, slot_no);
    page.copy_within(last..end, last + PAGE_DIR_SLOT_SIZE);
    mach_write_to_2(page, last, 0);
    page_header_set_field(page, PAGE_N_DIR_SLOTS, n_slots - 1);
}

pub fn page_dir_split_slot(page: &mut [u8], slot_no: usize) {
    let n_owned = page_dir_slot_get_n_owned(page, slot_no);
    let mut rec = page_dir_slot_get_rec(page, slot_no - 1);
    for _ in 0..n_owned / 2 {
        rec = page_rec_get_next(page, rec);
    }
    page_dir_add_slot(page, slot_no - 1);
    page_dir_slot_set_rec(page, slot_no, rec);
    page_dir_slot_set_n_owned(page, slot_no, n_owned / 2);
    page_dir_slot_set_n_owned(page, slot_no + 1, n_owned - n_owned / 2);
}

/// Mends a slot that owns too few records, from the one above it.
pub fn page_dir_balance_slot(page: &mut [u8], slot_no: usize) {
    if slot_no == page_dir_get_n_slots(page) - 1 {
        return;
    }
    let comp = page_is_comp(page);
    let n_owned = page_dir_slot_get_n_owned(page, slot_no);
    let up_n_owned = page_dir_slot_get_n_owned(page, slot_no + 1);
    if up_n_owned > PAGE_DIR_SLOT_MIN_N_OWNED {
        let old_rec = page_dir_slot_get_rec(page, slot_no);
        let new_rec = rec_get_next_offs(page, old_rec, comp);
        rec_set_n_owned(page, old_rec, comp, 0);
        rec_set_n_owned(page, new_rec, comp, n_owned + 1);
        page_dir_slot_set_rec(page, slot_no, new_rec);
        page_dir_slot_set_n_owned(page, slot_no + 1, up_n_owned - 1);
    } else {
        page_dir_delete_slot(page, slot_no);
    }
}

/// `page_simple_validate_old`, `page_simple_validate_new`: list, directory, free list and header agree with each
/// other. Safe on any bytes. The error says what is wrong.
pub fn page_simple_validate(page: &[u8]) -> Result<(), String> {
    let comp = page_is_comp(page);
    let n_slots = page_dir_get_n_slots(page);
    let heap_top = page_header_get_field(page, PAGE_HEAP_TOP);
    let n_heap = page_dir_get_n_heap(page);
    if !(2..=page.len() / 4).contains(&n_slots) || heap_top > page_dir_get_nth_slot(page, n_slots - 1) {
        return Err(format!("{n_slots} directory slots, heap top at {heap_top}"));
    }
    let mut rec = page_get_infimum_offset(page);
    let supremum = page_get_supremum_offset(page);
    let (mut count, mut own, mut slot) = (0, 1, 0);
    if page_dir_slot_get_rec(page, 0) != rec {
        return Err("the first slot is not the infimum".into());
    }
    loop {
        let n_owned = rec_get_n_owned(page, rec, comp);
        if n_owned != 0 {
            if n_owned != own || slot >= n_slots || page_dir_slot_get_rec(page, slot) != rec {
                return Err(format!(
                    "the record at {rec} owns {n_owned}, counted {own}, slot {slot}"
                ));
            }
            slot += 1;
            own = 0;
        }
        if rec == supremum {
            break;
        }
        count += 1;
        own += 1;
        if count > n_heap {
            return Err("the record list is circular".into());
        }
        rec = page_rec_try_get_next(page, rec).ok_or_else(|| format!("bad next record after {rec}"))?;
    }
    if rec_get_next_offs(page, rec, comp) != 0 || slot != n_slots || page_get_n_recs(page) + 1 != count {
        return Err(format!("{count} records and {slot} slots counted"));
    }
    let mut free = page_header_get_field(page, PAGE_FREE);
    while free != 0 {
        if free < PAGE_DATA || free >= heap_top || count > n_heap {
            return Err(format!("free list at {free}"));
        }
        count += 1;
        free = rec_get_next_offs(page, free, comp);
    }
    if count + 1 != n_heap {
        return Err(format!("{n_heap} records in the heap, {} counted", count + 1));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_page() {
        for comp in [false, true] {
            for size in [4096, 65536] {
                let mut p = vec![0xAA; size];
                page_create_low(&mut p, comp, FIL_PAGE_INDEX);
                assert_eq!(page_simple_validate(&p), Ok(()));
                assert_eq!(
                    page_get_max_insert_size(&p, 0),
                    page_get_free_space_of_empty(size, comp)
                );
                assert_eq!(
                    page_rec_get_next(&p, page_get_infimum_offset(&p)),
                    page_get_supremum_offset(&p)
                );
            }
        }
    }
}
