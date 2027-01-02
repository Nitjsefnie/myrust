// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/buf/buf0buf.cc, storage/innobase/include/buf0buf.h,
// storage/innobase/include/buf0buf.ic, storage/innobase/buf/buf0rea.cc.
//! The buffer pool: pages of tablespaces in memory. A page is found through the page hash and held by a
//! [`buf_page_guard`], which keeps it in the pool and latched and hands out its bytes.
//!
//! Frames and their descriptors lie in address space that the system fills only as it is written to, so a large pool
//! with little data in it is small.
//!
//! `unsafe` here: the bytes of a frame may be read by who has S, SX or X on its block and written by who has X, which
//! the guard checks. A thread that has X or SX on a block gets no second guard of it, since a latch is recursive but a
//! `&mut` is not. A block without a guard (free, or being read into) is touched only by the thread that took it out of
//! the free list. Descriptors are written once, before `n_init` counts them, and stay for as long as the pool.

#![allow(unsafe_code)]

use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering::*};
use std::time::Instant;

use crate::buf0checksum::*;
use crate::buf0dblwr::*;
use crate::buf0flu::*;
use crate::buf0lru::*;
use crate::db0err::*;
use crate::fil0fil::*;
use crate::fil0types::*;
use crate::mach0data::*;
use crate::page0zip::*;
use crate::srv0srv::*;
use crate::sync0debug::*;
use crate::sync0rw::*;
use crate::sync0sync::*;
use crate::sync0types::*;
use crate::univ::*;
use crate::ut0mem::*;

/// Latches of the page hash, each for its share of the buckets
const MAX_PAGE_HASH_LOCKS: usize = 16;

const BUF_BLOCK_NOT_USED: u8 = 0;
const BUF_BLOCK_FILE_PAGE: u8 = 1;
/// The page could not be read: the block goes back to the free list when the last who waited for it has gone.
const BUF_BLOCK_REMOVE_HASH: u8 = 2;

pub const BUF_IO_NONE: u8 = 0;
pub const BUF_IO_READ: u8 = 1;
pub const BUF_IO_WRITE: u8 = 2;

/// Descriptor of a frame. Links are numbers of blocks plus one, 0 for none.
pub struct buf_block_t {
    pub(crate) lock: rw_lock_t,
    pub(crate) no: u32,
    state: AtomicU8,
    pub(crate) io_fix: AtomicU8,
    /// In the old part of the LRU list
    pub(crate) old: AtomicBool,
    /// Guards of the block, latched or not
    pub(crate) buf_fix_count: AtomicU32,
    id: AtomicU64,
    /// Goes up when records move or the page leaves the frame: what was remembered of a position is then void.
    modify_clock: AtomicU64,
    /// End of the last mini-transaction that changed the page
    pub(crate) newest_modification: AtomicU64,
    /// Start of the first one since the page was last written; 0 if it is clean
    pub(crate) oldest_modification: AtomicU64,
    /// Milliseconds since the pool began, plus 1; 0 if not yet accessed
    pub(crate) access_time: AtomicU32,
    pub(crate) freed_page_clock: AtomicU32,
    hash: AtomicU32,
    /// The compressed page, if the tablespace has such pages; `has_zip` says it without the mutex.
    zip: parking_lot::Mutex<Option<zip_ref>>,
    has_zip: AtomicBool,
    /// Next and previous in the LRU list, guarded by its mutex
    pub(crate) LRU: [AtomicU32; 2],
    /// Next and previous in the flush list, guarded by its mutex
    pub(crate) flush: [AtomicU32; 2],
}

fn pack(id: page_id_t) -> u64 {
    (id.space as u64) << 32 | id.page_no as u64
}

impl buf_block_t {
    fn new(no: u32) -> Self {
        let zero = || AtomicU32::new(0);
        buf_block_t {
            lock: rw_lock_t::new(SYNC_LEVEL_VARYING),
            no,
            state: AtomicU8::new(BUF_BLOCK_NOT_USED),
            io_fix: AtomicU8::new(BUF_IO_NONE),
            old: AtomicBool::new(false),
            buf_fix_count: zero(),
            id: AtomicU64::new(0),
            modify_clock: AtomicU64::new(0),
            newest_modification: AtomicU64::new(0),
            oldest_modification: AtomicU64::new(0),
            access_time: zero(),
            freed_page_clock: zero(),
            hash: zero(),
            zip: parking_lot::Mutex::new(None),
            has_zip: AtomicBool::new(false),
            LRU: [zero(), zero()],
            flush: [zero(), zero()],
        }
    }

    #[inline]
    pub fn id(&self) -> page_id_t {
        let v = self.id.load(Relaxed);
        page_id_t::new((v >> 32) as u32, v as u32)
    }

    pub fn is_dirty(&self) -> bool {
        self.oldest_modification.load(Acquire) != 0
    }
}

/// Block and modify clock: `buf::Block_hint`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct buf_hint_t {
    block: u32,
    modify_clock: u64,
}

/// What to do when the page is not in the pool: `Page_fetch`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page_fetch {
    NORMAL,
    /// As NORMAL, but the page is not made young
    SCAN,
    IF_IN_POOL,
    /// As IF_IN_POOL, and not made young
    PEEK_IF_IN_POOL,
}

#[derive(Default)]
pub struct buf_pool_stat_t {
    pub n_page_gets: AtomicU64,
    pub n_pages_read: AtomicU64,
    pub n_pages_written: AtomicU64,
    pub n_pages_created: AtomicU64,
    pub n_pages_made_young: AtomicU64,
    pub n_pages_not_made_young: AtomicU64,
}

pub struct buf_pool_t {
    frames: os_mem_t,
    blocks: os_mem_t,
    /// Descriptors made so far; frames beyond have never been used
    n_init: AtomicU32,
    curr_size: u32,
    page_size: usize,
    page_hash: Box<[AtomicU32]>,
    page_hash_locks: [rw_lock_t; MAX_PAGE_HASH_LOCKS],
    /// Blocks that were used and are free again
    free_list: ib_mutex_t<Vec<u32>>,
    pub(crate) LRU: ib_mutex_t<LRU_t>,
    pub(crate) flush_list: ib_mutex_t<flush_list_t>,
    pub(crate) freed_page_clock: AtomicU32,
    start: Instant,
    pub stat: buf_pool_stat_t,
    pub(crate) dblwr: dblwr_t,
    pub(crate) flush_event: os_event_t,
    /// `log_write_up_to(lsn, true)`: a page is written only after the redo log that changed it.
    pub(crate) log_write_up_to: fn(lsn_t),
}

static buf_pool_global: Global<buf_pool_t> = Global::new();

#[inline]
pub fn buf_pool() -> &'static buf_pool_t {
    buf_pool_global.get()
}

/// `buf_pool_init`: `size` bytes of frames, of `srv_page_size()` each.
pub fn buf_pool_init(size: usize, dblwr: dblwr_t, log_write_up_to: fn(lsn_t)) -> DbResult<&'static buf_pool_t> {
    let page_size = srv_page_size();
    let n = (size / page_size).clamp(64, u32::MAX as usize / 4);
    let mem = |len| os_mem_t::new(len).ok_or(dberr_t::DB_OUT_OF_MEMORY);
    let buckets = (2 * n).next_power_of_two();
    Ok(buf_pool_global.set(buf_pool_t {
        frames: mem(n * page_size)?,
        blocks: mem(n * size_of::<buf_block_t>())?,
        n_init: AtomicU32::new(0),
        curr_size: n as u32,
        page_size,
        page_hash: (0..buckets).map(|_| AtomicU32::new(0)).collect(),
        page_hash_locks: [const { rw_lock_t::new(SYNC_BUF_PAGE_HASH) }; MAX_PAGE_HASH_LOCKS],
        free_list: ib_mutex_t::new(SYNC_BUF_FREE_LIST, Vec::new()),
        LRU: ib_mutex_t::new(SYNC_BUF_LRU_LIST, LRU_t::default()),
        flush_list: ib_mutex_t::new(SYNC_BUF_FLUSH_LIST, flush_list_t::default()),
        freed_page_clock: AtomicU32::new(0),
        start: Instant::now(),
        stat: Default::default(),
        dblwr,
        flush_event: os_event_t::new(),
        log_write_up_to,
    }))
}

/// `buf_pool_free_all`: gives the memory back. Every page must be clean and nobody have a guard.
pub fn buf_pool_free() {
    assert_eq!(buf_pool().n_dirty(), 0, "dirty pages at shutdown");
    buf_pool_discard();
}

/// The same with changes thrown away, as a crash does
pub fn buf_pool_discard() {
    let pool = buf_pool();
    buf_pool_global.clear();
    pool.evict_all();
    let free = pool.free_list.enter();
    assert_eq!(
        free.len(),
        pool.n_init.load(Acquire) as usize,
        "a page is still in use at shutdown"
    );
    // SAFETY: every block is on the free list, which is locked: no guard exists, and none can come.
    unsafe { pool.frames.release(0, pool.frames.len()) };
}

impl buf_pool_t {
    /// Pages the pool can hold
    pub fn curr_size(&self) -> u32 {
        self.curr_size
    }

    /// Descriptor number `no`, which exists
    #[inline]
    pub(crate) fn block(&self, no: u32) -> &buf_block_t {
        assert!(no < self.n_init.load(Acquire));
        // SAFETY: written before n_init counted it; never moved, dropped or written to but through its atomics.
        unsafe { &*self.blocks.as_ptr().cast::<buf_block_t>().add(no as usize) }
    }

    fn frame_ptr(&self, no: u32) -> *mut u8 {
        debug_assert!(no < self.curr_size);
        // SAFETY: inside the mapping, which has curr_size frames.
        unsafe { self.frames.as_ptr().add(no as usize * self.page_size) }
    }

    /// `buf_LRU_get_free_only`
    pub(crate) fn get_free_only(&self) -> Option<&buf_block_t> {
        let mut free = self.free_list.enter();
        if let Some(no) = free.pop() {
            return Some(self.block(no));
        }
        let no = self.n_init.load(Relaxed);
        if no == self.curr_size {
            return None;
        }
        // SAFETY: aligned (the mapping is, and the size is a multiple), inside, and not yet visible to anyone.
        unsafe {
            self.blocks
                .as_ptr()
                .cast::<buf_block_t>()
                .add(no as usize)
                .write(buf_block_t::new(no))
        };
        self.n_init.store(no + 1, Release);
        Some(self.block(no))
    }

    pub(crate) fn n_free(&self) -> usize {
        let free = self.free_list.enter();
        free.len() + (self.curr_size - self.n_init.load(Relaxed)) as usize
    }

    /// `buf_block_free`: `block` is in no list and nobody else knows of it.
    pub(crate) fn block_free(&self, block: &buf_block_t) {
        block.state.store(BUF_BLOCK_NOT_USED, Release);
        if block.has_zip.swap(false, Relaxed) {
            *block.zip.lock() = None;
        }
        self.free_list.enter().push(block.no);
    }

    /// `buf_page_hash_lock_get`
    fn hash_lock(&self, id: page_id_t) -> &rw_lock_t {
        &self.page_hash_locks[self.bucket(id) % MAX_PAGE_HASH_LOCKS]
    }

    #[inline]
    fn bucket(&self, id: page_id_t) -> usize {
        // Pages that follow each other get buckets, and latches, that do.
        id.hash() as usize & (self.page_hash.len() - 1)
    }

    /// `buf_page_hash_get_low`, under the latch
    fn hash_get(&self, id: page_id_t) -> Option<&buf_block_t> {
        let mut no = self.page_hash[self.bucket(id)].load(Relaxed);
        while no != 0 {
            let b = self.block(no - 1);
            if b.id.load(Relaxed) == pack(id) {
                return Some(b);
            }
            no = b.hash.load(Relaxed);
        }
        None
    }

    fn hash_insert(&self, id: page_id_t, block: &buf_block_t) {
        let head = &self.page_hash[self.bucket(id)];
        block.hash.store(head.load(Relaxed), Relaxed);
        head.store(block.no + 1, Relaxed);
    }

    fn hash_remove(&self, block: &buf_block_t) {
        let mut link = &self.page_hash[self.bucket(block.id())];
        while link.load(Relaxed) != block.no + 1 {
            link = &self.block(link.load(Relaxed) - 1).hash;
        }
        link.store(block.hash.load(Relaxed), Relaxed);
    }

    /// Takes a clean page that nobody uses out of the page hash, under the mutex of the LRU list. False if somebody
    /// does. With `discard` changes that were not written are given up: the tablespace is gone.
    pub(crate) fn hash_evict(&self, block: &buf_block_t, discard: bool) -> bool {
        let lock = self.hash_lock(block.id());
        lock.x_lock();
        let unused = || block.buf_fix_count.load(Acquire) == 0 && block.io_fix.load(Acquire) == BUF_IO_NONE;
        // Asked again once the page is known to be clean: a writer claims a dirty one without the latch of the hash.
        let mut ok = unused();
        let dirty = block.is_dirty();
        ok = ok && unused();
        if ok && dirty {
            ok = discard && self.flush_list_discard(block);
        }
        if ok {
            self.hash_remove(block);
            block.modify_clock.fetch_add(1, AcqRel);
        }
        lock.x_unlock();
        ok
    }

    pub(crate) fn now(&self) -> u32 {
        (self.start.elapsed().as_millis() as u32).max(1)
    }

    /// Finds the page and fixes its block.
    fn lookup(&self, id: page_id_t) -> Option<&buf_block_t> {
        let lock = self.hash_lock(id);
        lock.s_lock();
        let b = self.hash_get(id);
        if let Some(b) = b {
            b.buf_fix_count.fetch_add(1, AcqRel);
        }
        lock.s_unlock();
        b
    }

    /// Latches a block that is fixed. `None`, and the block is unfixed, if its page could not be read.
    fn latch(&'static self, block: &'static buf_block_t, latch: u32) -> Option<buf_page_guard> {
        assert!(
            !block.lock.own(RW_X_LATCH) && !block.lock.own(RW_SX_LATCH),
            "{} asked for by the thread that has it latched",
            block.id()
        );
        if latch != RW_NO_LATCH {
            block.lock.lock(latch);
        } else if block.io_fix.load(Acquire) == BUF_IO_READ {
            block.lock.s_lock();
            block.lock.s_unlock();
        }
        if block.state.load(Acquire) != BUF_BLOCK_FILE_PAGE {
            block.lock.unlock(latch);
            block.buf_fix_count.fetch_sub(1, AcqRel);
            return None;
        }
        Some(buf_page_guard {
            pool: self,
            block,
            latch,
            modified: false,
            has_level: false,
            not_send: PhantomData,
        })
    }

    /// `buf_page_get_gen`. `None` only if the page is not in the pool and `mode` does not want it read.
    pub fn page_get_gen(
        &'static self,
        id: page_id_t,
        latch: u32,
        mode: Page_fetch,
    ) -> DbResult<Option<buf_page_guard>> {
        self.stat.n_page_gets.fetch_add(1, Relaxed);
        loop {
            let Some(block) = self.lookup(id) else {
                if matches!(mode, Page_fetch::IF_IN_POOL | Page_fetch::PEEK_IF_IN_POOL) {
                    return Ok(None);
                }
                self.read_page(id)?;
                continue;
            };
            // Whoever waited in vain for another thread to read the page tries itself, for an error of its own.
            let Some(g) = self.latch(block, latch) else { continue };
            if matches!(mode, Page_fetch::NORMAL | Page_fetch::IF_IN_POOL) {
                self.make_young_if_needed(block);
            }
            if block.access_time.load(Relaxed) == 0 {
                block.access_time.store(self.now(), Relaxed);
            }
            return Ok(Some(g));
        }
    }

    /// `buf_page_get`
    pub fn page_get(&'static self, id: page_id_t, latch: u32) -> DbResult<buf_page_guard> {
        self.page_get_gen(id, latch, Page_fetch::NORMAL)?
            .ok_or(dberr_t::DB_ERROR)
    }

    /// `buf_page_optimistic_get`: the page, if it is as it was when `hint` was taken and can be latched at once.
    pub fn page_optimistic_get(&'static self, id: page_id_t, latch: u32, hint: buf_hint_t) -> Option<buf_page_guard> {
        let block = self.lookup(id)?;
        let g = self.latch_nowait(block, latch);
        if g.is_none() {
            block.buf_fix_count.fetch_sub(1, AcqRel);
        }
        let g = g.filter(|g| g.hint() == hint)?;
        self.make_young_if_needed(block);
        Some(g)
    }

    /// Latches a block that is fixed, or leaves it fixed.
    pub(crate) fn latch_nowait(&'static self, block: &'static buf_block_t, latch: u32) -> Option<buf_page_guard> {
        if block.lock.own(RW_X_LATCH) || block.lock.own(RW_SX_LATCH) || !block.lock.lock_nowait(latch) {
            return None;
        }
        if block.state.load(Acquire) != BUF_BLOCK_FILE_PAGE {
            block.lock.unlock(latch);
            return None;
        }
        Some(buf_page_guard {
            pool: self,
            block,
            latch,
            modified: false,
            has_level: false,
            not_send: PhantomData,
        })
    }

    /// `buf_page_init`: puts a free block in the page hash and the LRU list, with X and `io_fix`, if the page is not
    /// there already.
    fn page_init(&'static self, id: page_id_t, io_fix: u8) -> Option<&'static buf_block_t> {
        let block = self.get_free_block();
        let zip_size = fil_space_get(id.space).map_or(0, |s| s.zip_size());
        if zip_size != 0 {
            *block.zip.lock() = Some(Arc::new(parking_lot::Mutex::new(page_zip_des_t::new(zip_size))));
            block.has_zip.store(true, Relaxed);
        }
        let mut LRU = self.LRU.enter();
        let lock = self.hash_lock(id);
        lock.x_lock();
        if self.hash_get(id).is_some() {
            lock.x_unlock();
            drop(LRU);
            self.block_free(block);
            return None;
        }
        let free = block.lock.x_lock_nowait();
        assert!(free, "a free block is latched");
        block.id.store(pack(id), Relaxed);
        block.newest_modification.store(0, Relaxed);
        block.access_time.store(0, Relaxed);
        block.io_fix.store(io_fix, Relaxed);
        // A new page has a guard from the start, one that is read only its reader.
        block.buf_fix_count.store(1, Relaxed);
        block.state.store(BUF_BLOCK_FILE_PAGE, Release);
        self.hash_insert(id, block);
        lock.x_unlock();
        self.LRU_add_block(&mut LRU, block, io_fix == BUF_IO_READ);
        Some(block)
    }

    /// `buf_read_page`: reads the page into the pool, unless another thread has begun to.
    fn read_page(&'static self, id: page_id_t) -> DbResult<()> {
        let Some(block) = self.page_init(id, BUF_IO_READ) else {
            return Ok(());
        };
        // SAFETY: this thread has X on the block since it left the free list, and no guard gives the frame out before
        // the latch is free.
        let frame = unsafe { std::slice::from_raw_parts_mut(self.frame_ptr(block.no), self.page_size) };
        let r = match &*block.zip.lock() {
            Some(zip) => buf_read_zip(&mut zip.lock(), frame, id),
            None => fil_io_read(id, frame).and_then(|()| buf_page_check(frame, id)),
        };
        self.stat.n_pages_read.fetch_add(1, Relaxed);
        if r.is_ok() {
            block
                .newest_modification
                .store(mach_read_from_8(frame, FIL_PAGE_LSN), Relaxed);
            block.io_fix.store(BUF_IO_NONE, Release);
            block.lock.x_unlock();
            block.buf_fix_count.fetch_sub(1, AcqRel);
            return Ok(());
        }
        let mut LRU = self.LRU.enter();
        let lock = self.hash_lock(id);
        lock.x_lock();
        self.hash_remove(block);
        block.state.store(BUF_BLOCK_REMOVE_HASH, Release);
        lock.x_unlock();
        self.LRU_remove_block(&mut LRU, block);
        drop(LRU);
        block.io_fix.store(BUF_IO_NONE, Release);
        block.lock.x_unlock();
        while block.buf_fix_count.load(Acquire) != 1 {
            std::thread::yield_now();
        }
        block.buf_fix_count.store(0, Relaxed);
        self.block_free(block);
        r
    }

    /// `buf_page_create`: a page that is new in its tablespace, so that nothing is read. X-latched; the caller makes
    /// its contents. If the page is in the pool already, it comes as it is.
    pub fn page_create(&'static self, id: page_id_t) -> DbResult<buf_page_guard> {
        let Some(block) = self.page_init(id, BUF_IO_NONE) else {
            return self.page_get(id, RW_X_LATCH);
        };
        let mut g = buf_page_guard {
            pool: self,
            block,
            latch: RW_X_LATCH,
            modified: false,
            has_level: false,
            not_send: PhantomData,
        };
        block.access_time.store(self.now(), Relaxed);
        self.stat.n_pages_created.fetch_add(1, Relaxed);
        let p = g.data_mut();
        // The rest is what the frame held before; fsp_init_file_page() clears it.
        p[FIL_PAGE_PREV..FIL_PAGE_PREV + 4].fill(0xFF);
        p[FIL_PAGE_NEXT..FIL_PAGE_NEXT + 4].fill(0xFF);
        fil_page_set_type(p, FIL_PAGE_TYPE_ALLOCATED);
        p[FIL_PAGE_FILE_FLUSH_LSN..FIL_PAGE_FILE_FLUSH_LSN + 8].fill(0);
        g.modified = false;
        Ok(g)
    }
}

/// Reads a page of a compressed table and makes the page in memory from it.
fn buf_read_zip(zip: &mut page_zip_des_t, frame: &mut [u8], id: page_id_t) -> DbResult<()> {
    let mut data = aligned_buf_t::new(zip.size());
    fil_io_read(id, &mut data)?;
    buf_zip_decompress(zip, &data, frame, id)
}

/// `buf_zip_decompress`: makes the page from what the file has of it, which `zip` gets.
pub(crate) fn buf_zip_decompress(
    zip: &mut page_zip_des_t,
    data: &[u8],
    frame: &mut [u8],
    id: page_id_t,
) -> DbResult<()> {
    if srv_force_recovery() < SRV_FORCE_IGNORE_CORRUPT
        && (!page_zip_verify_checksum(data) || page_get_page_id(data) != id && data.iter().any(|&b| b != 0))
    {
        return Err(dberr_t::DB_CORRUPTION);
    }
    zip.data.copy_from_slice(data);
    if fil_page_index_page_check(data) {
        if !page_zip_decompress(zip, frame, true) {
            return Err(dberr_t::DB_CORRUPTION);
        }
    } else {
        frame[..data.len()].copy_from_slice(data);
        frame[data.len()..].fill(0);
    }
    Ok(())
}

/// Whether the page is what its place says, and whole.
fn buf_page_check(page: &[u8], id: page_id_t) -> DbResult<()> {
    if matches!(
        fil_page_get_type(page),
        FIL_PAGE_COMPRESSED | FIL_PAGE_ENCRYPTED | FIL_PAGE_COMPRESSED_AND_ENCRYPTED | FIL_PAGE_ENCRYPTED_RTREE
    ) {
        return Err(dberr_t::DB_UNSUPPORTED);
    }
    if srv_force_recovery() >= SRV_FORCE_IGNORE_CORRUPT {
        return Ok(());
    }
    if buf_page_is_corrupted(page, srv_checksum_algorithm_t::CRC32) {
        return Err(dberr_t::DB_CORRUPTION);
    }
    // A page never written is all zeros.
    if page_get_page_id(page) != id && page.iter().any(|&b| b != 0) {
        return Err(dberr_t::DB_CORRUPTION);
    }
    Ok(())
}

/// A page in the pool, fixed and latched until the guard is dropped.
pub struct buf_page_guard {
    pool: &'static buf_pool_t,
    block: &'static buf_block_t,
    latch: u32,
    /// Written to since the last `note_modification()`
    modified: bool,
    /// The check of the latching order knows of it.
    has_level: bool,
    /// The thread owns the latch.
    not_send: PhantomData<*const ()>,
}

impl buf_page_guard {
    #[inline]
    pub fn id(&self) -> page_id_t {
        self.block.id()
    }

    pub fn latch(&self) -> u32 {
        self.latch
    }

    /// To find out later whether positions in the page are still good
    pub fn hint(&self) -> buf_hint_t {
        buf_hint_t {
            block: self.block.no,
            modify_clock: self.block.modify_clock.load(Acquire),
        }
    }

    /// `buf_block_modify_clock_inc`
    pub fn modify_clock_inc(&mut self) {
        assert_eq!(self.latch, RW_X_LATCH);
        self.block.modify_clock.fetch_add(1, AcqRel);
    }

    pub fn is_dirty(&self) -> bool {
        self.block.is_dirty()
    }

    /// `buf_page_get_newest_modification`: up to where the log is in the page
    pub fn newest_modification(&self) -> lsn_t {
        self.block.newest_modification.load(Relaxed)
    }

    /// `buf_block_get_frame`
    #[inline]
    pub fn data(&self) -> &[u8] {
        assert_ne!(self.latch, RW_NO_LATCH);
        // SAFETY: the latch keeps writers out, and this thread has no other guard that could write.
        unsafe { std::slice::from_raw_parts(self.pool.frame_ptr(self.block.no), self.pool.page_size) }
    }

    /// `buf_block_get_page_zip`
    #[inline]
    pub fn zip(&self) -> Option<zip_ref> {
        if self.block.has_zip.load(Relaxed) {
            return self.block.zip.lock().clone();
        }
        None
    }

    #[inline]
    pub fn data_mut(&mut self) -> &mut [u8] {
        assert_eq!(self.latch, RW_X_LATCH);
        self.modified = true;
        // SAFETY: X keeps everybody out, this is the thread's only guard of the block, and it is borrowed mutably.
        unsafe { std::slice::from_raw_parts_mut(self.pool.frame_ptr(self.block.no), self.pool.page_size) }
    }

    /// X in place of SX. Waits for the readers to leave.
    pub fn upgrade_to_x(&mut self) {
        assert_eq!(self.latch, RW_SX_LATCH);
        self.block.lock.x_lock();
        self.block.lock.sx_unlock();
        self.latch = RW_X_LATCH;
    }

    /// `buf_block_dbg_add_level`: what the page is, for the check of the latching order.
    pub fn dbg_add_level(&mut self, level: latch_level_t) {
        if !std::mem::replace(&mut self.has_level, true) {
            sync_check_lock(&raw const self.block.lock as usize, level);
        }
    }

    pub fn is_modified(&self) -> bool {
        self.modified
    }

    /// What was changed is as it was before.
    pub fn set_unmodified(&mut self) {
        self.modified = false;
    }

    /// `buf_flush_note_modification`, while the page is still latched. The log between the two positions has the
    /// change; both 0 for a page without redo. Callers come in the order of `start_lsn`.
    pub fn note_modification(&mut self, start_lsn: lsn_t, end_lsn: lsn_t) {
        assert_eq!(self.latch, RW_X_LATCH);
        self.modified = false;
        self.pool.note_modification(self.block, start_lsn, end_lsn);
    }
}

impl Drop for buf_page_guard {
    #[inline]
    fn drop(&mut self) {
        debug_assert!(
            !self.modified || std::thread::panicking(),
            "a change of {} was not noted",
            self.id()
        );
        self.block.lock.unlock(self.latch);
        self.block.buf_fix_count.fetch_sub(1, AcqRel);
    }
}

impl PageSource for &'static buf_pool_t {
    fn with_page<R>(&self, id: page_id_t, f: impl FnOnce(&[u8]) -> R) -> DbResult<R> {
        Ok(f(self.page_get(id, RW_S_LATCH)?.data()))
    }

    fn physical_page_size(&self, space: space_id_t) -> usize {
        fil_space_get(space).map_or(srv_page_size(), |s| s.page_size().physical)
    }
}
