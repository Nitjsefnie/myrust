// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/buf/buf0lru.cc, storage/innobase/include/buf0lru.h.
//! Which page has to go when a frame is needed. A page comes in at the head of the old part of the list, 3/8 from its
//! end, and gets to the front only if it is used again after a while: a scan of a large table does not push out the
//! rest.

use std::sync::atomic::Ordering::*;
use std::time::Duration;

use crate::buf0buf::*;
use crate::univ::*;

pub const BUF_LRU_OLD_MIN_LEN: usize = 8 * 1024 / 16;
pub const BUF_LRU_OLD_RATIO_DIV: usize = 1024;
/// `innodb_old_blocks_pct` 37
const LRU_OLD_RATIO: usize = 37 * BUF_LRU_OLD_RATIO_DIV / 100;
const BUF_LRU_OLD_TOLERANCE: usize = 20;
const BUF_LRU_NON_OLD_MIN_LEN: usize = 5;
const BUF_LRU_SEARCH_SCAN_THRESHOLD: usize = 100;
/// `innodb_old_blocks_time`, milliseconds
const BUF_LRU_OLD_THRESHOLD_MS: u32 = 1000;

/// A list through two links of each block
#[derive(Default)]
pub(crate) struct List {
    pub first: u32,
    pub last: u32,
    pub len: usize,
}

const NEXT: usize = 0;
const PREV: usize = 1;

/// The links of a block for one of the lists
type Links = fn(&buf_block_t) -> &[std::sync::atomic::AtomicU32; 2];

impl List {
    /// Inserts `block` after block `prev` (0: as the first).
    pub fn insert_after(&mut self, pool: &buf_pool_t, links: Links, prev: u32, block: &buf_block_t) {
        let no = block.no + 1;
        let next = if prev == 0 {
            std::mem::replace(&mut self.first, no)
        } else {
            links(pool.block(prev - 1))[NEXT].swap(no, Relaxed)
        };
        let l = links(block);
        l[NEXT].store(next, Relaxed);
        l[PREV].store(prev, Relaxed);
        if next == 0 {
            self.last = no;
        } else {
            links(pool.block(next - 1))[PREV].store(no, Relaxed);
        }
        self.len += 1;
    }

    pub fn remove(&mut self, pool: &buf_pool_t, links: Links, block: &buf_block_t) {
        let l = links(block);
        let (next, prev) = (l[NEXT].swap(0, Relaxed), l[PREV].swap(0, Relaxed));
        if prev == 0 {
            self.first = next;
        } else {
            links(pool.block(prev - 1))[NEXT].store(next, Relaxed);
        }
        if next == 0 {
            self.last = prev;
        } else {
            links(pool.block(next - 1))[PREV].store(prev, Relaxed);
        }
        self.len -= 1;
    }

    /// The blocks from the last to the first
    pub fn backwards<'a>(&self, pool: &'a buf_pool_t, links: Links) -> impl Iterator<Item = &'a buf_block_t> {
        let mut no = self.last;
        std::iter::from_fn(move || {
            let b = pool.block(no.checked_sub(1)?);
            no = links(b)[PREV].load(Relaxed);
            Some(b)
        })
    }
}

#[derive(Default)]
pub(crate) struct LRU_t {
    list: List,
    /// First block of the old part; 0 while the list is too short to have one
    old: u32,
    old_len: usize,
}

const fn links(b: &buf_block_t) -> &[std::sync::atomic::AtomicU32; 2] {
    &b.LRU
}

impl LRU_t {
    pub fn len(&self) -> usize {
        self.list.len
    }

    pub fn backwards<'a>(&self, pool: &'a buf_pool_t) -> impl Iterator<Item = &'a buf_block_t> {
        self.list.backwards(pool, links)
    }

    /// `buf_LRU_old_adjust_len`
    fn old_adjust_len(&mut self, pool: &buf_pool_t) {
        let want = (self.list.len * LRU_OLD_RATIO / BUF_LRU_OLD_RATIO_DIV)
            .min(self.list.len - (BUF_LRU_OLD_TOLERANCE + BUF_LRU_NON_OLD_MIN_LEN));
        while self.old_len + BUF_LRU_OLD_TOLERANCE < want {
            self.old = links(pool.block(self.old - 1))[PREV].load(Relaxed);
            self.old_len += 1;
            pool.block(self.old - 1).old.store(true, Relaxed);
        }
        while self.old_len > want + BUF_LRU_OLD_TOLERANCE {
            let b = pool.block(self.old - 1);
            b.old.store(false, Relaxed);
            self.old = links(b)[NEXT].load(Relaxed);
            self.old_len -= 1;
        }
    }

    fn check_old(&mut self, pool: &buf_pool_t) {
        if self.list.len > BUF_LRU_OLD_MIN_LEN {
            self.old_adjust_len(pool);
        } else if self.list.len == BUF_LRU_OLD_MIN_LEN {
            // buf_LRU_old_init
            self.list
                .backwards(pool, links)
                .for_each(|b| b.old.store(true, Relaxed));
            self.old = self.list.first;
            self.old_len = self.list.len;
            self.old_adjust_len(pool);
        }
    }
}

impl buf_pool_t {
    pub(crate) fn LRU_add_block(&self, LRU: &mut LRU_t, block: &buf_block_t, old: bool) {
        let old = old && LRU.old != 0;
        if old {
            let after = LRU.old;
            LRU.list.insert_after(self, links, after, block);
            LRU.old_len += 1;
        } else {
            LRU.list.insert_after(self, links, 0, block);
            let clock = self.freed_page_clock.load(Relaxed);
            block.freed_page_clock.store(clock, Relaxed);
        }
        block.old.store(old, Relaxed);
        LRU.check_old(self);
    }

    pub(crate) fn LRU_remove_block(&self, LRU: &mut LRU_t, block: &buf_block_t) {
        if LRU.old == block.no + 1 {
            // As in buf_LRU_adjust_hp(): the block before it takes its place.
            LRU.old = links(block)[PREV].load(Relaxed);
            LRU.old_len += 1;
            let before = self.block(LRU.old - 1);
            before.old.store(true, Relaxed);
        }
        let old = block.old.swap(false, Relaxed);
        LRU.list.remove(self, links, block);
        if LRU.old == 0 {
            return;
        }
        if old {
            LRU.old_len -= 1;
        }
        if LRU.list.len < BUF_LRU_OLD_MIN_LEN {
            LRU.list
                .backwards(self, links)
                .for_each(|b| b.old.store(false, Relaxed));
            (LRU.old, LRU.old_len) = (0, 0);
        } else {
            LRU.old_adjust_len(self);
        }
    }

    /// `buf_page_make_young_if_needed`
    #[inline]
    pub(crate) fn make_young_if_needed(&self, block: &buf_block_t) {
        let clock = self.freed_page_clock.load(Relaxed);
        if clock == 0 {
            return;
        }
        let too_old = if block.old.load(Relaxed) {
            let t = block.access_time.load(Relaxed);
            let r = t != 0 && self.now().wrapping_sub(t) >= BUF_LRU_OLD_THRESHOLD_MS;
            if !r {
                self.stat.n_pages_not_made_young.fetch_add(1, Relaxed);
            }
            r
        } else {
            // buf_page_peek_if_young: still in the first quarter of the young part
            let quarter =
                self.curr_size() as usize * (BUF_LRU_OLD_RATIO_DIV - LRU_OLD_RATIO) / (BUF_LRU_OLD_RATIO_DIV * 4);
            clock.wrapping_sub(block.freed_page_clock.load(Relaxed)) as usize >= quarter
        };
        if too_old {
            let mut LRU = self.LRU.enter();
            self.LRU_remove_block(&mut LRU, block);
            self.LRU_add_block(&mut LRU, block, false);
            self.stat.n_pages_made_young.fetch_add(1, Relaxed);
        }
    }

    /// `buf_LRU_free_page`
    fn LRU_free_page(&self, LRU: &mut LRU_t, block: &buf_block_t, discard: bool) -> bool {
        if !self.hash_evict(block, discard) {
            return false;
        }
        self.LRU_remove_block(LRU, block);
        self.freed_page_clock.fetch_add(1, Relaxed);
        self.block_free(block);
        true
    }

    /// `buf_LRU_scan_and_free_block`: frees up to `n` clean pages among the `depth` least recently used; returns how many.
    pub(crate) fn LRU_scan_and_free(&self, depth: usize, n: usize) -> usize {
        let mut LRU = self.LRU.enter();
        let mut freed = 0;
        let mut no = LRU.list.last;
        for _ in 0..depth {
            if no == 0 || freed == n {
                break;
            }
            let b = self.block(no - 1);
            no = links(b)[PREV].load(Relaxed);
            freed += (!b.is_dirty() && self.LRU_free_page(&mut LRU, b, false)) as usize;
        }
        freed
    }

    /// `buf_LRU_get_free_block`. Waits for as long as it takes: every page may be in use or dirty for a while.
    pub(crate) fn get_free_block(&'static self) -> &'static buf_block_t {
        let mut n_iterations = 0;
        loop {
            if let Some(b) = self.get_free_only() {
                return b;
            }
            let depth = if n_iterations == 0 {
                BUF_LRU_SEARCH_SCAN_THRESHOLD
            } else {
                usize::MAX
            };
            if self.LRU_scan_and_free(depth, 1) > 0 {
                continue;
            }
            self.flush_event.set();
            if n_iterations > 1 {
                std::thread::sleep(Duration::from_millis(10));
            }
            self.flush_LRU(1, usize::MAX);
            n_iterations += 1;
        }
    }

    /// `buf_LRU_flush_or_remove_pages` with `BUF_REMOVE_ALL_NO_WRITE`: the pages of a tablespace that is dropped.
    /// Nobody opens the tablespace any more, but the page cleaner may be writing some.
    pub fn LRU_remove_pages(&self, space: space_id_t) {
        self.remove_pages(|b| b.id().space == space);
    }

    pub(crate) fn evict_all(&self) {
        assert_eq!(self.flush_list.enter().len(), 0, "dirty pages at shutdown");
        self.remove_pages(|_| true);
    }

    fn remove_pages(&self, which: impl Fn(&buf_block_t) -> bool) {
        loop {
            let mut LRU = self.LRU.enter();
            let mut no = LRU.list.last;
            let mut left = false;
            while no != 0 {
                let b = self.block(no - 1);
                no = links(b)[PREV].load(Relaxed);
                if which(b) {
                    left |= !self.LRU_free_page(&mut LRU, b, true);
                }
            }
            drop(LRU);
            if !left {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// `buf_LRU_validate`: list, old part and flags agree. Returns the number of pages.
    pub fn LRU_validate(&self) -> usize {
        let LRU = self.LRU.enter();
        let (mut n, mut old_len, mut in_old) = (0, 0, LRU.old != 0);
        for b in LRU.backwards(self) {
            n += 1;
            assert_eq!(b.old.load(Relaxed), in_old, "old flag of {}", b.id());
            old_len += in_old as usize;
            in_old &= LRU.old != b.no + 1;
        }
        assert_eq!((n, old_len), (LRU.len(), LRU.old_len));
        n
    }
}
