// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/trx/trx0purge.cc, storage/innobase/include/trx0purge.h,
// storage/innobase/srv/srv0srv.cc.
//! Purge: goes through the undo logs of updates and deletes that no read view needs any more, oldest transaction first,
//! removes what was marked deleted, and throws the logs away.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::thread::JoinHandle;
use std::time::Duration;

use parking_lot::{Mutex, RwLock};

use crate::db0err::*;
use crate::fil0types::*;
use crate::fsp0fsp::*;
use crate::fut0lst::*;
use crate::mtr0mtr::*;
use crate::read0read::*;
use crate::row0purge::*;
use crate::sync0rw::*;
use crate::sync0sync::*;
use crate::trx0rec::*;
use crate::trx0rseg::*;
use crate::trx0sys::*;
use crate::trx0undo::*;
use crate::undo::*;
use crate::univ::*;
use crate::ut0mem::*;

/// `innodb_purge_batch_size`: undo pages handled at a time
pub static srv_purge_batch_size: AtomicU64 = AtomicU64::new(300);
/// `innodb_purge_rseg_truncate_frequency`: batches between two truncations of the history
pub static srv_purge_rseg_truncate_frequency: AtomicU64 = AtomicU64::new(128);

/// `purge_iter_t`: how far purge has come
#[derive(Clone, Copy, Debug)]
struct purge_iter_t {
    trx_no: trx_id_t,
    undo_no: undo_no_t,
    undo_rseg_space: space_id_t,
}

const ITER_START: purge_iter_t = purge_iter_t {
    trx_no: 0,
    undo_no: 0,
    undo_rseg_space: SPACE_UNKNOWN,
};

/// What only the thread that purges uses
struct purge_state_t {
    lowest_needed_trx_no: trx_id_t,
    iter: purge_iter_t,
    limit: purge_iter_t,
    /// The rollback segment and the record of its log that comes next
    rseg: Option<Arc<trx_rseg_t>>,
    next_stored: bool,
    /// 0: the log has nothing for purge.
    offset: usize,
    page_no: page_no_t,
    hdr_page_no: page_no_t,
    hdr_offset: usize,
    /// The transaction that wrote the log
    modifier_trx_id: trx_id_t,
    n_batches: u64,
    /// Logs were handled since the last truncation.
    untruncated: bool,
}

pub struct trx_purge_t {
    /// What it sees nobody needs older versions of.
    pub view: RwLock<ReadView>,
    /// Rollback segments with something to purge, by the number of their oldest transaction
    queue: Mutex<BTreeMap<(trx_id_t, space_id_t, page_no_t), Arc<trx_rseg_t>>>,
    state: Mutex<purge_state_t>,
    wake: os_event_t,
    /// A slow shutdown makes all undo tablespaces small again that are too large.
    pub in_shutdown: AtomicBool,
    /// An undo tablespace is to be made anew once its transactions have ended.
    undo_space_waits: AtomicBool,
}

static purge_sys_global: Global<trx_purge_t> = Global::new();

#[inline]
pub fn purge_sys() -> &'static trx_purge_t {
    purge_sys_global.get()
}

pub fn trx_purge_sys_initialize(rsegs: &[Arc<trx_rseg_t>]) {
    let sys = trx_purge_t {
        view: RwLock::new(trx_sys().clone_oldest_view()),
        queue: Default::default(),
        state: Mutex::new(purge_state_t {
            lowest_needed_trx_no: 0,
            iter: ITER_START,
            limit: ITER_START,
            rseg: None,
            next_stored: false,
            offset: 0,
            page_no: 0,
            hdr_page_no: 0,
            hdr_offset: 0,
            modifier_trx_id: 0,
            n_batches: 0,
            untruncated: true,
        }),
        wake: os_event_t::new(),
        in_shutdown: AtomicBool::new(false),
        undo_space_waits: AtomicBool::new(false),
    };
    purge_sys_global.set(sys);
    for r in rsegs {
        if let Some(l) = r.inner.enter().last {
            purge_sys().push(l.trx_no, r);
        }
    }
}

pub fn trx_purge_sys_close() {
    purge_sys_global.clear();
}

/// `trx_purge_get_log_from_hist`
fn get_log_from_hist(mut a: fil_addr_t) -> fil_addr_t {
    if !a.is_null() {
        a.boffset -= TRX_UNDO_HISTORY_NODE;
    }
    a
}

/// `trx_purge_add_update_undo_to_history`: the undo log of a transaction that commits with number `no`. `page` is the log's
/// first page.
pub fn trx_purge_add_update_undo_to_history(
    mtr: &mut mtr_t,
    rseg: &Arc<trx_rseg_t>,
    inner: &mut trx_rseg_inner,
    undo: &trx_undo_t,
    page: ptr_t,
    no: trx_id_t,
) -> DbResult<()> {
    let rsegf = trx_rsegf_get(mtr, rseg)?;
    let log = page.at(undo.hdr_offset);
    if undo.state != TRX_UNDO_CACHED {
        trx_rsegf_set_nth_undo(mtr, rsegf, undo.id, FIL_NULL);
        let size = mtr.read_4(rsegf.at(TRX_RSEG_HISTORY_SIZE));
        mtr.write_4(rsegf.at(TRX_RSEG_HISTORY_SIZE), size + undo.size);
    }
    flst_add_first(mtr, rsegf.at(TRX_RSEG_HISTORY), log.at(TRX_UNDO_HISTORY_NODE))?;
    let len = trx_sys().rseg_history_len.fetch_add(1, Relaxed);
    let max_trx_no = TRX_RSEG_UNDO_SLOTS + trx_rseg_n_slots(srv_page_size()) * TRX_RSEG_SLOT_SIZE;
    mtr.write_8(rsegf.at(max_trx_no), no);
    mtr.write_8(log.at(TRX_UNDO_TRX_NO), no);
    if !undo.del_marks {
        mtr.write_2(log.at(TRX_UNDO_DEL_MARKS), 0);
    }
    if inner.last.is_none() {
        inner.last = Some(last_log_t {
            page_no: undo.hdr_page_no,
            offset: undo.hdr_offset,
            trx_no: no,
            del_marks: undo.del_marks,
        });
        purge_sys().push(no, rseg);
    }
    if len > srv_purge_batch_size.load(Relaxed) {
        purge_sys().wake.set();
    }
    Ok(())
}

impl trx_purge_t {
    fn push(&self, no: trx_id_t, rseg: &Arc<trx_rseg_t>) {
        self.queue
            .lock()
            .insert((no, rseg.space_id, rseg.page_no), rseg.clone());
    }

    /// `trx_purge`: one batch. Returns how many undo pages it went through.
    pub fn purge(&self) -> DbResult<u64> {
        let mut s = self.state.lock();
        // `trx_purge_update_oldest_needed`
        let view = trx_sys().clone_oldest_view();
        s.lowest_needed_trx_no = view.low_limit_no;
        *self.view.write() = view;
        let mut n_pages = 0;
        while n_pages < srv_purge_batch_size.load(Relaxed) {
            if s.iter.trx_no >= s.limit.trx_no {
                s.limit = s.iter;
            }
            let Some(rec) = s.fetch_next_rec(self, &mut n_pages)? else {
                break;
            };
            if let Some(rec) = rec {
                row_purge(&rec)?;
            }
        }
        s.untruncated |= n_pages > 0;
        s.n_batches += (n_pages > 0) as u64;
        let frequency = srv_purge_rseg_truncate_frequency.load(Relaxed);
        let truncates = n_pages == 0 || s.n_batches.is_multiple_of(frequency);
        if truncates && s.untruncated {
            s.untruncated = false;
            s.truncate()?;
        }
        drop(s);
        if truncates {
            let waits = undo_spaces().truncate_undo_spaces(self.in_shutdown.load(Relaxed));
            self.undo_space_waits.store(waits, Relaxed);
        }
        Ok(n_pages)
    }

    /// `srv_wake_purge_thread_if_not_active`
    pub fn wake_up(&self) {
        self.wake.set();
    }

    /// Purges all that no view needs: for tests and a slow shutdown.
    pub fn purge_all(&self) -> DbResult<()> {
        while self.purge()? > 0 {}
        Ok(())
    }
}

impl purge_state_t {
    /// `trx_purge_fetch_next_rec`. `None`: nothing to do now; `Some(None)`: go on.
    fn fetch_next_rec(&mut self, sys: &trx_purge_t, n_pages: &mut u64) -> DbResult<Option<Option<purge_rec_t>>> {
        if !self.next_stored {
            self.choose_next_log(sys)?;
            if !self.next_stored {
                return Ok(None);
            }
        }
        if self.iter.trx_no >= self.lowest_needed_trx_no {
            return Ok(None);
        }
        self.get_next_rec(sys, n_pages).map(Some)
    }

    /// `trx_purge_choose_next_log`
    fn choose_next_log(&mut self, sys: &trx_purge_t) -> DbResult<()> {
        self.rseg = sys.queue.lock().pop_first().map(|(_, r)| r);
        let Some(rseg) = self.rseg.clone() else { return Ok(()) };
        let last = rseg.inner.enter().last.ok_or(dberr_t::DB_CORRUPTION)?;
        self.iter = purge_iter_t {
            trx_no: last.trx_no,
            ..ITER_START
        };
        // `trx_purge_read_undo_rec`
        (self.hdr_page_no, self.hdr_offset) = (last.page_no, last.offset);
        (self.page_no, self.offset) = (last.page_no, 0);
        self.modifier_trx_id = 0;
        if last.del_marks {
            let mut mtr = mtr_t::start();
            let space = rseg.space_id;
            let first = trx_undo_get_first_rec(&mut mtr, space, last.page_no, last.offset, RW_S_LATCH)?;
            if let Some(rec) = first {
                let hdr = trx_undo_page_get(&mut mtr, space, last.page_no, RW_S_LATCH)?;
                self.modifier_trx_id = mtr.read_8(hdr.at(last.offset + TRX_UNDO_TRX_ID));
                self.offset = rec.o;
                self.page_no = mtr.id(rec.b).page_no;
                self.iter.undo_no = trx_undo_rec_get_undo_no(&mtr.page(rec.b)[rec.o..]);
                self.iter.undo_rseg_space = space;
            }
        }
        self.next_stored = true;
        Ok(())
    }

    /// `trx_purge_rseg_get_next_history_log`: the log of the segment after the one that is done
    fn next_history_log(&mut self, sys: &trx_purge_t, rseg: &Arc<trx_rseg_t>, n_pages: &mut u64) -> DbResult<()> {
        let mut inner = rseg.inner.enter();
        let last = inner.last.ok_or(dberr_t::DB_CORRUPTION)?;
        self.iter = purge_iter_t {
            trx_no: last.trx_no + 1,
            ..ITER_START
        };
        self.next_stored = false;
        *n_pages += 1;
        let mut mtr = mtr_t::start();
        let p = trx_undo_page_get(&mut mtr, rseg.space_id, last.page_no, RW_S_LATCH)?;
        let prev = get_log_from_hist(flst_get_prev_addr(mtr.page(p.b), last.offset + TRX_UNDO_HISTORY_NODE));
        if prev.is_null() {
            inner.last = None;
            return Ok(());
        }
        // The newer log is latched after the older one is let go.
        mtr.restart();
        let p = trx_undo_page_get(&mut mtr, rseg.space_id, prev.page, RW_S_LATCH)?.at(prev.boffset);
        let trx_no = mtr.read_8(p.at(TRX_UNDO_TRX_NO));
        inner.last = Some(last_log_t {
            page_no: prev.page,
            offset: prev.boffset,
            trx_no,
            del_marks: mtr.read_2(p.at(TRX_UNDO_DEL_MARKS)) != 0,
        });
        drop(inner);
        sys.push(trx_no, rseg);
        Ok(())
    }

    /// `trx_purge_get_next_rec`: the current record; the next one that purge has to look at becomes the current one.
    fn get_next_rec(&mut self, sys: &trx_purge_t, n_pages: &mut u64) -> DbResult<Option<purge_rec_t>> {
        let rseg = self.rseg.clone().ok_or(dberr_t::DB_CORRUPTION)?;
        if self.offset == 0 {
            self.next_history_log(sys, &rseg, n_pages)?;
            self.choose_next_log(sys)?;
            return Ok(None);
        }
        let mut mtr = mtr_t::start();
        let first = trx_undo_page_get(&mut mtr, rseg.space_id, self.page_no, RW_S_LATCH)?.at(self.offset);
        let rec = purge_rec_t {
            undo_rec: trx_undo_rec_copy(mtr.page(first.b), first.o)?,
            roll_ptr: trx_undo_build_roll_ptr(RollPtr {
                is_insert: false,
                undo_space_num: undo_id2num(rseg.space_id),
                page_no: self.page_no,
                offset: self.offset,
            }),
            modifier_trx_id: self.modifier_trx_id,
        };
        let mut next = Some(first);
        while let Some(r) = next {
            match trx_undo_page_get_next_rec(mtr.page(r.b), r.o, self.hdr_page_no, self.hdr_offset) {
                None => {
                    next = trx_undo_get_next_rec(&mut mtr, r, self.hdr_page_no, self.hdr_offset)?;
                    break;
                }
                Some(o) => {
                    let pars = trx_undo_rec_get_pars(&mtr.page(r.b)[o..])?;
                    next = Some(ptr_t::new(r.b, o));
                    if pars.typ == TRX_UNDO_DEL_MARK_REC
                        || pars.updated_extern
                        || pars.typ == TRX_UNDO_UPD_EXIST_REC && pars.cmpl_info & UPD_NODE_NO_ORD_CHANGE == 0
                    {
                        break;
                    }
                }
            }
        }
        if let Some(r) = next {
            self.offset = r.o;
            self.page_no = mtr.id(r.b).page_no;
            self.iter.undo_no = trx_undo_rec_get_undo_no(&mtr.page(r.b)[r.o..]);
            self.iter.undo_rseg_space = rseg.space_id;
            *n_pages += (r.b != first.b) as u64;
        } else {
            drop(mtr);
            self.next_history_log(sys, &rseg, n_pages)?;
            self.choose_next_log(sys)?;
        }
        Ok(Some(rec))
    }

    /// `trx_purge_truncate`: throws away what is purged.
    fn truncate(&mut self) -> DbResult<()> {
        let limit = if self.limit.trx_no == 0 {
            &mut self.iter
        } else {
            &mut self.limit
        };
        if limit.trx_no >= self.lowest_needed_trx_no {
            *limit = purge_iter_t {
                trx_no: self.lowest_needed_trx_no,
                ..ITER_START
            };
        }
        let limit = *limit;
        let sys = trx_sys();
        undo_spaces().with_rsegs(|rsegs| {
            let mut all = rsegs.iter().chain(&sys.sys_rsegs);
            all.try_for_each(|r| truncate_rseg_history(r, &limit))
        })?;
        let tmp_rsegs = sys.tmp_rsegs.read().clone();
        tmp_rsegs.iter().try_for_each(|r| truncate_rseg_history(r, &limit))
    }
}

/// `trx_purge_remove_log_hdr`
fn remove_log_hdr(mtr: &mut mtr_t, rsegf: ptr_t, log: ptr_t) -> DbResult<()> {
    flst_remove(mtr, rsegf.at(TRX_RSEG_HISTORY), log.at(TRX_UNDO_HISTORY_NODE))?;
    trx_sys().rseg_history_len.fetch_sub(1, Relaxed);
    Ok(())
}

/// `trx_purge_truncate_rseg_history`
fn truncate_rseg_history(rseg: &trx_rseg_t, limit: &purge_iter_t) -> DbResult<()> {
    let mut hdr = None;
    loop {
        let mut mtr = mtr_t::start_for(rseg.is_temporary());
        let mut inner = rseg.inner.enter();
        let rsegf = trx_rsegf_get(&mut mtr, rseg)?;
        let addr = match hdr {
            Some(a) => a,
            None => get_log_from_hist(flst_get_last(mtr.page(rsegf.b), rsegf.at(TRX_RSEG_HISTORY).o)),
        };
        if addr.is_null() {
            return Ok(());
        }
        let page = trx_undo_page_get(&mut mtr, rseg.space_id, addr.page, RW_X_LATCH)?;
        let log = page.at(addr.boffset);
        let trx_no = mtr.read_8(log.at(TRX_UNDO_TRX_NO));
        if trx_no >= limit.trx_no {
            if trx_no == limit.trx_no && rseg.space_id == limit.undo_rseg_space {
                // The latches of the header page go first: the function has mini-transactions of its own.
                drop(mtr);
                trx_undo_truncate_start(rseg, &mut inner, addr.page, addr.boffset, limit.undo_no)?;
            }
            return Ok(());
        }
        hdr = Some(get_log_from_hist(flst_get_prev_addr(
            mtr.page(log.b),
            log.o + TRX_UNDO_HISTORY_NODE,
        )));
        if mtr.read_2(page.at(TRX_UNDO_SEG_HDR + TRX_UNDO_STATE)) == TRX_UNDO_TO_PURGE
            && mtr.read_2(log.at(TRX_UNDO_NEXT_LOG)) == 0
        {
            drop(mtr);
            free_segment(rseg, &mut inner, addr)?;
        } else {
            remove_log_hdr(&mut mtr, rsegf, log)?;
        }
    }
}

/// `trx_purge_free_segment`: the segment of an undo log that is the last of its segment, page by page. The header goes in
/// one mini-transaction with the log's place in the history.
fn free_segment(rseg: &trx_rseg_t, inner: &mut trx_rseg_inner, addr: fil_addr_t) -> DbResult<()> {
    let mut marked = rseg.is_temporary();
    loop {
        let mut mtr = mtr_t::start_for(rseg.is_temporary());
        let rsegf = trx_rsegf_get(&mut mtr, rseg)?;
        let page = trx_undo_page_get(&mut mtr, rseg.space_id, addr.page, RW_X_LATCH)?;
        let log = page.at(addr.boffset);
        if !marked {
            // Should the server stop before the end, purge does not follow the log's records, which are gone.
            marked = true;
            mtr.write_2(log.at(TRX_UNDO_DEL_MARKS), 0);
        }
        let seg = fseg_header_read(mtr.page(page.b), TRX_UNDO_SEG_HDR + TRX_UNDO_FSEG_HEADER);
        if !fseg_free_step_not_header(&mut mtr, seg, addr.page)? {
            continue;
        }
        let seg_size = flst_get_len(mtr.page(page.b), TRX_UNDO_SEG_HDR + TRX_UNDO_PAGE_LIST);
        remove_log_hdr(&mut mtr, rsegf, log)?;
        while !fseg_free_step(&mut mtr, seg)? {}
        let size = mtr.read_4(rsegf.at(TRX_RSEG_HISTORY_SIZE));
        mtr.write_4(rsegf.at(TRX_RSEG_HISTORY_SIZE), size - seg_size);
        inner.curr_size -= seg_size;
        return Ok(());
    }
}

/// `srv_purge_coordinator_thread`. Stops when it is dropped.
pub struct srv_purge_thread {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl srv_purge_thread {
    pub fn start() -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let run = move || {
            while !s.load(Acquire) {
                let sys = purge_sys();
                match sys.purge() {
                    Ok(0) => {
                        let millis = if sys.undo_space_waits.load(Relaxed) { 50 } else { 1000 };
                        sys.wake.wait_for(Duration::from_millis(millis));
                    }
                    Ok(_) => (),
                    Err(e) => panic!("purge: {e}"),
                }
            }
        };
        let thread = std::thread::Builder::new()
            .name("ib_srv_purge".into())
            .spawn(|| ib_thread(|| psi::run_thread("thread/innodb/srv_purge_thread", run)))?;
        Ok(srv_purge_thread {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for srv_purge_thread {
    fn drop(&mut self) {
        self.stop.store(true, Release);
        purge_sys().wake.set();
        let _ = self.thread.take().map(JoinHandle::join);
    }
}
