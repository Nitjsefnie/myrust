// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/trx/trx0rseg.cc, storage/innobase/include/trx0rseg.h,
// storage/innobase/include/trx0rseg.ic, storage/innobase/trx/trx0sys.cc.
//! Rollback segments: each has slots for the undo logs of transactions, and the history of what they left to purge.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::*};

use crate::db0err::*;
use crate::fil0fil::*;
use crate::fil0types::*;
use crate::fsp0fsp::*;
use crate::fsp0types::*;
use crate::fut0lst::*;
use crate::mach0data::*;
use crate::mtr0log::*;
use crate::mtr0mtr::*;
use crate::page0page::FSEG_HEADER_SIZE;
use crate::sync0rw::*;
use crate::sync0sync::*;
use crate::sync0types::*;
use crate::trx0sys::*;
use crate::trx0undo::*;
use crate::univ::*;

/// The newest undo log that has not been purged
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct last_log_t {
    pub page_no: page_no_t,
    pub offset: usize,
    pub trx_no: trx_id_t,
    pub del_marks: bool,
}

#[derive(Default)]
pub struct trx_rseg_inner {
    /// Pages of undo logs, the header and the history counted
    pub curr_size: page_no_t,
    pub insert_undo_cached: VecDeque<trx_undo_t>,
    pub update_undo_cached: VecDeque<trx_undo_t>,
    /// The oldest log in the history that purge has not begun with
    pub last: Option<last_log_t>,
}

pub struct trx_rseg_t {
    pub space_id: space_id_t,
    pub page_no: page_no_t,
    pub max_size: page_no_t,
    /// Transactions that have it: see [`rseg_ref_t`]
    pub trx_ref_count: AtomicUsize,
    pub inner: ib_mutex_t<trx_rseg_inner>,
}

/// A transaction's hold on its rollback segment. As long as there is one, the undo tablespace is not made anew.
pub struct rseg_ref_t(Arc<trx_rseg_t>);

impl rseg_ref_t {
    pub fn new(rseg: Arc<trx_rseg_t>) -> Self {
        rseg.trx_ref_count.fetch_add(1, AcqRel);
        rseg_ref_t(rseg)
    }
}

impl Clone for rseg_ref_t {
    fn clone(&self) -> Self {
        Self::new(self.0.clone())
    }
}

impl std::ops::Deref for rseg_ref_t {
    type Target = Arc<trx_rseg_t>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for rseg_ref_t {
    fn drop(&mut self) {
        self.0.trx_ref_count.fetch_sub(1, AcqRel);
    }
}

impl trx_rseg_t {
    pub fn is_temporary(&self) -> bool {
        fsp_is_system_temporary(self.space_id)
    }
}

/// `trx_rsegf_get`: the header of the rollback segment
pub fn trx_rsegf_get(mtr: &mut mtr_t, rseg: &trx_rseg_t) -> DbResult<ptr_t> {
    let b = mtr.page_get(page_id_t::new(rseg.space_id, rseg.page_no), RW_X_LATCH)?;
    Ok(ptr_t::new(b, TRX_RSEG))
}

pub fn trx_rsegf_set_nth_undo(mtr: &mut mtr_t, rsegf: ptr_t, n: usize, page_no: page_no_t) {
    mtr.write_4(rsegf.at(TRX_RSEG_UNDO_SLOTS + n * TRX_RSEG_SLOT_SIZE), page_no);
}

/// `trx_rseg_header_create`: a new rollback segment; its page goes into slot `slot` of its tablespace.
pub fn trx_rseg_header_create(mtr: &mut mtr_t, space_id: space_id_t, slot: usize) -> DbResult<page_no_t> {
    let b = fseg_create_general(mtr, space_id, None, TRX_RSEG + TRX_RSEG_FSEG_HEADER, false)?;
    let page_no = mtr.id(b).page_no;
    let rsegf = ptr_t::new(b, TRX_RSEG);
    mtr.write_4(rsegf.at(TRX_RSEG_MAX_SIZE), PAGE_NO_MAX - 1);
    mtr.write_4(rsegf.at(TRX_RSEG_HISTORY_SIZE), 0);
    flst_init(mtr, rsegf.at(TRX_RSEG_HISTORY));
    let n = trx_rseg_n_slots(srv_page_size());
    // All slots at once: the temporary tablespace gets its segments anew at each start.
    let (page, log) = mtr.page_mut(b);
    let (at, len) = (TRX_RSEG + TRX_RSEG_UNDO_SLOTS, n * TRX_RSEG_SLOT_SIZE);
    page[at..at + len].fill(0xFF);
    mlog_log_string(page, at, len, log);
    mtr.write_8(rsegf.at(TRX_RSEG_UNDO_SLOTS + n * TRX_RSEG_SLOT_SIZE), 0);
    if space_id == TRX_SYS_SPACE {
        let sys = mtr.page_get(page_id_t::new(TRX_SYS_SPACE, TRX_SYS_PAGE_NO), RW_X_LATCH)?;
        let o = ptr_t::new(sys, TRX_SYS + TRX_SYS_RSEGS + slot * TRX_SYS_RSEG_SLOT_SIZE);
        mtr.write_4(o.at(TRX_SYS_RSEG_SPACE), space_id);
        mtr.write_4(o.at(TRX_SYS_RSEG_PAGE_NO), page_no);
    } else if !fsp_is_system_temporary(space_id) {
        let array = mtr.page_get(page_id_t::new(space_id, FSP_RSEG_ARRAY_PAGE_NO), RW_X_LATCH)?;
        let o = RSEG_ARRAY_HEADER + RSEG_ARRAY_PAGES_OFFSET + slot * RSEG_ARRAY_SLOT_SIZE;
        mtr.write_4(ptr_t::new(array, o), page_no);
    }
    Ok(page_no)
}

/// `trx_rseg_array_create`: the page of an undo tablespace with the addresses of its rollback segments
pub fn trx_rseg_array_create(mtr: &mut mtr_t, space_id: space_id_t) -> DbResult<()> {
    let at = RSEG_ARRAY_HEADER + RSEG_ARRAY_FSEG_HEADER_OFFSET;
    let b = fseg_create_general(mtr, space_id, None, at, false)?;
    if mtr.id(b).page_no != FSP_RSEG_ARRAY_PAGE_NO {
        return Err(dberr_t::DB_ERROR);
    }
    mtr.write_2(ptr_t::new(b, FIL_PAGE_TYPE), FIL_PAGE_TYPE_RSEG_ARRAY as usize);
    let (page, log) = mtr.page_mut(b);
    let end = page.len() - FIL_PAGE_DATA_END;
    mach_write_to_4(page, RSEG_ARRAY_HEADER + RSEG_ARRAY_VERSION_OFFSET, RSEG_ARRAY_VERSION);
    mach_write_to_4(page, RSEG_ARRAY_HEADER + RSEG_ARRAY_SIZE_OFFSET, 0);
    page[RSEG_ARRAY_HEADER + RSEG_ARRAY_PAGES_OFFSET..end - RSEG_ARRAY_RESERVED_BYTES].fill(0xFF);
    mlog_log_string(page, RSEG_ARRAY_HEADER, end - RSEG_ARRAY_HEADER, log);
    const { assert!(RSEG_ARRAY_PAGES_OFFSET == 8 + FSEG_HEADER_SIZE) };
    Ok(())
}

/// `trx_rseg_mem_create`: reads a rollback segment with its undo logs. Logs that belong to transactions which had not
/// ended come back apart.
pub fn trx_rseg_mem_create(id: page_id_t) -> DbResult<(Arc<trx_rseg_t>, Vec<trx_undo_t>)> {
    let level = if fsp_is_system_temporary(id.space) {
        SYNC_TEMP_SPACE_RSEG
    } else {
        SYNC_UNDO_SPACE_RSEG
    };
    let mut mtr = mtr_t::start();
    let b = mtr.page_get(id, RW_S_LATCH)?;
    let page = mtr.page(b);
    let mut inner = trx_rseg_inner {
        curr_size: mach_read_from_4(page, TRX_RSEG + TRX_RSEG_HISTORY_SIZE) + 1,
        ..Default::default()
    };
    let max_size = mach_read_from_4(page, TRX_RSEG + TRX_RSEG_MAX_SIZE);
    let history = flst_get_len(page, TRX_RSEG + TRX_RSEG_HISTORY);
    let last = flst_get_last(page, TRX_RSEG + TRX_RSEG_HISTORY);
    let slots: Vec<_> = (0..trx_rseg_n_slots(page.len()))
        .map(|i| (i, trx_rsegf_get_nth_undo(page, i)))
        .filter(|s| s.1 != FIL_NULL)
        .collect();
    let mut active = Vec::new();
    for (slot, page_no) in slots {
        let undo = trx_undo_mem_init(&mut mtr, id.space, slot, page_no)?;
        inner.curr_size += undo.size;
        match (undo.state, undo.typ) {
            (TRX_UNDO_CACHED, TRX_UNDO_INSERT) => inner.insert_undo_cached.push_back(undo),
            (TRX_UNDO_CACHED, _) => inner.update_undo_cached.push_back(undo),
            _ => active.push(undo),
        }
    }
    if history > 0 {
        trx_sys().rseg_history_len.fetch_add(history as u64, Relaxed);
        let offset = last.boffset - TRX_UNDO_HISTORY_NODE;
        let b = mtr.page_get(page_id_t::new(id.space, last.page), RW_S_LATCH)?;
        let log = &mtr.page(b)[offset..];
        inner.last = Some(last_log_t {
            page_no: last.page,
            offset,
            trx_no: mach_read_from_8(log, TRX_UNDO_TRX_NO),
            del_marks: mach_read_from_2(log, TRX_UNDO_DEL_MARKS) != 0,
        });
    }
    let rseg = trx_rseg_t {
        space_id: id.space,
        page_no: id.page_no,
        max_size,
        trx_ref_count: AtomicUsize::new(0),
        inner: ib_mutex_t::new(level, inner),
    };
    Ok((Arc::new(rseg), active))
}

/// The pages of all rollback segments of a tablespace
pub fn trx_rsegs_of(space_id: space_id_t) -> DbResult<Vec<page_id_t>> {
    let pool = crate::buf0buf::buf_pool();
    if space_id == TRX_SYS_SPACE {
        let id = page_id_t::new(TRX_SYS_SPACE, TRX_SYS_PAGE_NO);
        let all = |p: &[u8]| (0..TRX_SYS_N_RSEGS).filter_map(|i| trx_sysf_rseg_get(p, i)).collect();
        return (&pool).with_page(id, all);
    }
    let pages = (&pool).with_page(page_id_t::new(space_id, FSP_RSEG_ARRAY_PAGE_NO), trx_rseg_array_read)?;
    let pages = pages.ok_or(dberr_t::DB_CORRUPTION)?;
    Ok(pages.into_iter().map(|p| page_id_t::new(space_id, p)).collect())
}
