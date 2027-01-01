// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/myisam/mi_locking.cc, storage/myisam/mi_close.cc.

//! What happens to the head of the .MYI when a statement begins and ends, and what an opening sees of the rows while others add some.

use crate::mf_keycache::FlushType;
use crate::mi_open::MYISAM_OPEN_LIST;
use crate::myisamdef::*;
use error_log::{ERROR_LEVEL, log_err};
use errors::HaError;
use handler::*;
use session::GLOBAL;
use std::os::unix::fs::FileExt;
use std::sync::Arc;

/// Where `open_count` and `changed` stand in the .MYI.
const OPEN_COUNT_POS: u64 = 24;

/// `mi_get_status` and the like: the hooks of the lock on the table.
#[derive(Debug)]
pub struct StatusHooks(pub Arc<MiStateInfo>);

impl ThrLockStatus for StatusHooks {
    /// `mi_check_status`: there are holes, which a new row would take; with `concurrent_insert` ALWAYS it goes to the end while others read.
    fn check_status(&self) -> bool {
        let locks = &self.0.locks;
        self.0.dellink.get() != HA_OFFSET_ERROR
            && (GLOBAL.concurrent_insert.get() != 2 || locks.r_locks.get() == 0 || locks.w_locks.get() != 1)
    }

    fn get_status(&self) -> LockedStatus {
        let copy = MiStatusInfo::default();
        copy.copy_from(&self.0.state);
        Arc::new(copy)
    }

    fn update_status(&self, status: &LockedStatus) {
        if let Some(status) = status.downcast_ref::<MiStatusInfo>() {
            self.0.state.copy_from(status);
        }
    }
}

impl MiInfo {
    /// `mi_mark_crashed`; `place` is the file of the C++ and a line of it, as MySQL has them in its error log.
    #[cold]
    pub fn mark_crashed(&mut self, place: (&str, u32)) {
        self.s.mark_crashed();
        let intern = self.s.intern_lock.lock();
        let (file, line) = (format!("storage/myisam/{}", place.0), place.1);
        match self.thread_id {
            0 => log_err!(ERROR_LEVEL, errors::ER_MYISAM_CRASHED_ERROR_IN, &file, line),
            id => log_err!(ERROR_LEVEL, errors::ER_MYISAM_CRASHED_ERROR_IN_THREAD, id, &file, line),
        }
        for id in &intern.in_use {
            let text = format!("MySQL thread id {id}");
            log_err!(ERROR_LEVEL, errors::ER_MYISAM_CRASHED_ERROR, &text);
        }
    }

    /// `mi_print_error(HA_ERR_CRASHED)` with `mi_mark_crashed`
    #[cold]
    pub fn crashed_now(&mut self, place: (&str, u32)) {
        let _ = self.crashed();
        self.mark_crashed(place);
    }

    /// The state goes to the file.
    pub fn write_state(&mut self) -> HaResult<()> {
        let s = self.s.clone();
        let state = &s.state;
        state.process.set(s.this_process);
        s.last_process.set(s.this_process);
        state.unique.set(self.this_unique);
        self.last_unique = self.this_unique;
        self.this_loop += 1;
        state.update_count.set(self.this_loop);
        self.last_loop = self.this_loop;
        state.write(&s.kfile.read().file, false)
    }

    /// `mi_lock_database`
    pub fn mi_lock_database(&mut self, lock_type: LockType) -> HaResult<()> {
        let s = self.s.clone();
        if s.options & HA_OPTION_READ_ONLY_DATA != 0 || self.lock_type == lock_type {
            return Ok(());
        }
        let locks = &s.state.locks;
        let mut intern = s.intern_lock.lock();
        if lock_type == LockType::Extra {
            locks.w_locks.add(1);
            locks.tot_locks.add(1);
            self.lock_type = lock_type;
            intern.in_use.push(self.thread_id);
            return Ok(());
        }
        let old = self.lock_type;
        match lock_type {
            LockType::Unlock => {
                let count = if old == LockType::Read {
                    &locks.r_locks
                } else {
                    &locks.w_locks
                };
                count.set(count.get() - 1);
                locks.tot_locks.set(locks.tot_locks.get() - 1);
                let is_last = count.get() == 0;
                self.lock_type = LockType::Unlock;
                if let Some(i) = intern.in_use.iter().position(|&id| id == self.thread_id) {
                    intern.in_use.swap_remove(i);
                }
                drop(intern);
                let mut result = Ok(());
                let no_writer = locks.w_locks.get() == 0;
                if old == LockType::Write && no_writer && s.delay_key_write.get() == 0 {
                    let flushed = s.key_cache.read().flush_key_blocks(&s.kfile.read(), FlushType::Keep);
                    if let Err(e) = flushed {
                        result = Err(io_error(e));
                        self.crashed_now(("mi_locking.cc", 86));
                    }
                }
                if is_last && s.changed.get() != 0 && no_writer {
                    if let Err(e) = self.write_state() {
                        result = Err(e);
                    }
                    s.changed.set(0);
                    if GLOBAL.flush.get() {
                        let synced = s.kfile.read().file.sync_all().and_then(|()| self.dfile.sync_all());
                        if let Err(e) = synced {
                            result = Err(io_error(e));
                        }
                    } else {
                        s.not_flushed.set(1);
                    }
                    if result.is_err() {
                        self.crashed_now(("mi_locking.cc", 128));
                    }
                }
                return result;
            }
            LockType::Read if old == LockType::Write => {
                locks.w_locks.set(locks.w_locks.get() - 1);
                locks.r_locks.add(1);
            }
            LockType::Write if old == LockType::Read && locks.r_locks.get() == 1 => {
                locks.r_locks.set(0);
                locks.w_locks.add(1);
            }
            _ => {
                self.test_if_changed(&s);
                let count = if lock_type == LockType::Read {
                    &locks.r_locks
                } else {
                    &locks.w_locks
                };
                count.add(1);
                locks.tot_locks.add(1);
                intern.in_use.push(self.thread_id);
            }
        }
        self.lock_type = lock_type;
        Ok(())
    }

    /// `_mi_readinfo` for a write: a lock for reading is not enough.
    pub fn readinfo_for_write(&mut self, s: &MyisamShare) -> HaResult<()> {
        match self.lock_type {
            LockType::Unlock => {
                self.test_if_changed(s);
                Ok(())
            }
            LockType::Read => Err(HaError(libc::EACCES)),
            _ => Ok(()),
        }
    }

    /// `_mi_readinfo` for a read.
    #[inline]
    pub fn readinfo(&mut self, s: &MyisamShare) {
        if self.lock_type == LockType::Unlock {
            self.test_if_changed(s);
        }
    }

    /// `_mi_writeinfo(WRITEINFO_UPDATE_KEYFILE)`: the head is written when the last lock goes.
    pub fn writeinfo(&mut self, s: &MyisamShare) {
        if s.state.locks.tot_locks.get() == 0 {
            let _ = self.write_state();
        } else {
            s.changed.set(1);
        }
    }

    /// `_mi_test_if_changed`: another opening has written, or this one has since it read.
    pub fn test_if_changed(&mut self, s: &MyisamShare) -> bool {
        let state = &s.state;
        let (process, unique, count) = (state.process.get(), state.unique.get(), state.update_count.get());
        if process != s.last_process.get() || unique != self.last_unique || count != self.last_loop {
            if process != s.this_process {
                let _ = s.key_cache.read().flush_key_blocks(&s.kfile.read(), FlushType::Release);
            }
            s.last_process.set(process);
            self.last_unique = unique;
            self.last_loop = count;
            self.update |= HA_STATE_WRITTEN;
            return true;
        }
        self.update & HA_STATE_AKTIV == 0
            || self.update & (HA_STATE_WRITTEN | HA_STATE_DELETED | HA_STATE_KEY_CHANGED) != 0
    }

    /// `_mi_mark_file_changed`: until the table is closed its head says that it is in use.
    #[inline]
    pub fn mark_file_changed(&mut self, s: &MyisamShare) -> HaResult<()> {
        let state = &s.state;
        if state.changed.has(STATE_CHANGED.into()) && s.global_changed.get() != 0 {
            return Ok(());
        }
        (state.changed).insert((STATE_CHANGED | STATE_NOT_ANALYZED | STATE_NOT_OPTIMIZED_KEYS).into());
        if s.global_changed.get() == 0 {
            s.global_changed.set(1);
            state.open_count.add(1);
        }
        if s.temporary.get() == 0 {
            let [high, low] = (state.open_count.get() as u16).to_be_bytes();
            let kfile = s.kfile.read();
            kfile
                .file
                .write_all_at(&[high, low, 1], OPEN_COUNT_POS)
                .map_err(io_error)?;
        }
        Ok(())
    }

    /// `_mi_decrement_open_count`
    pub fn decrement_open_count(&mut self) -> HaResult<()> {
        let s = self.s.clone();
        if s.global_changed.get() == 0 {
            return Ok(());
        }
        s.global_changed.set(0);
        let old_lock = self.lock_type;
        let locked = self.mi_lock_database(LockType::Write);
        let mut written = Ok(());
        let open_count = &s.state.open_count;
        if open_count.get() > 0 {
            open_count.set(open_count.get() - 1);
            let bytes = (open_count.get() as u16).to_be_bytes();
            written = s
                .kfile
                .read()
                .file
                .write_all_at(&bytes, OPEN_COUNT_POS)
                .map_err(io_error);
        }
        locked?;
        self.mi_lock_database(old_lock)?;
        written
    }

    /// `mi_update_status`, called for a table that must be up to date at once.
    pub fn update_status_now(&mut self) {
        if !Arc::ptr_eq(&self.state, &self.s.state.state) {
            self.s.state.state.copy_from(&self.state);
        }
    }

    /// `mi_close_share`; says whether nobody has the table open any more.
    pub fn mi_close(&mut self) -> (HaResult<()>, bool) {
        let s = self.s.clone();
        let mut open = MYISAM_OPEN_LIST.lock();
        let mut result = Ok(());
        self.mi_end_bulk_insert();
        if self.lock_type == LockType::Extra {
            self.lock_type = LockType::Unlock;
        }
        if self.lock_type != LockType::Unlock {
            result = self.mi_lock_database(LockType::Unlock);
        }
        let last = {
            let mut intern = s.intern_lock.lock();
            intern.reopen -= 1;
            intern.reopen == 0
        };
        if last {
            let how = if s.temporary.get() != 0 {
                FlushType::IgnoreChanged
            } else {
                FlushType::Release
            };
            if let Err(e) = s.key_cache.read().flush_key_blocks(&s.kfile.read(), how) {
                result = Err(io_error(e));
            }
            if !s.read_only && s.is_crashed() {
                let _ = s.state.write(&s.kfile.read().file, false);
            }
            let _ = self.decrement_open_count();
            open.retain(|other| !Arc::ptr_eq(other, &s));
        }
        (result, last)
    }
}

/// `mi_panic(HA_PANIC_CLOSE)`: the server stops, and whoever has a table open never closes it.
pub fn mi_panic() {
    for s in std::mem::take(&mut *MYISAM_OPEN_LIST.lock()) {
        let kfile = s.kfile.read();
        let _ = s.key_cache.read().flush_key_blocks(&kfile, FlushType::Release);
        if s.global_changed.get() != 0 {
            s.global_changed.set(0);
            s.state.open_count.set(s.state.open_count.get().saturating_sub(1));
            let _ = s.state.write(&kfile.file, false);
        }
    }
}
