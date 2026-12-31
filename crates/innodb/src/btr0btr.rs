// Copyright (c) 1994, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/btr/btr0btr.cc, storage/innobase/include/btr0btr.h,
// storage/innobase/include/btr0btr.ic.
//! The B-tree's shape: making it, splitting, joining and reorganizing its pages.

use crate::dict0mem::*;
use crate::mtr0log::*;
use crate::mtr0types::*;
use crate::page0page::*;
use crate::rem0rec::*;
use crate::ut0mem::*;

/// `btr_page_reorganize_low`: writes the records anew in key order, without garbage. The caller moves its cursor by the
/// record's number, and counts up the block's modify clock.
pub fn btr_page_reorganize_low(page: &mut [u8], index: &dict_index_t, log: &mut mlog_t) {
    let temp = aligned_copy(page);
    let sizes = |p: &[u8]| (page_get_data_size(p), page_get_max_insert_size_after_reorganize(p, 1));
    let before = sizes(page);
    let none = &mut mlog_t::none();
    page_create(
        page,
        page_is_comp(&temp),
        crate::fil0types::fil_page_get_type(&temp),
        none,
    );
    let ok = page_copy_rec_list_end_no_locks(page, &temp, page_get_infimum_offset(&temp), index, none);
    assert!(
        ok && before == sizes(page),
        "page {} does not fit itself",
        crate::fil0types::page_get_page_id(&temp)
    );
    if index.is_sec_or_ibuf() && page_is_leaf(page) && !index.table.is_temporary() {
        page_set_max_trx_id(page, page_get_max_trx_id(&temp), none);
    }
    mlog_open_and_write_index(log, page, index, MLOG_PAGE_REORGANIZE);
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
