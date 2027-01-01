// Copyright (c) 2012, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/sync/sync0debug.cc.
//! Debug builds check that no thread takes latches in an order that could end in a deadlock. Each thread keeps the
//! list of what it holds.

use std::cell::RefCell;

use crate::sync0types::*;

thread_local! {
    static LATCHES: RefCell<Vec<(usize, latch_level_t)>> = const { RefCell::new(Vec::new()) };
}

fn crash(latches: &[(usize, latch_level_t)], level: latch_level_t) -> ! {
    let held: Vec<_> = latches.iter().map(|l| l.1).collect();
    panic!("latch order: {level:?} asked for while holding {held:?}");
}

/// `sync_array_print_long_waits`: the wait for a latch that lasted so long that it cannot end.
#[cold]
pub fn sync_long_wait(level: latch_level_t, lock_word: i32) -> ! {
    let held: Vec<_> = LATCHES.with_borrow(|l| l.iter().map(|l| l.1).collect());
    let at = std::backtrace::Backtrace::force_capture();
    panic!("a long semaphore wait for {level:?}, lock word {lock_word:#x}, while holding {held:?}\n{at}");
}

/// `LatchDebug::check_order`
fn check_order(latches: &[(usize, latch_level_t)], level: latch_level_t) {
    let held = |l| latches.iter().any(|x| x.1 == l);
    let lowest = latches.iter().map(|x| x.1).min();
    let ok = match level {
        SYNC_NO_ORDER_CHECK | SYNC_EXTERN_STORAGE | SYNC_TREE_NODE_FROM_HASH => true,
        SYNC_TRX => lowest.is_none_or(|l| l > level) || lowest == Some(level) && held(SYNC_LOCK_SYS_GLOBAL),
        SYNC_FIL_SHARD
        | SYNC_DBLWR
        | SYNC_BUF_CHUNKS
        | SYNC_BUF_FLUSH_LIST
        | SYNC_BUF_LRU_LIST
        | SYNC_BUF_FREE_LIST
        | SYNC_BUF_ZIP_FREE
        | SYNC_BUF_ZIP_HASH
        | SYNC_BUF_FLUSH_STATE
        | SYNC_RSEG_ARRAY_HEADER
        | SYNC_LOCK_SYS_GLOBAL
        | SYNC_LOCK_SYS_SHARDED
        | SYNC_BUF_PAGE_HASH
        | SYNC_BUF_BLOCK
        | SYNC_FSP
        | SYNC_SEARCH_SYS => lowest.is_none_or(|l| l >= level),
        SYNC_IBUF_BITMAP => lowest.is_none_or(|l| l > level || held(SYNC_IBUF_BITMAP_MUTEX) && l == level),
        SYNC_FSP_PAGE | SYNC_IBUF_TREE_NODE_NEW => held(SYNC_FSP),
        SYNC_TRX_UNDO_PAGE => {
            held(SYNC_TRX_UNDO)
                || held(SYNC_TEMP_SPACE_RSEG)
                || held(SYNC_UNDO_SPACE_RSEG)
                || lowest.is_none_or(|l| l >= level)
        }
        SYNC_RSEG_HEADER => held(SYNC_TEMP_SPACE_RSEG) || held(SYNC_UNDO_SPACE_RSEG),
        SYNC_RSEG_HEADER_NEW | SYNC_TREE_NODE_NEW => held(SYNC_FSP_PAGE),
        SYNC_TREE_NODE => held(SYNC_INDEX_TREE) || held(SYNC_DICT_OPERATION) || lowest.is_none_or(|l| l >= level),
        SYNC_INDEX_TREE => lowest.is_none_or(|l| l >= SYNC_TREE_NODE),
        SYNC_IBUF_TREE_NODE => held(SYNC_IBUF_INDEX_TREE) || lowest.is_none_or(|l| l >= level),
        SYNC_IBUF_INDEX_TREE => lowest.is_none_or(|l| l >= SYNC_IBUF_TREE_NODE),
        SYNC_IBUF_PESS_INSERT_MUTEX | SYNC_IBUF_HEADER => lowest.is_none_or(|l| l >= SYNC_FSP),
        SYNC_PERSIST_DIRTY_TABLES | SYNC_PERSIST_AUTOINC => lowest.is_none_or(|l| l > SYNC_IBUF_MUTEX),
        _ => lowest.is_none_or(|l| l > level),
    };
    if !ok {
        crash(latches, level);
    }
}

/// `sync_check_lock_validate`, `sync_check_lock_granted`
#[inline]
pub fn sync_check_lock(latch: usize, level: latch_level_t) {
    if cfg!(debug_assertions) && level != SYNC_LEVEL_VARYING {
        LATCHES.with_borrow_mut(|l| {
            check_order(l, level);
            l.push((latch, level));
        });
    }
}

/// A latch the thread has already, taken once more, or one that was only tried: no order applies.
#[inline]
pub fn sync_check_relock(latch: usize, level: latch_level_t) {
    if cfg!(debug_assertions) && level != SYNC_LEVEL_VARYING {
        LATCHES.with_borrow_mut(|l| l.push((latch, level)));
    }
}

/// `sync_check_unlock`
#[inline]
pub fn sync_check_unlock(latch: usize) {
    if cfg!(debug_assertions) {
        LATCHES.with_borrow_mut(|l| {
            if let Some(i) = l.iter().rposition(|x| x.0 == latch) {
                l.remove(i);
            }
        });
    }
}

/// `sync_check_find`: whether the thread holds a latch of that level; always true in release builds.
pub fn sync_check_find(level: latch_level_t) -> bool {
    !cfg!(debug_assertions) || LATCHES.with_borrow(|l| l.iter().any(|x| x.1 == level))
}

/// `sync_check_iterate(sync_check(...))`: that the thread holds no latch at all, before it may sleep.
pub fn sync_check_none() {
    if cfg!(debug_assertions) {
        LATCHES.with_borrow(|l| {
            if !l.is_empty() {
                let held: Vec<_> = l.iter().map(|x| x.1).collect();
                panic!("latches held where none may be: {held:?}");
            }
        });
    }
}
