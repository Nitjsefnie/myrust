// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/mtr/mtr0mtr.cc, storage/innobase/include/mtr0mtr.h,
// storage/innobase/include/mtr0mtr.ic.
//! Mini-transactions: a group of page changes that recovery makes all or not at all. A [`mtr_t`] keeps the pages and
//! latches it takes until it commits; then its redo records go to the log as one piece and the changed pages to the
//! flush list. Dropping it commits: what was changed in memory must reach the log, also when an error ends the work.
//!
//! A page is named by its [`block_t`], its place in the mini-transaction's memo. A page asked for twice is latched once.

use std::cell::RefCell;
use std::marker::PhantomData;
use std::sync::Arc;

use crate::buf0buf::*;
use crate::db0err::*;
use crate::dict0mem::*;
use crate::fil0fil::*;
use crate::fil0types::*;
use crate::fsp0types::page_size_t;
use crate::log0log::*;
use crate::mach0data::*;
use crate::mtr0log::*;
use crate::mtr0types::*;
use crate::page0page::*;
use crate::page0zip::*;
use crate::sync0rw::*;
use crate::sync0types::*;
use crate::univ::*;

/// A page held by a mini-transaction
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct block_t(u32);

impl block_t {
    /// No page
    pub const NONE: block_t = block_t(u32::MAX);
}

/// A place in a page held by a mini-transaction: what C++ has as a pointer into a frame
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ptr_t {
    pub b: block_t,
    pub o: usize,
}

impl ptr_t {
    #[inline]
    pub const fn new(b: block_t, o: usize) -> Self {
        ptr_t { b, o }
    }

    #[inline]
    #[must_use]
    pub const fn at(self, field: usize) -> Self {
        ptr_t {
            b: self.b,
            o: self.o + field,
        }
    }
}

enum mtr_memo_slot_t {
    Page {
        guard: buf_page_guard,
        /// How often it was asked for and not released
        fix: u32,
    },
    Index(Arc<dict_index_state>, u32),
    Space(Arc<fil_space_t>, u32),
    Released,
}
use mtr_memo_slot_t::*;

thread_local! {
    /// Buffers of finished mini-transactions, for the next ones of the thread
    static SPARE: RefCell<Vec<(Vec<u8>, Vec<mtr_memo_slot_t>)>> = const { RefCell::new(Vec::new()) };
}

pub struct mtr_t {
    pub log: mlog_t,
    memo: Vec<mtr_memo_slot_t>,
    commit_lsn: lsn_t,
    active: bool,
    /// It began in the clean-up after a panic.
    unwinding: bool,
    not_send: PhantomData<*const ()>,
}

fn is_modified(s: &mtr_memo_slot_t) -> bool {
    matches!(s, Page { guard, .. } if guard.is_modified())
}

impl mtr_t {
    pub fn start() -> Self {
        let (buf, memo) = SPARE.with_borrow_mut(Vec::pop).unwrap_or_default();
        mtr_t {
            log: mlog_t::new(buf, MTR_LOG_ALL),
            memo,
            commit_lsn: 0,
            active: true,
            unwinding: std::thread::panicking(),
            not_send: PhantomData,
        }
    }

    /// For pages of a tablespace without redo if `temporary`
    pub fn start_for(temporary: bool) -> Self {
        let mut mtr = Self::start();
        if temporary {
            mtr.log.mode = MTR_LOG_NO_REDO;
        }
        mtr
    }

    /// Commits and begins anew with the same logging.
    pub fn restart(&mut self) {
        let mode = self.log.mode;
        self.commit();
        *self = Self::start();
        self.log.mode = mode;
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// End of the redo of the committed mini-transaction, 0 if it wrote none
    pub fn commit_lsn(&self) -> lsn_t {
        self.commit_lsn
    }

    fn find(&self, id: page_id_t) -> Option<usize> {
        self.memo
            .iter()
            .position(|s| matches!(s, Page { guard, .. } if guard.id() == id))
    }

    /// The page, if the mini-transaction holds it
    pub fn memo_contains_page(&self, id: page_id_t) -> Option<block_t> {
        self.find(id).map(|i| block_t(i as u32))
    }

    /// Whether the page is still held by its place in the memo
    pub fn is_held(&self, b: block_t) -> bool {
        matches!(self.memo.get(b.0 as usize), Some(Page { .. }))
    }

    pub fn latch_of(&self, b: block_t) -> u32 {
        self.guard(b).latch()
    }

    fn push_page(&mut self, guard: buf_page_guard) -> block_t {
        self.memo.push(Page { guard, fix: 1 });
        block_t(self.memo.len() as u32 - 1)
    }

    /// `buf_page_get_gen`. A page held in S cannot be asked for in X: another reader could be waiting for the same.
    pub fn page_get_gen(&mut self, id: page_id_t, latch: u32, mode: Page_fetch) -> DbResult<Option<block_t>> {
        debug_assert!(self.active);
        if let Some(i) = self.find(id) {
            let Page { guard, fix } = &mut self.memo[i] else {
                unreachable!()
            };
            match (guard.latch(), latch) {
                (RW_X_LATCH, _)
                | (_, RW_NO_LATCH)
                | (RW_S_LATCH | RW_SX_LATCH, RW_S_LATCH)
                | (RW_SX_LATCH, RW_SX_LATCH) => (),
                (RW_SX_LATCH, RW_X_LATCH) => guard.upgrade_to_x(),
                (have, want) => panic!("{id} held with latch {have} and asked for with {want}"),
            }
            *fix += 1;
            return Ok(Some(block_t(i as u32)));
        }
        Ok(buf_pool().page_get_gen(id, latch, mode)?.map(|g| self.push_page(g)))
    }

    /// `buf_page_get`
    #[inline]
    pub fn page_get(&mut self, id: page_id_t, latch: u32) -> DbResult<block_t> {
        self.page_get_gen(id, latch, Page_fetch::NORMAL)?
            .ok_or(dberr_t::DB_ERROR)
    }

    /// The same for a page of a known kind, for the check of the latching order
    pub fn page_get_level(&mut self, id: page_id_t, latch: u32, level: latch_level_t) -> DbResult<block_t> {
        let held = self.find(id).is_some();
        let b = self.page_get(id, latch)?;
        if !held {
            self.dbg_add_level(b, level);
        }
        Ok(b)
    }

    /// `fut_get_ptr`
    pub fn fut_get_ptr(&mut self, space: space_id_t, addr: fil_addr_t, latch: u32) -> DbResult<ptr_t> {
        if addr.page == FIL_NULL || addr.boffset >= srv_page_size() {
            return Err(dberr_t::DB_CORRUPTION);
        }
        Ok(ptr_t::new(
            self.page_get(page_id_t::new(space, addr.page), latch)?,
            addr.boffset,
        ))
    }

    /// `buf_ptr_get_fsp_addr`
    pub fn fsp_addr(&self, p: ptr_t) -> fil_addr_t {
        fil_addr_t {
            page: self.id(p.b).page_no,
            boffset: p.o,
        }
    }

    #[inline]
    pub fn read_1(&self, p: ptr_t) -> usize {
        mach_read_from_1(self.page(p.b), p.o)
    }

    #[inline]
    pub fn read_2(&self, p: ptr_t) -> usize {
        mach_read_from_2(self.page(p.b), p.o)
    }

    #[inline]
    pub fn read_4(&self, p: ptr_t) -> u32 {
        mach_read_from_4(self.page(p.b), p.o)
    }

    #[inline]
    pub fn read_8(&self, p: ptr_t) -> u64 {
        mach_read_from_8(self.page(p.b), p.o)
    }

    pub fn write_1(&mut self, p: ptr_t, v: usize) {
        let (page, log) = self.page_mut(p.b);
        mlog_write_1(page, p.o, v, log);
    }

    pub fn write_2(&mut self, p: ptr_t, v: usize) {
        let (page, log) = self.page_mut(p.b);
        mlog_write_2(page, p.o, v, log);
    }

    pub fn write_4(&mut self, p: ptr_t, v: u32) {
        let (page, log) = self.page_mut(p.b);
        mlog_write_4(page, p.o, v, log);
    }

    pub fn write_8(&mut self, p: ptr_t, v: u64) {
        let (page, log) = self.page_mut(p.b);
        mlog_write_ull(page, p.o, v, log);
    }

    pub fn write_bytes(&mut self, p: ptr_t, v: &[u8]) {
        let (page, log) = self.page_mut(p.b);
        mlog_write_string(page, p.o, v, log);
    }

    /// `buf_page_optimistic_get`
    pub fn page_optimistic_get(&mut self, id: page_id_t, latch: u32, hint: buf_hint_t) -> Option<block_t> {
        if self.find(id).is_some() {
            return None;
        }
        let g = buf_pool().page_optimistic_get(id, latch, hint)?;
        Some(self.push_page(g))
    }

    /// `buf_page_create`: a page whose contents the caller makes. X-latched.
    pub fn page_create(&mut self, id: page_id_t) -> DbResult<block_t> {
        if self.find(id).is_some() {
            return self.page_get(id, RW_X_LATCH);
        }
        let g = buf_pool().page_create(id)?;
        Ok(self.push_page(g))
    }

    #[inline]
    fn guard(&self, b: block_t) -> &buf_page_guard {
        match &self.memo[b.0 as usize] {
            Page { guard, .. } => guard,
            _ => panic!("a page used after its release"),
        }
    }

    fn guard_mut(&mut self, b: block_t) -> &mut buf_page_guard {
        match &mut self.memo[b.0 as usize] {
            Page { guard, .. } => guard,
            _ => panic!("a page used after its release"),
        }
    }

    pub fn id(&self, b: block_t) -> page_id_t {
        self.guard(b).id()
    }

    pub fn hint(&self, b: block_t) -> buf_hint_t {
        self.guard(b).hint()
    }

    #[inline]
    pub fn page(&self, b: block_t) -> &[u8] {
        self.guard(b).data()
    }

    /// `page_update_max_trx_id`. A page that has a greater number already does not count as changed.
    pub fn update_max_trx_id(&mut self, b: block_t, trx_id: trx_id_t) {
        if page_get_max_trx_id(self.page(b)) < trx_id {
            let (page, log) = self.page_mut(b);
            page_set_max_trx_id(page, trx_id, log);
        }
    }

    /// What [`mtr_t::unchanged_since`] wants: whether the page was changed before, and how long the log is
    pub fn change_mark(&self, b: block_t) -> (bool, usize) {
        (self.guard(b).is_modified(), self.log.len())
    }

    /// A change of the page that was taken back and not logged is none.
    pub fn unchanged_since(&mut self, b: block_t, mark: (bool, usize)) {
        if self.log.len() == mark.1 && !mark.0 {
            self.guard_mut(b).set_unmodified();
        }
    }

    /// `buf_block_get_page_zip`
    #[inline]
    pub fn zip(&self, b: block_t) -> Option<zip_ref> {
        self.guard(b).zip()
    }

    /// `dict_table_page_size` of the page's tablespace
    pub fn page_size(&self, b: block_t) -> page_size_t {
        let mut size = page_size_t::uncompressed(srv_page_size());
        if let Some(zip) = self.zip(b) {
            (size.physical, size.is_compressed) = (zip.lock().size(), true);
        }
        size
    }

    /// The page to be changed, and the log to say so to
    #[inline]
    pub fn page_mut(&mut self, b: block_t) -> (&mut [u8], &mut mlog_t) {
        match &mut self.memo[b.0 as usize] {
            Page { guard, .. } => {
                self.log.zip = guard.zip();
                (guard.data_mut(), &mut self.log)
            }
            _ => panic!("a page used after its release"),
        }
    }

    /// Two different pages, the second to be changed
    pub fn pages(&mut self, from: block_t, to: block_t) -> (&[u8], &mut [u8], &mut mlog_t) {
        let slots = self.memo.get_disjoint_mut([from.0 as usize, to.0 as usize]);
        match slots {
            Ok([Page { guard: f, .. }, Page { guard: t, .. }]) => {
                self.log.zip = t.zip();
                (f.data(), t.data_mut(), &mut self.log)
            }
            _ => panic!("the same page twice, or a released one"),
        }
    }

    /// `buf_block_modify_clock_inc`: records of the page have moved or gone.
    pub fn modify_clock_inc(&mut self, b: block_t) {
        self.guard_mut(b).modify_clock_inc();
    }

    pub fn dbg_add_level(&mut self, b: block_t, level: latch_level_t) {
        self.guard_mut(b).dbg_add_level(level);
    }

    fn index_lock(&mut self, index: &dict_index_t, latch: u32) {
        index.state.lock.lock(latch);
        self.memo.push(Index(index.state.clone(), latch));
    }

    /// `mtr_s_lock(dict_index_get_lock(index))`
    pub fn s_lock_index(&mut self, index: &dict_index_t) {
        self.index_lock(index, RW_S_LATCH);
    }

    pub fn x_lock_index(&mut self, index: &dict_index_t) {
        self.index_lock(index, RW_X_LATCH);
    }

    pub fn sx_lock_index(&mut self, index: &dict_index_t) {
        self.index_lock(index, RW_SX_LATCH);
    }

    /// `mtr_memo_contains_flagged(dict_index_get_lock(index), SX | X)`
    pub fn owns_index(&self, index: &dict_index_t) -> bool {
        index.state.lock.own(RW_X_LATCH) || index.state.lock.own(RW_SX_LATCH)
    }

    /// `mtr_memo_release(dict_index_get_lock(index), …)`: gives up the latch taken last on the tree.
    pub fn release_index_lock(&mut self, index: &dict_index_t) {
        let mine = |s: &mtr_memo_slot_t| matches!(s, Index(l, _) if Arc::ptr_eq(l, &index.state));
        if let Some(i) = self.memo.iter().rposition(mine) {
            self.release_slot(i, 0, 0);
        }
    }

    pub fn x_lock_space(&mut self, space: &Arc<fil_space_t>) {
        space.latch.x_lock();
        self.memo.push(Space(space.clone(), RW_X_LATCH));
    }

    pub fn s_lock_space(&mut self, space: &Arc<fil_space_t>) {
        space.latch.s_lock();
        self.memo.push(Space(space.clone(), RW_S_LATCH));
    }

    /// A place in the memo to release to
    pub fn get_savepoint(&self) -> usize {
        self.memo.len()
    }

    fn release_slot(&mut self, i: usize, start: lsn_t, end: lsn_t) {
        match std::mem::replace(&mut self.memo[i], Released) {
            Page { mut guard, .. } => {
                if guard.is_modified() {
                    guard.note_modification(start, end);
                }
            }
            Index(l, latch) => l.lock.unlock(latch),
            Space(s, latch) => s.latch.unlock(latch),
            Released => (),
        }
    }

    /// `release_block_at_savepoint`, `btr_leaf_page_release`: gives up one use of the page. It stays latched while there
    /// are others, and until the commit if it was changed.
    pub fn release_page(&mut self, b: block_t) {
        let i = b.0 as usize;
        let Page { guard, fix } = &mut self.memo[i] else {
            panic!("a page released twice")
        };
        *fix = fix.saturating_sub(1);
        if *fix == 0 && !guard.is_modified() {
            self.memo[i] = Released;
        }
    }

    /// `release_s_latch_at_savepoint`: everything from `from` up to `to` that was not changed
    pub fn release_between(&mut self, from: usize, to: usize) {
        for i in (from..to).rev() {
            if !matches!(&self.memo[i], Page { guard, .. } if guard.is_modified()) {
                self.release_slot(i, 0, 0);
            }
        }
    }

    #[cfg(debug_assertions)]
    fn validate_zip(&self) {
        let pages = self.memo.iter().filter(|s| is_modified(s));
        for s in pages.filter(|_| !std::thread::panicking()) {
            if let Page { guard, .. } = s
                && let Some(zip) = guard.zip()
                && fil_page_index_page_check(guard.data())
                && let Err(what) = page_zip_validate(&zip.lock(), guard.data())
            {
                panic!("the compressed form of {}: {what}", guard.id());
            }
        }
    }

    /// `mtr_t::commit`
    pub fn commit(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        #[cfg(debug_assertions)]
        self.validate_zip();
        self.log.zip = None;
        if self.log.is_empty() {
            debug_assert!(
                self.log.mode != MTR_LOG_ALL || !self.memo.iter().any(is_modified) || std::thread::panicking(),
                "a page was changed without redo"
            );
        } else {
            if self.log.n_recs <= 1 {
                self.log.buf[0] |= MLOG_SINGLE_REC_FLAG;
            } else {
                self.log.buf.push(MLOG_MULTI_REC_END);
            }
            let written = log_sys().append(&self.log.buf);
            self.commit_lsn = written.end_lsn;
            for i in (0..self.memo.len()).rev() {
                if let Page { guard, .. } = &mut self.memo[i]
                    && guard.is_modified()
                {
                    guard.note_modification(written.start_lsn, written.end_lsn);
                }
            }
            drop(written);
        }
        for i in (0..self.memo.len()).rev() {
            self.release_slot(i, 0, 0);
        }
        self.memo.clear();
        let spare = (std::mem::take(&mut self.log.buf), std::mem::take(&mut self.memo));
        if spare.0.capacity() <= 256 * 1024 {
            SPARE.with_borrow_mut(|s| {
                if s.len() < 4 {
                    s.push(spare);
                }
            });
        }
    }
}

impl Drop for mtr_t {
    fn drop(&mut self) {
        // A page that was left half changed must not reach the disk.
        if self.active && std::thread::panicking() && !self.unwinding && self.memo.iter().any(is_modified) {
            ib_fatal("a panic in the middle of a change of pages");
        }
        self.commit();
    }
}
