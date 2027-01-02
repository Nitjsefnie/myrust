// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/lob/zlob0first.cc, storage/innobase/lob/zlob0index.cc,
// storage/innobase/lob/lob0impl.cc, storage/innobase/include/zlob0first.h, storage/innobase/include/zlob0index.h,
// storage/innobase/include/lob0impl.h.
//! External values of compressed tables that have more than [`Z_CHUNK_SIZE`] bytes. The value is cut into chunks, each a
//! zlib stream of its own with an index entry; a chunk takes whole pages, and its end may share a page with the ends of
//! others, as a fragment.

use miniz_oxide::deflate::compress_to_vec_zlib;
use std::sync::atomic::Ordering::Relaxed;

use crate::btr0btr::*;
use crate::data0data::*;
use crate::db0err::*;
use crate::dict0mem::*;
use crate::fil0types::*;
use crate::fut0lst::*;
use crate::lob0impl::*;
use crate::mtr0mtr::*;
use crate::page0zip::page_zip_level;
use crate::sync0rw::*;
use crate::univ::*;

pub const Z_CHUNK_SIZE: usize = 128 * 1024;
pub const FRAG_ID_NULL: usize = 0xFFFF;

/// `z_first_page_t`. Up to the number of the transaction it is as the first page of an uncompressed value.
pub mod z_first_page {
    use super::*;
    pub use crate::lob0lob::first_page::{
        OFFSET_DATA_LEN, OFFSET_LAST_TRX_ID, OFFSET_LOB_VERSION, OFFSET_TRX_ID, OFFSET_VERSION,
    };
    pub const OFFSET_INDEX_PAGE_NO: usize = OFFSET_TRX_ID + 6;
    pub const OFFSET_FRAG_NODES_PAGE_NO: usize = OFFSET_INDEX_PAGE_NO + 4;
    pub const OFFSET_FREE_LIST: usize = OFFSET_FRAG_NODES_PAGE_NO + 4;
    pub const OFFSET_INDEX_LIST: usize = OFFSET_FREE_LIST + FLST_BASE_NODE_SIZE;
    pub const OFFSET_FREE_FRAG_LIST: usize = OFFSET_INDEX_LIST + FLST_BASE_NODE_SIZE;
    pub const OFFSET_FRAG_LIST: usize = OFFSET_FREE_FRAG_LIST + FLST_BASE_NODE_SIZE;
    pub const OFFSET_INDEX_BEGIN: usize = OFFSET_FRAG_LIST + FLST_BASE_NODE_SIZE;

    /// `get_n_index_entries`, `get_n_frag_entries`
    pub const fn n_entries(size: usize) -> (usize, usize) {
        match size {
            0..=1024 => (5, 5),
            1025..=2048 => (20, 20),
            2049..=4096 => (40, 40),
            4097..=8192 => (80, 100),
            _ => (100, 200),
        }
    }

    pub const fn begin_frag_entries(size: usize) -> usize {
        OFFSET_INDEX_BEGIN + n_entries(size).0 * z_index_entry::SIZE
    }

    pub const fn begin_data(size: usize) -> usize {
        begin_frag_entries(size) + n_entries(size).1 * z_frag_entry::SIZE
    }
}

/// `z_index_entry_t`. Up to the number of its page it is as the entry of an uncompressed value.
pub mod z_index_entry {
    pub use crate::lob0lob::index_entry::*;
    pub const OFFSET_Z_FRAG_ID: usize = OFFSET_PAGE_NO + 4;
    pub const OFFSET_DATA_LEN: usize = OFFSET_Z_FRAG_ID + 2;
    pub const OFFSET_ZDATA_LEN: usize = OFFSET_DATA_LEN + 4;
    pub const OFFSET_LOB_VERSION: usize = OFFSET_ZDATA_LEN + 4;
    pub const SIZE: usize = OFFSET_LOB_VERSION + 4;
}

/// `z_frag_entry_t`: what the first page knows of a page of fragments
pub mod z_frag_entry {
    use super::*;
    pub const OFFSET_PREV: usize = 0;
    pub const OFFSET_NEXT: usize = OFFSET_PREV + FIL_ADDR_SIZE;
    pub const OFFSET_PAGE_NO: usize = OFFSET_NEXT + FIL_ADDR_SIZE;
    pub const OFFSET_N_FRAGS: usize = OFFSET_PAGE_NO + 4;
    pub const OFFSET_USED_LEN: usize = OFFSET_N_FRAGS + 2;
    pub const OFFSET_TOTAL_FREE_LEN: usize = OFFSET_USED_LEN + 2;
    pub const OFFSET_BIG_FREE_LEN: usize = OFFSET_TOTAL_FREE_LEN + 2;
    pub const SIZE: usize = OFFSET_BIG_FREE_LEN + 2;
}

/// Of pages of index entries and of entries of fragment pages
const LOB_PAGE_DATA: usize = FIL_PAGE_DATA + 1;

/// `plist_base_node_t`, `plist_node_t`: a list within a page
mod plist {
    pub const LEN: usize = 0;
    pub const FIRST: usize = 4;
    pub const LAST: usize = 6;
    pub const BASE_SIZE: usize = 8;
    pub const PREV: usize = 0;
    pub const NEXT: usize = 2;
    pub const SIZE: usize = 4;
}

/// `frag_node_t`: a fragment begins with its place in a list, its length and its number.
mod frag_node {
    pub const OFFSET_LEN: usize = super::plist::SIZE;
    pub const OFFSET_FRAG_ID: usize = OFFSET_LEN + 2;
    pub const OFFSET_DATA: usize = OFFSET_FRAG_ID + 2;
}

const SIZE_OF_PAGE_DIR_ENTRY: usize = 2;

/// `z_frag_page_t`
#[derive(Clone, Copy)]
pub(crate) struct FragPage {
    page: ptr_t,
    size: usize,
}

impl FragPage {
    const OFFSET_FRAG_ENTRY: usize = FIL_PAGE_DATA + 1;
    const OFFSET_FREE_LIST: usize = Self::OFFSET_FRAG_ENTRY + FIL_ADDR_SIZE;
    const OFFSET_FRAGS_LIST: usize = Self::OFFSET_FREE_LIST + plist::BASE_SIZE;
    const OFFSET_FRAGS_BEGIN: usize = Self::OFFSET_FRAGS_LIST + plist::BASE_SIZE;
    /// From the end of the page
    const OFFSET_PAGE_DIR_ENTRY_COUNT: usize = FIL_PAGE_DATA_END + 2;

    pub fn new(mtr: &mtr_t, b: block_t) -> Self {
        FragPage {
            page: ptr_t::new(b, 0),
            size: mtr.page_size(b).physical,
        }
    }

    const fn max_payload(size: usize) -> usize {
        size - Self::OFFSET_FRAGS_BEGIN - Self::OFFSET_PAGE_DIR_ENTRY_COUNT
    }

    /// The part of a chunk, in a page of `size` bytes, that fragment `id` has
    pub fn data(page: &[u8], size: usize, id: usize) -> Option<&[u8]> {
        let at = crate::mach0data::mach_read_from_2(page, Self::nth_dir_entry(size, id)?);
        let len = crate::mach0data::mach_read_from_2(page, at + frag_node::OFFSET_LEN);
        page.get(at + frag_node::OFFSET_DATA..at + len)
    }

    fn nth_dir_entry(size: usize, id: usize) -> Option<usize> {
        size.checked_sub(Self::OFFSET_PAGE_DIR_ENTRY_COUNT + (id + 1) * SIZE_OF_PAGE_DIR_ENTRY)
    }

    fn slot(&self, id: usize) -> ptr_t {
        let at = Self::nth_dir_entry(self.size, id);
        self.page.at(at.expect("the directory is in the page"))
    }

    fn n_dir(&self) -> ptr_t {
        self.page.at(self.size - Self::OFFSET_PAGE_DIR_ENTRY_COUNT)
    }

    /// `slots_end_ptr`: the last fragment may go as far.
    fn slots_end(&self, mtr: &mtr_t) -> usize {
        self.n_dir().o - mtr.read_2(self.n_dir()) * SIZE_OF_PAGE_DIR_ENTRY
    }

    fn first(&self, mtr: &mtr_t, list: usize) -> usize {
        mtr.read_2(self.page.at(list + plist::FIRST))
    }

    fn total_len(&self, mtr: &mtr_t, node: usize) -> usize {
        mtr.read_2(self.page.at(node + frag_node::OFFSET_LEN))
    }

    fn set_total_len(&self, mtr: &mut mtr_t, node: usize, len: usize) {
        mtr.write_2(self.page.at(node + frag_node::OFFSET_LEN), len);
    }

    fn set_frag_id(&self, mtr: &mut mtr_t, node: usize, id: usize) {
        mtr.write_2(self.page.at(node + frag_node::OFFSET_FRAG_ID), id);
    }

    fn next(&self, mtr: &mtr_t, node: usize) -> usize {
        mtr.read_2(self.page.at(node + plist::NEXT))
    }

    fn nodes(&self, mtr: &mtr_t, list: usize) -> Vec<usize> {
        let first = Some(self.first(mtr, list)).filter(|n| *n != 0);
        std::iter::successors(first, |n| Some(self.next(mtr, *n)).filter(|n| *n != 0)).collect()
    }

    /// Writes `node` where the list has the neighbour `of` of it: in that, or in the base if there is none.
    fn link(&self, mtr: &mut mtr_t, list: usize, of: usize, (in_node, in_base): (usize, usize), node: usize) {
        let at = if of == 0 { list + in_base } else { of + in_node };
        mtr.write_2(self.page.at(at), node);
    }

    fn add_to_len(&self, mtr: &mut mtr_t, list: usize, n: i32) {
        let len = mtr.read_4(self.page.at(list + plist::LEN));
        mtr.write_4(self.page.at(list + plist::LEN), len.wrapping_add_signed(n));
    }

    /// `plist_base_node_t::insert_before`; before 0 it is the last.
    fn list_insert(&self, mtr: &mut mtr_t, list: usize, before: usize, node: usize) {
        let prev = match before {
            0 => mtr.read_2(self.page.at(list + plist::LAST)),
            _ => mtr.read_2(self.page.at(before + plist::PREV)),
        };
        mtr.write_2(self.page.at(node + plist::PREV), prev);
        mtr.write_2(self.page.at(node + plist::NEXT), before);
        self.link(mtr, list, prev, (plist::NEXT, plist::FIRST), node);
        self.link(mtr, list, before, (plist::PREV, plist::LAST), node);
        self.add_to_len(mtr, list, 1);
    }

    fn list_remove(&self, mtr: &mut mtr_t, list: usize, node: usize) {
        let prev = mtr.read_2(self.page.at(node + plist::PREV));
        let next = self.next(mtr, node);
        self.link(mtr, list, prev, (plist::NEXT, plist::FIRST), next);
        self.link(mtr, list, next, (plist::PREV, plist::LAST), prev);
        mtr.write_2(self.page.at(node + plist::NEXT), 0);
        mtr.write_2(self.page.at(node + plist::PREV), 0);
        self.add_to_len(mtr, list, -1);
    }

    /// Both lists are in the order of the places in the page.
    fn list_insert_in_order(&self, mtr: &mut mtr_t, list: usize, node: usize) {
        let before = self.nodes(mtr, list).into_iter().find(|n| node < *n);
        self.list_insert(mtr, list, before.unwrap_or(0), node);
    }

    fn big_free_len(&self, mtr: &mtr_t) -> usize {
        let free = self.nodes(mtr, Self::OFFSET_FREE_LIST);
        free.iter().map(|n| self.total_len(mtr, *n)).max().unwrap_or(0)
    }

    /// `z_frag_page_t::alloc`
    fn alloc(mtr: &mut mtr_t, index: &dict_index_t, first: ptr_t) -> DbResult<FragPage> {
        let hint = mtr.id(first.b).page_no + 1;
        let b = alloc_lob_page(mtr, index, hint)?;
        let page = FragPage::new(mtr, b);
        let (p, page_no) = (page.page, mtr.id(page.page.b).page_no);
        mtr.write_2(p.at(FIL_PAGE_TYPE), FIL_PAGE_TYPE_ZLOB_FRAG as usize);
        mtr.write_1(p.at(FIL_PAGE_DATA), 0);
        // Before 8.0.17 these pages were in no list: the first page has 0 then.
        let top = mtr.read_4(first.at(FIL_PAGE_PREV));
        if top != 0 {
            if top != FIL_NULL {
                let next = mtr.page_get(page_id_t::new(index.space, top), RW_X_LATCH)?;
                mtr.write_4(ptr_t::new(next, FIL_PAGE_PREV), page_no);
            }
            mtr.write_4(p.at(FIL_PAGE_NEXT), top);
            mtr.write_4(p.at(FIL_PAGE_PREV), FIL_NULL);
            mtr.write_4(first.at(FIL_PAGE_PREV), page_no);
        }
        flst_write_addr(mtr, p.at(Self::OFFSET_FRAG_ENTRY), FIL_ADDR_NULL);
        page.set_total_len(mtr, Self::OFFSET_FRAGS_BEGIN, Self::max_payload(page.size));
        page.set_frag_id(mtr, Self::OFFSET_FRAGS_BEGIN, FRAG_ID_NULL);
        page.list_insert(mtr, Self::OFFSET_FREE_LIST, 0, Self::OFFSET_FRAGS_BEGIN);
        Ok(page)
    }

    /// `z_frag_page_t::alloc_fragment`: of `size` bytes; `None` if there is no room.
    fn alloc_fragment(&self, mtr: &mut mtr_t, size: usize) -> Option<usize> {
        let free = self.nodes(mtr, Self::OFFSET_FREE_LIST);
        let node = free.iter().copied().max_by_key(|n| self.total_len(mtr, *n))?;
        let len = self.total_len(mtr, node);
        let needs = frag_node::OFFSET_DATA + size;
        let n_dir = mtr.read_2(self.n_dir());
        let id = (0..n_dir).find(|id| mtr.read_2(self.slot(*id)) == 0).unwrap_or(n_dir);
        // A new entry of the directory is taken from the last fragment.
        let takes = id == n_dir && node + len == self.slots_end(mtr);
        let exact = len == needs + if takes { SIZE_OF_PAGE_DIR_ENTRY } else { 0 };
        if !exact && len < needs + SIZE_OF_PAGE_DIR_ENTRY + frag_node::OFFSET_DATA + 1 {
            return None;
        }
        if id == n_dir {
            // `alloc_dir_entry`
            let last = *free.last()?;
            let len = self.total_len(mtr, last);
            if last + len != self.slots_end(mtr) || len <= frag_node::OFFSET_DATA + SIZE_OF_PAGE_DIR_ENTRY {
                return None;
            }
            mtr.write_2(self.n_dir(), n_dir + 1);
            self.set_total_len(mtr, last, len - SIZE_OF_PAGE_DIR_ENTRY);
        }
        if !exact {
            // `split_free_frag`
            let rest = self.total_len(mtr, node) - needs;
            self.set_total_len(mtr, node, needs);
            self.set_total_len(mtr, node + needs, rest);
            self.set_frag_id(mtr, node + needs, FRAG_ID_NULL);
            let next = self.next(mtr, node);
            self.list_insert(mtr, Self::OFFSET_FREE_LIST, next, node + needs);
        }
        self.list_remove(mtr, Self::OFFSET_FREE_LIST, node);
        self.list_insert_in_order(mtr, Self::OFFSET_FRAGS_LIST, node);
        self.set_frag_id(mtr, node, id);
        mtr.write_2(self.slot(id), node);
        Some(id)
    }

    /// `z_frag_page_t::dealloc_fragment`. True if the page has no fragments any more.
    pub fn dealloc_fragment(&self, mtr: &mut mtr_t, id: usize) -> bool {
        let node = mtr.read_2(self.slot(id));
        self.list_remove(mtr, Self::OFFSET_FRAGS_LIST, node);
        self.set_frag_id(mtr, node, FRAG_ID_NULL);
        self.list_insert_in_order(mtr, Self::OFFSET_FREE_LIST, node);
        // `merge_free_frags`
        let mut at = mtr.read_2(self.page.at(node + plist::PREV));
        if at == 0 {
            at = node;
        }
        while at != 0 && at <= node {
            let (len, next) = (self.total_len(mtr, at), self.next(mtr, at));
            if next != 0 && at + len == next {
                let more = self.total_len(mtr, next);
                self.set_total_len(mtr, at, len + more);
                self.list_remove(mtr, Self::OFFSET_FREE_LIST, next);
            } else {
                at = next;
            }
        }
        mtr.write_2(self.slot(id), 0);
        // `dealloc_frag_id`: free entries at the end of the directory go to the last free fragment.
        let last = *self.nodes(mtr, Self::OFFSET_FREE_LIST).last().expect("one is free");
        if last + self.total_len(mtr, last) == self.slots_end(mtr) {
            let mut n_dir = mtr.read_2(self.n_dir());
            while n_dir > 0 && mtr.read_2(self.slot(n_dir - 1)) == 0 {
                n_dir -= 1;
                let len = self.total_len(mtr, last);
                self.set_total_len(mtr, last, len + SIZE_OF_PAGE_DIR_ENTRY);
                mtr.write_2(self.n_dir(), n_dir);
            }
        }
        self.first(mtr, Self::OFFSET_FRAGS_LIST) == 0
    }

    /// `z_frag_page_t::get_frag_entry_x`
    pub fn entry(&self, mtr: &mut mtr_t) -> DbResult<ptr_t> {
        let addr = flst_read_addr(mtr.page(self.page.b), Self::OFFSET_FRAG_ENTRY);
        mtr.fut_get_ptr(mtr.id(self.page.b).space, addr, RW_X_LATCH)
    }

    /// `z_frag_entry_t::update`
    pub fn update_entry(&self, mtr: &mut mtr_t, e: ptr_t) {
        use z_frag_entry::*;
        let sum = |mtr: &mtr_t, list| {
            let nodes = self.nodes(mtr, list);
            let payload = |n: &usize| self.total_len(mtr, *n) - frag_node::OFFSET_DATA;
            (nodes.len(), nodes.iter().map(payload).sum::<usize>())
        };
        let (n_frags, used) = sum(mtr, Self::OFFSET_FRAGS_LIST);
        let (_, free) = sum(mtr, Self::OFFSET_FREE_LIST);
        let big = self.big_free_len(mtr);
        mtr.write_4(e.at(OFFSET_PAGE_NO), mtr.id(self.page.b).page_no);
        mtr.write_2(e.at(OFFSET_N_FRAGS), n_frags);
        mtr.write_2(e.at(OFFSET_USED_LEN), used);
        mtr.write_2(e.at(OFFSET_TOTAL_FREE_LEN), free);
        mtr.write_2(e.at(OFFSET_BIG_FREE_LEN), big);
    }
}

fn init_frag_entry(mtr: &mut mtr_t, e: ptr_t) {
    use z_frag_entry::*;
    flst_write_addr(mtr, e.at(OFFSET_PREV), FIL_ADDR_NULL);
    flst_write_addr(mtr, e.at(OFFSET_NEXT), FIL_ADDR_NULL);
    mtr.write_4(e.at(OFFSET_PAGE_NO), FIL_NULL);
    for o in [
        OFFSET_N_FRAGS,
        OFFSET_USED_LEN,
        OFFSET_TOTAL_FREE_LEN,
        OFFSET_BIG_FREE_LEN,
    ] {
        mtr.write_2(e.at(o), 0);
    }
}

/// `z_index_entry_t::init`
pub(crate) fn z_index_entry_init(mtr: &mut mtr_t, e: ptr_t) {
    use z_index_entry::*;
    flst_write_addr(mtr, e.at(OFFSET_PREV), FIL_ADDR_NULL);
    flst_write_addr(mtr, e.at(OFFSET_NEXT), FIL_ADDR_NULL);
    flst_init(mtr, e.at(OFFSET_VERSIONS));
    set_trx_id(mtr, e.at(OFFSET_TRXID), 0);
    mtr.write_4(e.at(OFFSET_TRX_UNDO_NO), 0);
    mtr.write_4(e.at(OFFSET_PAGE_NO), FIL_NULL);
    mtr.write_2(e.at(OFFSET_Z_FRAG_ID), FRAG_ID_NULL);
    mtr.write_4(e.at(OFFSET_DATA_LEN), 0);
    mtr.write_4(e.at(OFFSET_ZDATA_LEN), 0);
}

/// `z_first_page_t::alloc`, `init`
fn z_first_page_alloc(mtr: &mut mtr_t, index: &dict_index_t) -> DbResult<ptr_t> {
    use z_first_page::*;
    let p = ptr_t::new(alloc_lob_page(mtr, index, FIL_NULL)?, 0);
    let size = mtr.page_size(p.b).physical;
    mtr.write_2(p.at(FIL_PAGE_TYPE), FIL_PAGE_TYPE_ZLOB_FIRST as usize);
    mtr.write_1(p.at(OFFSET_VERSION), 0);
    mtr.write_4(p.at(OFFSET_DATA_LEN), 0);
    mtr.write_4(p.at(FIL_PAGE_NEXT), FIL_NULL);
    mtr.write_4(p.at(FIL_PAGE_PREV), FIL_NULL);
    set_trx_id(mtr, p.at(OFFSET_TRX_ID), 0);
    for list in [
        OFFSET_FREE_LIST,
        OFFSET_INDEX_LIST,
        OFFSET_FREE_FRAG_LIST,
        OFFSET_FRAG_LIST,
    ] {
        flst_init(mtr, p.at(list));
    }
    let (n_index, n_frag) = n_entries(size);
    add_index_entries(mtr, p, p.at(OFFSET_INDEX_BEGIN), n_index)?;
    add_frag_entries(mtr, p, p.at(begin_frag_entries(size)), n_frag)?;
    mtr.write_4(p.at(OFFSET_FRAG_NODES_PAGE_NO), FIL_NULL);
    mtr.write_4(p.at(OFFSET_INDEX_PAGE_NO), FIL_NULL);
    Ok(p)
}

fn add_index_entries(mtr: &mut mtr_t, first: ptr_t, at: ptr_t, n: usize) -> DbResult<()> {
    for e in (0..n).map(|i| at.at(i * z_index_entry::SIZE)) {
        z_index_entry_init(mtr, e);
        flst_add_last(mtr, first.at(z_first_page::OFFSET_FREE_LIST), e)?;
    }
    Ok(())
}

fn add_frag_entries(mtr: &mut mtr_t, first: ptr_t, at: ptr_t, n: usize) -> DbResult<()> {
    for e in (0..n).map(|i| at.at(i * z_frag_entry::SIZE)) {
        init_frag_entry(mtr, e);
        flst_add_last(mtr, first.at(z_first_page::OFFSET_FREE_FRAG_LIST), e)?;
    }
    Ok(())
}

/// `z_index_page_t::alloc`, `z_frag_node_page_t::alloc`: a further page of entries, in front of the list that begins at `link` in the
/// first page. Returns its first entry, and the room for entries.
fn entry_page_alloc(mtr: &mut mtr_t, index: &dict_index_t, typ: page_type_t, link: ptr_t) -> DbResult<(ptr_t, usize)> {
    let p = ptr_t::new(alloc_lob_page(mtr, index, FIL_NULL)?, 0);
    mtr.write_2(p.at(FIL_PAGE_TYPE), typ as usize);
    mtr.write_1(p.at(FIL_PAGE_DATA), 0);
    let next = mtr.read_4(link);
    mtr.write_4(p.at(FIL_PAGE_NEXT), next);
    mtr.write_4(link, mtr.id(p.b).page_no);
    let room = mtr.page_size(p.b).physical - FIL_PAGE_DATA_END - LOB_PAGE_DATA;
    Ok((p.at(LOB_PAGE_DATA), room))
}

/// The first entry of a list, taken off it
fn take_first(mtr: &mut mtr_t, list: ptr_t) -> DbResult<Option<ptr_t>> {
    let addr = flst_get_first(mtr.page(list.b), list.o);
    if addr.is_null() {
        return Ok(None);
    }
    let e = mtr.fut_get_ptr(mtr.id(list.b).space, addr, RW_X_LATCH)?;
    flst_remove(mtr, list, e)?;
    Ok(Some(e))
}

/// `z_first_page_t::alloc_index_entry`
fn alloc_index_entry(mtr: &mut mtr_t, index: &dict_index_t, first: ptr_t) -> DbResult<ptr_t> {
    let free = first.at(z_first_page::OFFSET_FREE_LIST);
    if let Some(e) = take_first(mtr, free)? {
        return Ok(e);
    }
    let link = first.at(z_first_page::OFFSET_INDEX_PAGE_NO);
    let (at, room) = entry_page_alloc(mtr, index, FIL_PAGE_TYPE_ZLOB_INDEX, link)?;
    add_index_entries(mtr, first, at, room / z_index_entry::SIZE)?;
    take_first(mtr, free)?.ok_or(dberr_t::DB_CORRUPTION)
}

/// `z_first_page_t::alloc_frag_entry`
fn alloc_frag_entry(mtr: &mut mtr_t, index: &dict_index_t, first: ptr_t) -> DbResult<ptr_t> {
    let free = first.at(z_first_page::OFFSET_FREE_FRAG_LIST);
    let e = match take_first(mtr, free)? {
        Some(e) => e,
        None => {
            let link = first.at(z_first_page::OFFSET_FRAG_NODES_PAGE_NO);
            let (at, room) = entry_page_alloc(mtr, index, FIL_PAGE_TYPE_ZLOB_FRAG_ENTRY, link)?;
            add_frag_entries(mtr, first, at, room / z_frag_entry::SIZE)?;
            take_first(mtr, free)?.ok_or(dberr_t::DB_CORRUPTION)?
        }
    };
    flst_add_first(mtr, first.at(z_first_page::OFFSET_FRAG_LIST), e)?;
    Ok(e)
}

/// `z_first_page_t::alloc_fragment`, and the data in it. Returns the page and the number of the fragment.
fn insert_fragment(mtr: &mut mtr_t, index: &dict_index_t, first: ptr_t, data: &[u8]) -> DbResult<(page_no_t, usize)> {
    let list = first.at(z_first_page::OFFSET_FRAG_LIST);
    let mut addr = flst_get_first(mtr.page(list.b), list.o);
    let mut found = None;
    while !addr.is_null() && found.is_none() {
        let e = mtr.fut_get_ptr(index.space, addr, RW_X_LATCH)?;
        if mtr.read_2(e.at(z_frag_entry::OFFSET_BIG_FREE_LEN)) >= data.len() + frag_node::OFFSET_DATA {
            let page_no = mtr.read_4(e.at(z_frag_entry::OFFSET_PAGE_NO));
            let b = mtr.page_get(page_id_t::new(index.space, page_no), RW_X_LATCH)?;
            let page = FragPage::new(mtr, b);
            found = page.alloc_fragment(mtr, data.len()).map(|id| (page, e, id));
        }
        addr = flst_get_next_addr(mtr.page(e.b), e.o);
    }
    let (page, e, id) = match found {
        Some(found) => found,
        None => {
            let page = FragPage::alloc(mtr, index, first)?;
            let e = alloc_frag_entry(mtr, index, first)?;
            let addr = mtr.fsp_addr(e);
            flst_write_addr(mtr, page.page.at(FragPage::OFFSET_FRAG_ENTRY), addr);
            let id = page.alloc_fragment(mtr, data.len()).ok_or(dberr_t::DB_CORRUPTION)?;
            (page, e, id)
        }
    };
    let node = mtr.read_2(page.slot(id));
    mtr.write_bytes(page.page.at(node + frag_node::OFFSET_DATA), data);
    page.update_entry(mtr, e);
    Ok((mtr.id(page.page.b).page_no, id))
}

/// `z_insert_strm`: a chunk as it is compressed. Returns its first page, and the number of the fragment at its end.
fn z_insert_strm(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    first: ptr_t,
    trx_id: trx_id_t,
    data: &[u8],
) -> DbResult<(page_no_t, usize)> {
    use crate::lob0lob::data_page;
    use z_first_page::*;
    let size = mtr.page_size(first.b).physical;
    let can_data_fit = |len: usize| len < FragPage::max_payload(size) / 4;
    let (mut start, mut prev) = (FIL_NULL, None);
    let mut rest = data;
    if mtr.read_4(first.at(OFFSET_DATA_LEN)) == 0 {
        let now;
        (now, rest) = rest.split_at(rest.len().min(size - begin_data(size) - FIL_PAGE_DATA_END));
        mtr.write_bytes(first.at(begin_data(size)), now);
        mtr.write_4(first.at(OFFSET_DATA_LEN), now.len() as u32);
        set_trx_id(mtr, first.at(OFFSET_TRX_ID), trx_id);
        mtr.write_4(first.at(FIL_PAGE_NEXT), FIL_NULL);
        (start, prev) = (mtr.id(first.b).page_no, Some(first));
    }
    while !rest.is_empty() {
        let (page_no, frag_id, page) = if can_data_fit(rest.len()) {
            let (page_no, id) = insert_fragment(mtr, index, first, std::mem::take(&mut rest))?;
            (page_no, id, None)
        } else {
            // `z_data_page_t`
            let hint = mtr.id(first.b).page_no + 1;
            let p = ptr_t::new(alloc_lob_page(mtr, index, hint)?, 0);
            let now;
            (now, rest) = rest.split_at(rest.len().min(size - data_page::LOB_PAGE_DATA - FIL_PAGE_DATA_END));
            mtr.write_2(p.at(FIL_PAGE_TYPE), FIL_PAGE_TYPE_ZLOB_DATA as usize);
            mtr.write_1(p.at(data_page::OFFSET_VERSION), 0);
            mtr.write_4(p.at(FIL_PAGE_NEXT), FIL_NULL);
            mtr.write_bytes(p.at(data_page::LOB_PAGE_DATA), now);
            mtr.write_4(p.at(data_page::OFFSET_DATA_LEN), now.len() as u32);
            set_trx_id(mtr, p.at(data_page::OFFSET_TRX_ID), trx_id);
            (mtr.id(p.b).page_no, FRAG_ID_NULL, Some(p))
        };
        match prev {
            Some(prev) => mtr.write_4(prev.at(FIL_PAGE_NEXT), page_no),
            None => start = page_no,
        }
        if frag_id != FRAG_ID_NULL {
            return Ok((start, frag_id));
        }
        prev = page;
    }
    Ok((start, FRAG_ID_NULL))
}

/// `z_insert_chunk`: compresses a chunk, writes it, and puts an entry for it at the end of the index.
fn z_insert_chunk(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    first: ptr_t,
    data: &[u8],
    (trx_id, undo_no): (trx_id_t, undo_no_t),
) -> DbResult<()> {
    use z_index_entry::*;
    let stream = compress_to_vec_zlib(data, page_zip_level.load(Relaxed) as u8);
    let (page_no, frag_id) = z_insert_strm(mtr, index, first, trx_id, &stream)?;
    let e = alloc_index_entry(mtr, index, first)?;
    set_trx_id(mtr, e.at(OFFSET_TRXID), trx_id);
    set_trx_id(mtr, e.at(OFFSET_TRXID_MODIFIER), trx_id);
    mtr.write_4(e.at(OFFSET_TRX_UNDO_NO), undo_no as u32);
    mtr.write_4(e.at(OFFSET_TRX_UNDO_NO_MODIFIER), undo_no as u32);
    mtr.write_4(e.at(OFFSET_PAGE_NO), page_no);
    mtr.write_2(e.at(OFFSET_Z_FRAG_ID), frag_id);
    mtr.write_4(e.at(OFFSET_DATA_LEN), data.len() as u32);
    mtr.write_4(e.at(OFFSET_ZDATA_LEN), stream.len() as u32);
    mtr.write_4(e.at(OFFSET_LOB_VERSION), 1);
    flst_add_last(mtr, first.at(z_first_page::OFFSET_INDEX_LIST), e)
}

/// `z_insert`: writes one value and sets the reference in the record.
pub(crate) fn z_insert(ctx: &mut LobContext<'_>, field: &big_rec_field_t, undo: (trx_id_t, undo_no_t)) -> DbResult<()> {
    let index = ctx.index;
    let mut first = z_first_page_alloc(ctx.mtr, index)?;
    let first_no = ctx.mtr.id(first.b).page_no;
    ctx.mtr.write_4(first.at(z_first_page::OFFSET_LOB_VERSION), 1);
    set_trx_id(ctx.mtr, first.at(z_first_page::OFFSET_LAST_TRX_ID), undo.0);
    for (i, chunk) in field.data.chunks(Z_CHUNK_SIZE).enumerate() {
        z_insert_chunk(ctx.mtr, index, first, chunk, undo)?;
        if (i + 1) % COMMIT_FREQ == 0 {
            ctx.check_redolog()?;
            first.b = ctx.mtr.page_get(page_id_t::new(index.space, first_no), RW_X_LATCH)?;
        }
    }
    ctx.ref_change(field.field_no, |r| {
        (r.space_id, r.page_no, r.version) = (index.space, first_no, 1);
        (r.length, r.flags) = (field.data.len() as u32, 0);
    });
    Ok(())
}

/// `z_frag_page_t::dealloc_with_entry`: frees a page that has no fragments any more.
fn dealloc_with_entry(mtr: &mut mtr_t, index: &dict_index_t, first: ptr_t, page: FragPage) -> DbResult<()> {
    let e = page.entry(mtr)?;
    flst_remove(mtr, first.at(z_first_page::OFFSET_FRAG_LIST), e)?;
    init_frag_entry(mtr, e);
    flst_add_first(mtr, first.at(z_first_page::OFFSET_FREE_FRAG_LIST), e)?;
    let top = mtr.read_4(first.at(FIL_PAGE_PREV));
    if top != 0 {
        let (next, prev) = (
            mtr.read_4(page.page.at(FIL_PAGE_NEXT)),
            mtr.read_4(page.page.at(FIL_PAGE_PREV)),
        );
        if top == mtr.id(page.page.b).page_no {
            mtr.write_4(first.at(FIL_PAGE_PREV), next);
        }
        for (page_no, link, to) in [(next, FIL_PAGE_PREV, prev), (prev, FIL_PAGE_NEXT, next)] {
            if page_no != FIL_NULL {
                let b = mtr.page_get(page_id_t::new(index.space, page_no), RW_X_LATCH)?;
                mtr.write_4(ptr_t::new(b, link), to);
            }
        }
    }
    btr_page_free_low(mtr, index, page.page.b, 0)
}

/// `z_index_entry_t::purge`: frees what the entry refers to, and empties it.
pub(crate) fn z_index_entry_purge(mtr: &mut mtr_t, index: &dict_index_t, first: ptr_t, e: ptr_t) -> DbResult<()> {
    use z_index_entry::*;
    let mut page_no = mtr.read_4(e.at(OFFSET_PAGE_NO));
    while page_no != FIL_NULL {
        let b = mtr.page_get(page_id_t::new(index.space, page_no), RW_X_LATCH)?;
        page_no = mtr.read_4(ptr_t::new(b, FIL_PAGE_NEXT));
        match fil_page_get_type(mtr.page(b)) {
            FIL_PAGE_TYPE_ZLOB_FIRST => {
                mtr.write_4(first.at(z_first_page::OFFSET_DATA_LEN), 0);
                set_trx_id(mtr, first.at(z_first_page::OFFSET_TRX_ID), 0);
                mtr.write_4(first.at(FIL_PAGE_NEXT), FIL_NULL);
            }
            FIL_PAGE_TYPE_ZLOB_DATA => btr_page_free_low(mtr, index, b, 0)?,
            FIL_PAGE_TYPE_ZLOB_FRAG => {
                let page = FragPage::new(mtr, b);
                let id = mtr.read_2(e.at(OFFSET_Z_FRAG_ID));
                let is_empty = page.dealloc_fragment(mtr, id);
                let entry = page.entry(mtr)?;
                page.update_entry(mtr, entry);
                if is_empty {
                    dealloc_with_entry(mtr, index, first, page)?;
                }
                break;
            }
            _ => return Err(dberr_t::DB_CORRUPTION),
        }
    }
    z_index_entry_init(mtr, e);
    Ok(())
}

/// `z_index_entry_t::free_data_pages`: those that it has alone
pub(crate) fn z_free_data_pages(mtr: &mut mtr_t, index: &dict_index_t, e: ptr_t) -> DbResult<()> {
    let at = e.at(z_index_entry::OFFSET_PAGE_NO);
    let mut page_no = mtr.read_4(at);
    while page_no != FIL_NULL {
        let b = mtr.page_get(page_id_t::new(index.space, page_no), RW_X_LATCH)?;
        page_no = mtr.read_4(ptr_t::new(b, FIL_PAGE_NEXT));
        match fil_page_get_type(mtr.page(b)) {
            FIL_PAGE_TYPE_ZLOB_DATA => {
                btr_page_free_low(mtr, index, b, 0)?;
                mtr.write_4(at, FIL_NULL);
            }
            FIL_PAGE_TYPE_ZLOB_FRAG => break,
            _ => {}
        }
    }
    Ok(())
}

/// Frees the first page of the list that begins at `link`. False if there is none.
pub(crate) fn free_linked_page(mtr: &mut mtr_t, index: &dict_index_t, link: ptr_t) -> DbResult<bool> {
    let page_no = mtr.read_4(link);
    if page_no == FIL_NULL || page_no == 0 {
        return Ok(false);
    }
    let b = mtr.page_get(page_id_t::new(index.space, page_no), RW_X_LATCH)?;
    let next = mtr.read_4(ptr_t::new(b, FIL_PAGE_NEXT));
    mtr.write_4(link, next);
    btr_page_free_low(mtr, index, b, 0)?;
    Ok(true)
}

/// `z_first_page_t::free_all_frag_pages_old`: of a value from before 8.0.17, whose pages of fragments are in no list. Frees one of
/// them, false if there is none.
pub(crate) fn free_frag_page_old(mtr: &mut mtr_t, index: &dict_index_t, first: ptr_t) -> DbResult<bool> {
    let lists = [z_first_page::OFFSET_FRAG_LIST, z_first_page::OFFSET_FREE_FRAG_LIST].map(|o| first.at(o));
    for list in lists {
        while let Some(e) = take_first(mtr, list)? {
            let page_no = mtr.read_4(e.at(z_frag_entry::OFFSET_PAGE_NO));
            if page_no == FIL_NULL {
                continue;
            }
            // Two entries can have the same page.
            for list in lists {
                let mut addr = flst_get_first(mtr.page(list.b), list.o);
                while !addr.is_null() {
                    let other = mtr.fut_get_ptr(index.space, addr, RW_X_LATCH)?;
                    if mtr.read_4(other.at(z_frag_entry::OFFSET_PAGE_NO)) == page_no {
                        mtr.write_4(other.at(z_frag_entry::OFFSET_PAGE_NO), FIL_NULL);
                    }
                    addr = flst_get_next_addr(mtr.page(other.b), other.o);
                }
            }
            let b = mtr.page_get(page_id_t::new(index.space, page_no), RW_X_LATCH)?;
            btr_page_free_low(mtr, index, b, 0)?;
            return Ok(true);
        }
    }
    Ok(false)
}
