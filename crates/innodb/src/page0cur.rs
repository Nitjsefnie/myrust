// Copyright (c) 1994, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/page/page0cur.cc, storage/innobase/include/page0cur.h,
// storage/innobase/include/page0cur.ic.
//! Finding, inserting and deleting records in an index page. A place in a page is the offset of a record.

use std::cmp::Ordering;
use std::sync::atomic::Ordering::Relaxed;

use crate::data0data::*;
use crate::data0type::*;
use crate::dict0dict::*;
use crate::dict0mem::*;
use crate::fil0types::*;
use crate::mach0data::*;
use crate::mtr0log::*;
use crate::mtr0types::*;
use crate::page0page::*;
use crate::page0zip::*;
use crate::rem0cmp::*;
use crate::rem0rec::*;
use crate::univ::*;

/// Which record a search ends on: the first one greater than the key (G) or at least as great, the last one less than
/// the key (L) or at most as great
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub enum page_cur_mode_t {
    #[default]
    PAGE_CUR_G = 1,
    PAGE_CUR_GE,
    PAGE_CUR_L,
    PAGE_CUR_LE,
    /// Of an R-tree: records that lie in the key
    PAGE_CUR_CONTAIN = 7,
    PAGE_CUR_INTERSECT,
    /// Records that the key lies in
    PAGE_CUR_WITHIN,
    PAGE_CUR_DISJOINT,
    PAGE_CUR_MBR_EQUAL,
}
pub use page_cur_mode_t::*;

/// How many fields of the key agree with the record after the place found and with the one before
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct page_match_t {
    pub up_match: usize,
    pub low_match: usize,
}

/// `page_cur_search_with_match`. `m` goes in with the fields that agreed with the pages to the left and right.
pub fn page_cur_search_with_match(
    page: &[u8],
    index: &dict_index_t,
    tuple: &dtuple_t,
    mode: page_cur_mode_t,
    m: &mut page_match_t,
    offsets: &mut Offsets,
) -> usize {
    if mode == PAGE_CUR_LE
        && page_is_leaf(page)
        && !index.is_spatial()
        && page_header_get_field(page, PAGE_N_DIRECTION) > 3
        && page_header_get_field(page, PAGE_LAST_INSERT) != 0
        && page_header_get_field(page, PAGE_DIRECTION) == PAGE_RIGHT
        && let Some(rec) = page_cur_try_search_shortcut(page, index, tuple, m, offsets)
    {
        return rec;
    }
    let n_cmp = tuple.n_fields_cmp;
    let low_if_equal = matches!(mode, PAGE_CUR_G | PAGE_CUR_LE);
    let (mut low_match, mut up_match) = (m.low_match, m.up_match);
    // True if the key belongs after `rec`.
    let mut after = |rec: usize, low_match: &mut usize, up_match: &mut usize| {
        let mut matched = (*low_match).min(*up_match);
        rec_get_offsets(page, rec, index, offsets, n_cmp);
        let r = cmp_dtuple_rec_with_match(tuple, page, rec, index, offsets, &mut matched);
        let low = r == Ordering::Greater || r == Ordering::Equal && low_if_equal;
        *(if low { low_match } else { up_match }) = matched;
        low
    };
    let (mut low, mut up) = (0, page_dir_get_n_slots(page) - 1);
    while up - low > 1 {
        let mid = (low + up) / 2;
        if after(page_dir_slot_get_rec(page, mid), &mut low_match, &mut up_match) {
            low = mid;
        } else {
            up = mid;
        }
    }
    let mut low_rec = page_dir_slot_get_rec(page, low);
    let mut up_rec = page_dir_slot_get_rec(page, up);
    loop {
        let mid = page_rec_get_next(page, low_rec);
        if mid == up_rec {
            break;
        }
        if after(mid, &mut low_match, &mut up_match) {
            low_rec = mid;
        } else {
            up_rec = mid;
        }
    }
    *m = page_match_t { up_match, low_match };
    if mode <= PAGE_CUR_GE { up_rec } else { low_rec }
}

/// Looks first where the last record was inserted: keys often come in order.
fn page_cur_try_search_shortcut(
    page: &[u8],
    index: &dict_index_t,
    tuple: &dtuple_t,
    m: &mut page_match_t,
    offsets: &mut Offsets,
) -> Option<usize> {
    let rec = page_header_get_field(page, PAGE_LAST_INSERT);
    let mut low = m.low_match.min(m.up_match);
    let mut up = low;
    rec_get_offsets(page, rec, index, offsets, tuple.n_fields());
    if cmp_dtuple_rec_with_match(tuple, page, rec, index, offsets, &mut low).is_lt() {
        return None;
    }
    let next = page_rec_get_next(page, rec);
    if !page_rec_is_supremum(next) {
        rec_get_offsets(page, next, index, offsets, tuple.n_fields());
        if cmp_dtuple_rec_with_match(tuple, page, next, index, offsets, &mut up).is_ge() {
            return None;
        }
        m.up_match = up;
    }
    m.low_match = low;
    Some(rec)
}

/// `page_cur_search`
pub fn page_cur_search(page: &[u8], index: &dict_index_t, tuple: &dtuple_t, mode: page_cur_mode_t) -> usize {
    page_cur_search_with_match(page, index, tuple, mode, &mut Default::default(), &mut Offsets::new())
}

/// `page_cur_open_on_rnd_user_rec`; the infimum of an empty page
pub fn page_cur_open_on_rnd_user_rec(page: &[u8]) -> usize {
    use std::hash::BuildHasher;
    let n = page_get_n_recs(page) as u64;
    if n == 0 {
        return page_get_infimum_offset(page);
    }
    let r = std::hash::RandomState::new().hash_one(n);
    page_rec_get_nth(page, 1 + (r % n) as usize)
}

fn base_extra_size(comp: bool) -> usize {
    if comp {
        REC_N_NEW_EXTRA_BYTES
    } else {
        REC_N_OLD_EXTRA_BYTES
    }
}

fn rec_get_row_version(page: &[u8], rec: usize, comp: bool) -> u8 {
    let v = if comp {
        rec_new_is_versioned(page, rec)
    } else {
        rec_old_is_versioned(page, rec)
    };
    if v { page[rec - base_extra_size(comp) - 1] } else { 0 }
}

/// `page_cur_insert_rec_write_log`: the record as its difference from the one before it
fn page_cur_insert_rec_write_log(
    page: &[u8],
    insert_rec: usize,
    offsets: &Offsets,
    cursor_rec: usize,
    index: &dict_index_t,
    log: &mut mlog_t,
) {
    if !log.is_on() {
        return;
    }
    let mut cur_offsets = Offsets::new();
    rec_get_offsets(page, cursor_rec, index, &mut cur_offsets, ULINT_UNDEFINED);
    let comp = page_is_comp(page);
    let (extra, cur_extra) = (offsets.extra_size(), cur_offsets.extra_size());
    let (size, cur_size) = (offsets.size(), cur_offsets.size());
    let versions = if index.row_versions {
        (
            rec_get_row_version(page, insert_rec, comp),
            rec_get_row_version(page, cursor_rec, comp),
        )
    } else {
        (0, 0)
    };
    let ins = &page[insert_rec - extra..insert_rec - extra + size];
    let mut i = 0;
    if versions.0 == versions.1 && extra == cur_extra {
        let cur = &page[cursor_rec - cur_extra..cursor_rec - cur_extra + cur_size];
        let min = size.min(cur_size);
        loop {
            if ins[i] == cur[i] {
                i += 1;
            } else if i < extra && i >= extra - base_extra_size(comp) {
                // The page's own fields of the header do not count.
                i = extra;
            } else {
                break;
            }
            if i >= min {
                break;
            }
        }
    }
    let b = if log.mode == MTR_LOG_SHORT_INSERTS {
        &mut log.buf
    } else {
        let b = mlog_open_and_write_index(log, page, index, MLOG_REC_INSERT).unwrap();
        b.extend_from_slice(&(cursor_rec as u16).to_be_bytes());
        b
    };
    let bits = |rec| rec_get_info_and_status_bits(page, rec, comp);
    let left = (size - i) as u32;
    if bits(insert_rec) != bits(cursor_rec) || extra != cur_extra || size != cur_size || versions.0 != versions.1 {
        mach_write_compressed(b, 2 * left + 1);
        b.push(bits(insert_rec));
        mach_write_compressed(b, extra as u32);
        mach_write_compressed(b, i as u32);
    } else {
        mach_write_compressed(b, 2 * left);
    }
    b.extend_from_slice(&ins[i..]);
}

/// The body of `MLOG_REC_INSERT` behind the index: `page_cur_parse_insert_rec`. `None` if it is cut off or wrong.
pub fn page_cur_parse_insert_rec(
    is_short: bool,
    r: &mut Reader<'_>,
    page: Option<&mut [u8]>,
    index: &dict_index_t,
    zip: Option<zip_ref>,
) -> Option<()> {
    let mut cursor_rec = if is_short { 0 } else { r.u16()? };
    let end_seg_len = r.compressed()? as usize;
    let mut head = None;
    if end_seg_len & 1 != 0 {
        head = Some((r.u8()?, r.compressed()? as usize, r.compressed()? as usize));
    }
    let end = r.bytes(end_seg_len >> 1)?;
    let size = srv_page_size();
    if cursor_rec >= size || end.len() >= size || head.is_some_and(|h| h.1 >= size || h.2 >= size) {
        return None;
    }
    let Some(page) = page else { return Some(()) };
    if is_short {
        cursor_rec = page_rec_get_prev(page, page_get_supremum_offset(page));
    }
    let comp = page_is_comp(page);
    let mut offsets = Offsets::new();
    let mut cur_extra = 0;
    if head.is_none_or(|h| h.2 != 0) {
        rec_get_offsets(page, cursor_rec, index, &mut offsets, ULINT_UNDEFINED);
        cur_extra = offsets.extra_size();
    }
    let (bits, origin, mismatch) = match head {
        Some(h) => h,
        None => (
            rec_get_info_and_status_bits(page, cursor_rec, comp),
            cur_extra,
            offsets.size().checked_sub(end.len())?,
        ),
    };
    let mut buf = Vec::with_capacity(mismatch + end.len());
    buf.extend_from_slice(page.get((cursor_rec - cur_extra)..cursor_rec - cur_extra + mismatch)?);
    buf.extend_from_slice(end);
    if comp {
        rec_set_info_and_status_bits(&mut buf, origin, bits);
    } else {
        rec_set_info_bits(&mut buf, origin, false, bits & REC_INFO_BITS_MASK);
    }
    rec_get_offsets(&buf, origin, index, &mut offsets, ULINT_UNDEFINED);
    let mut log = mlog_t::none();
    if zip.is_some() {
        log.zip = zip;
        return page_cur_insert_rec_zip(page, cursor_rec, index, &buf, origin, &offsets, true, &mut log).map(|_| ());
    }
    page_cur_insert_rec_low(page, cursor_rec, index, &buf, origin, &offsets, &mut log).map(|_| ())
}

/// `page_cur_insert_rec_low`: inserts a copy of the record `rec` of `from` after `current_rec`; returns where it is.
/// `None` if there is no room.
pub fn page_cur_insert_rec_low(
    page: &mut [u8],
    current_rec: usize,
    index: &dict_index_t,
    from: &[u8],
    rec: usize,
    offsets: &Offsets,
    log: &mut mlog_t,
) -> Option<usize> {
    if log.zip.is_some() {
        return page_cur_insert_rec_zip(page, current_rec, index, from, rec, offsets, false, log);
    }
    let size = offsets.size();
    let comp = page_is_comp(page);
    let mut place = None;
    let free_rec = page_header_get_field(page, PAGE_FREE);
    if free_rec != 0 {
        let mut foffsets = Offsets::new();
        rec_get_offsets(page, free_rec, index, &mut foffsets, ULINT_UNDEFINED);
        if foffsets.size() >= size {
            let heap_no = rec_get_heap_no(page, free_rec, comp);
            let next = rec_get_next_offs(page, free_rec, comp);
            page_mem_alloc_free(page, next, size);
            place = Some((free_rec - foffsets.extra_size(), heap_no));
        }
    }
    let (start, heap_no) = match place {
        Some(p) => p,
        None => page_mem_alloc_heap(page, size)?,
    };
    let insert_rec = insert_rec_at(page, current_rec, index, from, rec, offsets, start, heap_no);
    page_cur_insert_rec_write_log(page, insert_rec, offsets, current_rec, index, log);
    Some(insert_rec)
}

/// Copies the record to `start` and puts it into the list, the directory and the header.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn insert_rec_at(
    page: &mut [u8],
    current_rec: usize,
    index: &dict_index_t,
    from: &[u8],
    rec: usize,
    offsets: &Offsets,
    start: usize,
    heap_no: usize,
) -> usize {
    let (size, comp) = (offsets.size(), page_is_comp(page));
    let from_start = rec - offsets.extra_size();
    page[start..start + size].copy_from_slice(&from[from_start..from_start + size]);
    let insert_rec = start + offsets.extra_size();
    let next_rec = page_rec_get_next(page, current_rec);
    page_rec_set_next(page, insert_rec, next_rec);
    page_rec_set_next(page, current_rec, insert_rec);
    let n_recs = page_get_n_recs(page);
    page_header_set_field(page, PAGE_N_RECS, n_recs + 1);
    rec_set_n_owned(page, insert_rec, comp, 0);
    rec_set_heap_no(page, insert_rec, comp, heap_no);
    let last_insert = page_header_get_field(page, PAGE_LAST_INSERT);
    if !index.is_spatial() {
        let direction = page_header_get_field(page, PAGE_DIRECTION);
        let n = page_header_get_field(page, PAGE_N_DIRECTION);
        let (direction, n) = if last_insert == 0 {
            (PAGE_NO_DIRECTION, 0)
        } else if last_insert == current_rec && direction != PAGE_LEFT {
            (PAGE_RIGHT, n + 1)
        } else if next_rec == last_insert && direction != PAGE_RIGHT {
            (PAGE_LEFT, n + 1)
        } else {
            (PAGE_NO_DIRECTION, 0)
        };
        page_header_set_field(page, PAGE_DIRECTION, direction);
        page_header_set_field(page, PAGE_N_DIRECTION, n);
    }
    page_header_set_field(page, PAGE_LAST_INSERT, insert_rec);
    let mut owner = next_rec;
    while rec_get_n_owned(page, owner, comp) == 0 {
        owner = page_rec_get_next(page, owner);
    }
    let n_owned = rec_get_n_owned(page, owner, comp);
    rec_set_n_owned(page, owner, comp, n_owned + 1);
    if n_owned == PAGE_DIR_SLOT_MAX_N_OWNED {
        let slot = page_dir_find_owner_slot(page, owner);
        page_dir_split_slot(page, slot);
    }
    insert_rec
}

/// `page_cur_insert_rec_zip`: the same on a page that has a compressed form: the record goes into its modification log, or the page is
/// compressed anew. `None` if it does not fit; the page is as it was. Records may have moved: see `zip.reorganized`.
#[allow(clippy::too_many_arguments)]
fn page_cur_insert_rec_zip(
    page: &mut [u8],
    current_rec: usize,
    index: &dict_index_t,
    from: &[u8],
    rec: usize,
    offsets: &Offsets,
    recovery: bool,
    log: &mut mlog_t,
) -> Option<usize> {
    let shared = log.zip.clone()?;
    let mut lock = shared.lock();
    let zip = &mut *lock;
    let (size, is_clust) = (offsets.size(), index.is_clustered());
    let level = page_zip_level.load(Relaxed) as u32;
    let mut current_rec = current_rec;
    let mut use_heap = false;
    let reorg_before_insert = page_has_garbage(page)
        && size > page_get_max_insert_size(page, 1)
        && size <= page_get_max_insert_size_after_reorganize(page, 1);
    if !page_zip_available(zip, is_clust, size, true) || reorg_before_insert {
        if !recovery && page_is_empty(page) {
            let (at, typ) = (page_get_level(page), fil_page_get_type(page));
            page_create_zip(page, zip, index, at, 0, typ, log);
            if !page_zip_available(zip, is_clust, size, true) {
                return None;
            }
            use_heap = true;
        } else if !recovery && reorg_before_insert {
            let pos = page_rec_get_n_recs_before(page, current_rec);
            if !page_zip_reorganize(zip, page, index, log) {
                assert!(page_zip_decompress(zip, page, false), "a page cannot be restored");
                return None;
            }
            current_rec = page_rec_get_nth(page, pos);
            use_heap = page_zip_available(zip, is_clust, size, true);
        }
        if !use_heap {
            let none = &mut mlog_t::none();
            let insert_rec = page_cur_insert_rec_low(page, current_rec, index, from, rec, offsets, none)?;
            if recovery {
                // The next record of the log has the compressed page.
                return Some(insert_rec);
            }
            let pos = page_rec_get_n_recs_before(page, insert_rec);
            if page_zip_reorganize(zip, page, index, log) {
                return Some(page_rec_get_nth(page, pos));
            }
            assert!(page_zip_decompress(zip, page, false), "a page cannot be restored");
            return None;
        }
    }
    let free_rec = match page_header_get_field(page, PAGE_FREE) {
        0 => None,
        _ if use_heap => None,
        free => Some(free),
    };
    let mut place = None;
    if let Some(free_rec) = free_rec {
        let mut foffsets = Offsets::new();
        rec_get_offsets(page, free_rec, index, &mut foffsets, ULINT_UNDEFINED);
        // The header of the free record has to stay where it is: its place is in the directory.
        if foffsets.size() >= size && foffsets.extra_size() == offsets.extra_size() {
            let heap_no = rec_get_heap_no(page, free_rec, true);
            let next = rec_get_next_offs(page, free_rec, true);
            page_mem_alloc_free(page, next, size);
            // What lies uncompressed must be zero where the new record does not write over it.
            if !page_is_leaf(page) {
                let end = free_rec + foffsets.data_size();
                if foffsets.size() > size {
                    page[end - REC_NODE_PTR_SIZE..end].fill(0);
                }
            } else if is_clust {
                let len = DATA_TRX_ID_LEN + DATA_ROLL_PTR_LEN;
                let at = foffsets.nth(index, index.get_sys_col_pos(DATA_TRX_ID)).0;
                if len + at + foffsets.extra_size() > size {
                    page[free_rec + at..free_rec + at + len].fill(0);
                }
            }
            place = Some((free_rec - foffsets.extra_size(), heap_no));
        }
    }
    let free_rec = free_rec.filter(|_| place.is_some());
    let (start, heap_no) = match place {
        Some(p) => p,
        None => {
            let p = page_mem_alloc_heap(page, size)?;
            page_zip_sync_header(zip, page);
            page_zip_dir_add_slot(zip, is_clust);
            p
        }
    };
    let insert_rec = insert_rec_at(page, current_rec, index, from, rec, offsets, start, heap_no);
    page_zip_sync_header(zip, page);
    page_zip_dir_insert(zip, current_rec, free_rec, insert_rec);
    page_zip_sync_owned(zip, page);
    page_zip_write_rec(zip, page, insert_rec, index, offsets, true);
    page_cur_insert_rec_write_log(page, insert_rec, offsets, current_rec, index, log);
    Some(insert_rec)
}

/// `page_cur_tuple_insert`: inserts the record that `tuple` becomes. `buf` is room for it; `offsets` are its fields'.
pub fn page_cur_tuple_insert(
    page: &mut [u8],
    current_rec: usize,
    index: &dict_index_t,
    tuple: &dtuple_t,
    buf: &mut Vec<u8>,
    offsets: &mut Offsets,
    log: &mut mlog_t,
) -> Option<usize> {
    buf.clear();
    buf.resize(rec_get_converted_size(index, tuple), 0);
    let rec = rec_convert_dtuple_to_rec(buf, index, tuple);
    rec_get_offsets(buf, rec, index, offsets, ULINT_UNDEFINED);
    page_cur_insert_rec_low(page, current_rec, index, buf, rec, offsets, log)
}

/// `page_copy_rec_list_end_to_created_page`: copies the records from `rec` on to an empty page.
pub fn page_copy_rec_list_end_to_created_page(
    new_page: &mut [u8],
    page: &[u8],
    rec: usize,
    index: &dict_index_t,
    log: &mut mlog_t,
) {
    let mut rec = if page_rec_is_infimum(rec) {
        page_rec_get_next(page, rec)
    } else {
        rec
    };
    if page_rec_is_supremum(rec) {
        return;
    }
    let comp = page_is_comp(new_page);
    let len_at = mlog_open_and_write_index(log, new_page, index, MLOG_LIST_END_COPY_CREATED).map(|b| {
        b.extend_from_slice(&[0; 4]);
        b.len()
    });
    let mode = log.mode;
    if mode == MTR_LOG_ALL {
        log.mode = MTR_LOG_SHORT_INSERTS;
    }
    let mut prev_rec = page_get_infimum_offset(new_page);
    let supremum = page_get_supremum_offset(new_page);
    let mut heap_top = if comp {
        PAGE_NEW_SUPREMUM_END
    } else {
        PAGE_OLD_SUPREMUM_END
    };
    let (mut count, mut slot, mut n_recs) = (0, 0, 0);
    const HALF: usize = PAGE_DIR_SLOT_MAX_N_OWNED.div_ceil(2);
    let mut offsets = Offsets::new();
    while !page_rec_is_supremum(rec) {
        rec_get_offsets(page, rec, index, &mut offsets, ULINT_UNDEFINED);
        let (size, extra) = (offsets.size(), offsets.extra_size());
        new_page[heap_top..heap_top + size].copy_from_slice(&page[rec - extra..rec - extra + size]);
        let insert_rec = heap_top + extra;
        rec_set_next_offs(new_page, prev_rec, comp, insert_rec);
        rec_set_n_owned(new_page, insert_rec, comp, 0);
        rec_set_heap_no(new_page, insert_rec, comp, PAGE_HEAP_NO_USER_LOW + n_recs);
        count += 1;
        n_recs += 1;
        if count == HALF {
            slot += 1;
            page_dir_slot_set_rec(new_page, slot, insert_rec);
            page_dir_slot_set_n_owned(new_page, slot, count);
            count = 0;
        }
        heap_top += size;
        page_cur_insert_rec_write_log(new_page, insert_rec, &offsets, prev_rec, index, log);
        prev_rec = insert_rec;
        rec = page_rec_get_next(page, rec);
    }
    if slot > 0 && count + 1 + HALF <= PAGE_DIR_SLOT_MAX_N_OWNED {
        // The last slot joins that of the supremum, which owned too few.
        count += HALF;
        page_dir_slot_set_n_owned(new_page, slot, 0);
        slot -= 1;
    }
    log.mode = mode;
    if let Some(at) = len_at {
        let len = (log.buf.len() - at) as u32;
        log.buf[at - 4..at].copy_from_slice(&len.to_be_bytes());
    }
    rec_set_next_offs(new_page, prev_rec, comp, supremum);
    page_dir_slot_set_rec(new_page, 1 + slot, supremum);
    page_dir_slot_set_n_owned(new_page, 1 + slot, count + 1);
    page_header_set_field(new_page, PAGE_N_DIR_SLOTS, 2 + slot);
    page_header_set_field(new_page, PAGE_HEAP_TOP, heap_top);
    let n_heap = PAGE_HEAP_NO_USER_LOW + n_recs;
    page_header_set_field(new_page, PAGE_N_HEAP, n_heap | (comp as usize) << 15);
    page_header_set_field(new_page, PAGE_N_RECS, n_recs);
    page_header_set_field(new_page, PAGE_LAST_INSERT, 0);
    page_header_set_field(new_page, PAGE_DIRECTION, PAGE_NO_DIRECTION);
    page_header_set_field(new_page, PAGE_N_DIRECTION, 0);
}

/// `page_parse_copy_rec_list_to_created_page`
pub fn page_parse_copy_rec_list_to_created_page(
    r: &mut Reader<'_>,
    page: Option<&mut [u8]>,
    index: &dict_index_t,
) -> Option<()> {
    let len = r.u32()? as usize;
    let body = r.bytes(len)?;
    let Some(page) = page else { return Some(()) };
    let mut r = Reader::new(body);
    while r.left() > 0 {
        page_cur_parse_insert_rec(true, &mut r, Some(page), index, None)?;
    }
    page_header_set_field(page, PAGE_LAST_INSERT, 0);
    if !index.is_spatial() {
        page_header_set_field(page, PAGE_DIRECTION, PAGE_NO_DIRECTION);
        page_header_set_field(page, PAGE_N_DIRECTION, 0);
    }
    Some(())
}

/// `page_cur_delete_rec`; returns the record after the deleted one. The caller counts up the block's modify clock.
pub fn page_cur_delete_rec(
    page: &mut [u8],
    current_rec: usize,
    index: &dict_index_t,
    offsets: &Offsets,
    recovery: bool,
    log: &mut mlog_t,
) -> usize {
    if page_get_n_recs(page) == 1 && !recovery {
        page_create_empty(page, index, log);
        return page_get_supremum_offset(page);
    }
    let slot = page_dir_find_owner_slot(page, current_rec);
    let n_owned = page_dir_slot_get_n_owned(page, slot);
    if let Some(b) = mlog_open_and_write_index(log, page, index, MLOG_REC_DELETE) {
        b.extend_from_slice(&(current_rec as u16).to_be_bytes());
    }
    page_header_set_field(page, PAGE_LAST_INSERT, 0);
    let mut rec = page_dir_slot_get_rec(page, slot - 1);
    let mut prev_rec = rec;
    while rec != current_rec {
        prev_rec = rec;
        rec = page_rec_get_next(page, rec);
    }
    let next_rec = page_rec_get_next(page, current_rec);
    page_rec_set_next(page, prev_rec, next_rec);
    if current_rec == page_dir_slot_get_rec(page, slot) {
        page_dir_slot_set_rec(page, slot, prev_rec);
    }
    page_dir_slot_set_n_owned(page, slot, n_owned - 1);
    let zip = log.zip.clone();
    if let Some(zip) = &zip {
        let free = page_header_get_field(page, PAGE_FREE);
        page_rec_set_next(page, current_rec, free);
        page_header_set_field(page, PAGE_FREE, current_rec);
        let garbage = page_header_get_field(page, PAGE_GARBAGE);
        page_header_set_field(page, PAGE_GARBAGE, garbage + offsets.size());
        page_zip_dir_delete(&mut zip.lock(), page, current_rec, index, offsets, free);
    } else {
        page_mem_free(page, current_rec, offsets);
    }
    if n_owned <= PAGE_DIR_SLOT_MIN_N_OWNED {
        page_dir_balance_slot(page, slot);
    }
    if let Some(zip) = &zip {
        let mut zip = zip.lock();
        page_zip_sync_header(&mut zip, page);
        page_zip_sync_owned(&mut zip, page);
    }
    next_rec
}
