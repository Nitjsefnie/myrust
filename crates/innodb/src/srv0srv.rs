// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/srv/srv0srv.cc, storage/innobase/include/srv0srv.h.
//! `innodb_read_only` and `innodb_force_recovery`

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};

/// Each leaves out what the smaller ones do.
pub const SRV_FORCE_IGNORE_CORRUPT: u32 = 1;
pub const SRV_FORCE_NO_BACKGROUND: u32 = 2;
pub const SRV_FORCE_NO_TRX_UNDO: u32 = 3;
pub const SRV_FORCE_NO_IBUF_MERGE: u32 = 4;
pub const SRV_FORCE_NO_UNDO_LOG_SCAN: u32 = 5;
pub const SRV_FORCE_NO_LOG_REDO: u32 = 6;

static READ_ONLY: AtomicBool = AtomicBool::new(false);
static FORCE_RECOVERY: AtomicU32 = AtomicU32::new(0);

/// Before [`crate::srv0start::srv_start`]. Without the redo log nothing can be written.
pub fn srv_set_modes(read_only: bool, force_recovery: u32) {
    FORCE_RECOVERY.store(force_recovery, Relaxed);
    READ_ONLY.store(read_only || force_recovery == SRV_FORCE_NO_LOG_REDO, Relaxed);
}

#[inline]
pub fn srv_read_only_mode() -> bool {
    READ_ONLY.load(Relaxed)
}

#[inline]
pub fn srv_force_recovery() -> u32 {
    FORCE_RECOVERY.load(Relaxed)
}

/// Statements change nothing; the engine may.
#[inline]
pub fn high_level_read_only() -> bool {
    srv_read_only_mode() || srv_force_recovery() > SRV_FORCE_NO_TRX_UNDO
}
