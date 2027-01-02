// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/buf/buf0flu.cc, storage/innobase/include/buf0flu.h,
// storage/innobase/include/buf0flu.ic.
//! Writing changed pages. The flush list has them by the log position of their first change, the newest first: what lies
//! before the last one's is no longer needed to recover.
//!
//! A page is written by the thread that chose it, under SX, so that others go on reading it. It is written from a copy
//! that gets the LSN and the checksum; the frame keeps the old ones.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::time::Duration;

use crate::buf0buf::*;
use crate::buf0checksum::*;
use crate::buf0dblwr::*;
use crate::buf0lru::*;
use crate::db0err::*;
use crate::fil0fil::*;
use crate::fil0types::fil_page_index_page_check;
use crate::fsp0types::*;
use crate::sync0debug::*;
use crate::sync0rw::*;
use crate::univ::*;

/// `innodb_lru_scan_depth`
const SRV_LRU_SCAN_DEPTH: usize = 1024;
/// `innodb_max_dirty_pages_pct` and its low water mark
const MAX_DIRTY_PAGES_PCT: usize = 90;
const MAX_DIRTY_PAGES_PCT_LWM: usize = 10;
/// `innodb_io_capacity`
const SRV_IO_CAPACITY: usize = 10000;

#[derive(Default)]
pub(crate) struct flush_list_t {
    list: List,
}

const fn links(b: &buf_block_t) -> &[std::sync::atomic::AtomicU32; 2] {
    &b.flush
}

impl flush_list_t {
    pub fn len(&self) -> usize {
        self.list.len
    }
}

impl buf_pool_t {
    pub(crate) fn note_modification(&self, block: &buf_block_t, start_lsn: lsn_t, end_lsn: lsn_t) {
        if end_lsn != 0 {
            block.newest_modification.store(end_lsn, Relaxed);
        }
        if block.is_dirty() {
            return;
        }
        let mut fl = self.flush_list.enter();
        // buf_flush_borrow_lsn: a page without redo must not hold back a checkpoint more than the others do.
        let lsn = if start_lsn != 0 {
            start_lsn
        } else {
            let last = fl.list.last;
            if last == 0 {
                block.newest_modification.load(Relaxed).max(1)
            } else {
                self.block(last - 1).oldest_modification.load(Relaxed)
            }
        };
        block.oldest_modification.store(lsn, Release);
        // Nearly always the newest; the walk keeps the list sorted also for the borrowed positions.
        let (mut prev, mut next) = (0, fl.list.first);
        while next != 0 && self.block(next - 1).oldest_modification.load(Relaxed) > lsn {
            prev = next;
            next = links(self.block(next - 1))[0].load(Relaxed);
        }
        fl.list.insert_after(self, links, prev, block);
    }

    /// `buf_flush_remove`
    pub(crate) fn flush_list_remove(&self, block: &buf_block_t) {
        let mut fl = self.flush_list.enter();
        fl.list.remove(self, links, block);
        block.oldest_modification.store(0, Release);
    }

    /// Gives up the changes of a block that no writer has claimed: asked under the mutex under which they claim one.
    pub(crate) fn flush_list_discard(&self, block: &buf_block_t) -> bool {
        let mut fl = self.flush_list.enter();
        let unused = block.buf_fix_count.load(Acquire) == 0 && block.io_fix.load(Acquire) == BUF_IO_NONE;
        if unused && block.is_dirty() {
            fl.list.remove(self, links, block);
            block.oldest_modification.store(0, Release);
        }
        unused
    }

    /// `buf_pool_get_oldest_modification`: where the log is needed from, `None` if every page is written
    pub fn oldest_modification(&self) -> Option<lsn_t> {
        let fl = self.flush_list.enter();
        let last = fl.list.last.checked_sub(1)?;
        Some(self.block(last).oldest_modification.load(Relaxed))
    }

    pub fn n_dirty(&self) -> usize {
        self.flush_list.enter().len()
    }

    /// `buf_flush_ready_for_flush`, and claims the block: `io_fix` keeps other writers off, the fix keeps it here.
    /// Under the mutex of the flush list, where a dirty block cannot become clean.
    fn claim(&self, b: &buf_block_t) -> bool {
        let ok = b.is_dirty()
            && b.io_fix
                .compare_exchange(BUF_IO_NONE, BUF_IO_WRITE, AcqRel, Relaxed)
                .is_ok();
        if ok {
            b.buf_fix_count.fetch_add(1, AcqRel);
        }
        ok
    }

    /// `buf_do_flush_list_batch`: writes up to `min_n` pages first changed before `lsn_limit`, the oldest first. Returns
    /// how many were written: pages that somebody is changing right now are passed over.
    pub fn flush_lists(&'static self, min_n: usize, lsn_limit: lsn_t) -> usize {
        let mut written = 0;
        let mut looked = 0;
        while looked < min_n {
            let mut batch = Vec::new();
            let want = (min_n - looked).min(DBLWR_N_PAGES);
            let fl = self.flush_list.enter();
            for b in fl.list.backwards(self, links) {
                if batch.len() == want || b.oldest_modification.load(Relaxed) >= lsn_limit {
                    break;
                }
                if self.claim(b) {
                    batch.push(b.no);
                }
            }
            drop(fl);
            let n = batch.len();
            let done = self.flush_batch(batch, buf_flush_t::BUF_FLUSH_LIST);
            written += done;
            looked += n;
            if n < want || done == 0 {
                break;
            }
        }
        written
    }

    /// `buf_do_LRU_batch`, `buf_flush_single_page_from_LRU`: writes up to `n` dirty pages among the `depth` least recently
    /// used, so that they can be evicted.
    pub(crate) fn flush_LRU(&'static self, n: usize, depth: usize) -> usize {
        let mut batch = Vec::new();
        let LRU = self.LRU.enter();
        let fl = self.flush_list.enter();
        for b in LRU.backwards(self).take(depth) {
            if batch.len() == n {
                break;
            }
            if b.buf_fix_count.load(Relaxed) == 0 && self.claim(b) {
                batch.push(b.no);
            }
        }
        drop(fl);
        drop(LRU);
        let typ = if n == 1 {
            buf_flush_t::BUF_FLUSH_SINGLE_PAGE
        } else {
            buf_flush_t::BUF_FLUSH_LRU
        };
        self.flush_batch(batch, typ)
    }

    /// Writes claimed blocks: log, doublewrite file, tablespaces. `buf_flush_write_block_low`, `dblwr::write`
    fn flush_batch(&'static self, batch: Vec<u32>, typ: buf_flush_t) -> usize {
        let mut pages = Vec::with_capacity(batch.len());
        for no in batch {
            let b = self.block(no);
            // Never wait for a latch with others in hand.
            match self.latch_nowait(b, RW_SX_LATCH) {
                Some(g) if b.is_dirty() => pages.push((g, b)),
                Some(g) => {
                    b.io_fix.store(BUF_IO_NONE, Release);
                    drop(g);
                }
                None => {
                    b.io_fix.store(BUF_IO_NONE, Release);
                    b.buf_fix_count.fetch_sub(1, AcqRel);
                }
            }
        }
        let n = pages.len();
        while !pages.is_empty() {
            let rest = pages.split_off(pages.len().min(typ.segment_pages()));
            self.flush_segment(pages, typ);
            pages = rest;
        }
        n
    }

    fn flush_segment(&'static self, pages: Vec<(buf_page_guard, &'static buf_block_t)>, typ: buf_flush_t) {
        let page_size = srv_page_size();
        let newest = |b: &buf_block_t| b.newest_modification.load(Relaxed);
        let redo = pages.iter().filter(|p| !fsp_is_system_temporary(p.1.id().space));
        (self.log_write_up_to)(redo.map(|p| newest(p.1)).max().unwrap_or(0));
        let mut seg = self.dblwr.get_segment(typ);
        // Temporary pages mean nothing after a crash: they come last and are left out of the doublewrite file.
        let is_temp = |b: &buf_block_t| fil_space_get(b.id().space).is_none_or(|s| s.is_temporary());
        let (mut order, temp): (Vec<_>, Vec<_>) = pages.iter().partition(|p| !is_temp(p.1));
        let n_dblwr = order.len();
        order.extend(temp);
        for ((g, b), copy) in order.iter().zip(seg.buf.chunks_exact_mut(page_size)) {
            if let Some(zip) = g.zip() {
                let (frame, zip) = (g.data(), zip.lock());
                let data = &mut copy[..zip.size()];
                // What is not an index page is not compressed: only the front of it is used.
                let is_index = fil_page_index_page_check(frame);
                data.copy_from_slice(if is_index { &zip.data } else { &frame[..zip.size()] });
                buf_flush_init_zip_for_writing(data, newest(b));
                copy[zip.size()..].fill(0);
                continue;
            }
            copy.copy_from_slice(g.data());
            let skip = fsp_is_system_temporary(b.id().space);
            buf_flush_init_for_writing(copy, newest(b), srv_checksum_algorithm_t::CRC32, skip);
        }
        self.dblwr.write_pages(&seg, n_dblwr * page_size);
        let mut spaces: Vec<space_id_t> = Vec::new();
        for ((g, b), copy) in order.iter().zip(seg.buf.chunks_exact(page_size)) {
            let size = g.zip().map_or(page_size, |zip| zip.lock().size());
            match fil_io_write(b.id(), &copy[..size]) {
                Ok(()) => spaces.push(b.id().space),
                // The tablespace was dropped meanwhile.
                Err(dberr_t::DB_TABLESPACE_DELETED) => (),
                Err(e) => ib_fatal(&format!("cannot write {}: {e}", b.id())),
            }
        }
        self.stat.n_pages_written.fetch_add(pages.len() as u64, Relaxed);
        for (g, b) in pages {
            // buf_flush_write_complete
            self.flush_list_remove(b);
            b.io_fix.store(BUF_IO_NONE, Release);
            drop(g);
        }
        // The copies may be overwritten only when the pages themselves are on the disk.
        spaces.sort_unstable();
        spaces.dedup();
        if n_dblwr > 0 {
            spaces.into_iter().for_each(fil_flush);
        }
        self.dblwr.put_segment(seg);
    }

    /// `buf_flush_sync_all_buf_pools`: until no page is dirty that was changed before `lsn_limit`. The caller has no latch.
    pub fn flush_sync(&'static self, lsn_limit: lsn_t) {
        sync_check_none();
        while self.oldest_modification().is_some_and(|l| l < lsn_limit) {
            if self.flush_lists(usize::MAX, lsn_limit) == 0 {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        fil_flush_file_spaces();
    }
}

struct page_cleaner_t {
    stop: AtomicBool,
    /// Pages changed before this are wanted on the disk at once.
    sync_lsn: AtomicU64,
}

/// The thread that writes dirty pages in the background and keeps some blocks free
pub struct buf_flush_page_cleaner {
    shared: Arc<page_cleaner_t>,
    thread: Option<std::thread::JoinHandle<()>>,
    pool: &'static buf_pool_t,
}

impl buf_flush_page_cleaner {
    /// `buf_flush_page_cleaner_init`
    pub fn start(pool: &'static buf_pool_t) -> std::io::Result<Self> {
        let shared = Arc::new(page_cleaner_t {
            stop: AtomicBool::new(false),
            sync_lsn: AtomicU64::new(0),
        });
        let s = shared.clone();
        let thread = std::thread::Builder::new()
            .name("ib_pg_flush_co".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let class = "thread/innodb/page_flush_coordinator_thread";
                ib_thread(|| psi::run_thread(class, || page_cleaner_coordinator(pool, &s)))
            })?;
        Ok(buf_flush_page_cleaner {
            shared,
            thread: Some(thread),
            pool,
        })
    }

    /// Asks for the pages changed before `lsn` to be written soon: for a checkpoint.
    pub fn request_sync(&self, lsn: lsn_t) {
        self.shared.sync_lsn.fetch_max(lsn, AcqRel);
        self.pool.flush_event.set();
    }

    /// Stops the thread; dirty pages stay dirty.
    pub fn stop(mut self) {
        self.join();
    }

    fn join(&mut self) {
        self.shared.stop.store(true, Release);
        self.pool.flush_event.set();
        if let Some(t) = self.thread.take()
            && t.join().is_err()
            && !std::thread::panicking()
        {
            panic!("the page cleaner died");
        }
    }
}

impl Drop for buf_flush_page_cleaner {
    fn drop(&mut self) {
        self.join();
    }
}

fn page_cleaner_coordinator(pool: &'static buf_pool_t, s: &page_cleaner_t) {
    let mut last_gets = 0;
    while !s.stop.load(Acquire) {
        pool.flush_event.wait_for(Duration::from_secs(1));
        let depth = SRV_LRU_SCAN_DEPTH.min(pool.curr_size() as usize / 4);
        let short = depth.saturating_sub(pool.n_free());
        if short > 0 {
            let short = short - pool.LRU_scan_and_free(depth, short);
            if short > 0 && pool.flush_LRU(short.min(DBLWR_N_PAGES), depth) > 0 {
                pool.LRU_scan_and_free(depth, short);
            }
        }
        let sync = s.sync_lsn.load(Acquire);
        if pool.oldest_modification().is_some_and(|l| l < sync) {
            if pool.flush_lists(usize::MAX, sync) > 0 {
                pool.flush_event.set();
            }
            continue;
        }
        // An idle server writes everything out; a busy one the more, the more is dirty: Adaptive_flush.
        let gets = pool.stat.n_page_gets.load(Relaxed);
        let idle = std::mem::replace(&mut last_gets, gets) == gets;
        let dirty_pct = pool.n_dirty() * 100 / pool.curr_size() as usize;
        let io_pct = match dirty_pct {
            _ if idle => 100,
            MAX_DIRTY_PAGES_PCT.. => 100,
            MAX_DIRTY_PAGES_PCT_LWM.. => dirty_pct * 100 / (MAX_DIRTY_PAGES_PCT + 1),
            _ => 0,
        };
        if io_pct > 0 {
            pool.flush_lists(SRV_IO_CAPACITY * io_pct / 100, lsn_t::MAX);
        }
    }
}
