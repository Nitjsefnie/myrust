// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/myisam/mi_update.cc.

//! Changing the last row read.

use crate::myisamdef::*;
use errors::HaError;
use handler::*;

impl MiInfo {
    /// `compare_record`
    pub fn compare_record(&mut self, s: &MyisamShare, record: &Record) -> HaResult<()> {
        if s.options & HA_OPTION_PACK_RECORD != 0 {
            self.cmp_dynamic_record(s, record)
        } else {
            self.cmp_static_record(s, record)
        }
    }

    /// `mi_update`
    pub fn mi_update(&mut self, oldrec: &Record, newrec: &Record) -> HaResult<()> {
        self.sync_status();
        let s = self.s.clone();
        if self.update & HA_STATE_AKTIV == 0 {
            return Err(HaError::KEY_NOT_FOUND);
        }
        if s.options & HA_OPTION_READ_ONLY_DATA != 0 {
            return Err(HaError(libc::EACCES));
        }
        if self.state.key_file_length.get() >= s.base.margin_key_file_length {
            return Err(HaError::INDEX_FILE_FULL);
        }
        let pos = self.lastpos;
        self.readinfo_for_write(&s)?;
        let mut old_checksum = 0;
        if s.has_checksum {
            old_checksum = s.calc_checksum(oldrec);
            self.checksum = old_checksum;
        }
        let compared = self
            .compare_record(&s, oldrec)
            .and_then(|()| self.mark_file_changed(&s));
        if let Err(e) = compared {
            return Err(self.update_failed(&s, e));
        }
        let mut new_key = std::mem::take(&mut self.lastkey2);
        let mut key_changed = 0;
        // The keys that differ, and the one at which it stopped.
        let (mut changed, mut keynr) = (0_u64, 0);
        let updated = self.update_keys_and_row(
            &s,
            oldrec,
            newrec,
            pos,
            &mut new_key,
            (&mut changed, &mut keynr, &mut key_changed),
        );
        if let Err(e) = updated {
            if changed != 0 {
                key_changed |= HA_STATE_CHANGED;
            }
            if matches!(
                e,
                HaError::FOUND_DUPP_KEY | HaError::RECORD_FILE_FULL | HaError::NULL_IN_SPATIAL | HaError::OUT_OF_MEM
            ) {
                self.errkey = keynr as i32;
                self.undo_update(&s, oldrec, newrec, pos, &mut new_key, changed, keynr);
            } else {
                self.crashed_now(("mi_update.cc", 233));
            }
            self.lastkey2 = new_key;
            self.update = HA_STATE_CHANGED | HA_STATE_AKTIV | HA_STATE_ROW_CHANGED | key_changed;
            return Err(self.update_failed(&s, e));
        }
        self.lastkey2 = new_key;
        if s.base.auto_key != 0 && changed & 1 << (s.base.auto_key - 1) != 0 {
            let auto = &s.state.auto_increment;
            auto.set(auto.get().max(s.retrieve_auto_increment(newrec)));
        }
        if s.has_checksum {
            self.state.checksum.add(self.checksum.wrapping_sub(old_checksum));
        }
        self.update = HA_STATE_CHANGED | HA_STATE_ROW_CHANGED | HA_STATE_AKTIV | key_changed;
        self.writeinfo(&s);
        Ok(())
    }

    fn update_failed(&mut self, s: &MyisamShare, error: HaError) -> HaError {
        self.writeinfo(s);
        if error == HaError::KEY_NOT_FOUND {
            self.crashed()
        } else {
            error
        }
    }

    fn update_keys_and_row(
        &mut self,
        s: &MyisamShare,
        oldrec: &Record,
        newrec: &Record,
        pos: u64,
        new_key: &mut [u8],
        (changed, keynr, key_changed): (&mut u64, &mut usize, &mut u32),
    ) -> HaResult<()> {
        let mut old_key: KeyBuff = [0; MI_MAX_KEY_BUFF];
        for (i, keyinfo) in s.keyinfo.iter().enumerate() {
            *keynr = i;
            if !s.is_key_active(i) {
                continue;
            }
            let is_read = i as i32 == self.lastinx;
            if keyinfo.has(HA_FULLTEXT) {
                if s.ft_cmp(i, oldrec, newrec) {
                    *key_changed |= if is_read { HA_STATE_WRITTEN } else { 0 };
                    *changed |= 1 << i;
                    self.ft_update(s, i, &mut old_key, oldrec, newrec, pos)?;
                }
                continue;
            }
            let new_length = s.make_key(keyinfo, new_key, newrec, pos);
            let old_length = s.make_key(keyinfo, &mut old_key, oldrec, pos);
            if new_length != old_length || old_key[..new_length] != new_key[..new_length] {
                *key_changed |= if is_read { HA_STATE_WRITTEN } else { 0 };
                *changed |= 1 << i;
                keyinfo.version.add(1);
                self.ck_delete(s, i, &mut old_key, old_length)?;
                self.ck_insert(s, i, new_key, new_length)?;
            }
        }
        if *changed != 0 {
            *key_changed |= HA_STATE_CHANGED;
        }
        if s.has_checksum {
            self.checksum = s.calc_checksum(newrec);
            *key_changed |= HA_STATE_CHANGED;
        }
        let before = (
            self.state.data_file_length.get(),
            s.state.split.get(),
            s.state.dellink.get(),
        );
        if s.options & HA_OPTION_PACK_RECORD != 0 {
            self.update_dynamic_record(s, pos, newrec)?;
        } else {
            self.update_static_record(s, pos, newrec)?;
        }
        if before
            != (
                self.state.data_file_length.get(),
                s.state.split.get(),
                s.state.dellink.get(),
            )
        {
            *key_changed |= HA_STATE_CHANGED;
        }
        Ok(())
    }

    /// Takes the changed keys back, from `keynr` down. Of that one the new key is not there.
    #[allow(clippy::too_many_arguments)]
    fn undo_update(
        &mut self,
        s: &MyisamShare,
        oldrec: &Record,
        newrec: &Record,
        pos: u64,
        new_key: &mut [u8],
        changed: u64,
        keynr: usize,
    ) {
        let mut old_key: KeyBuff = [0; MI_MAX_KEY_BUFF];
        let mut is_first = true;
        for i in (0..=keynr).rev().filter(|i| changed & 1 << i != 0) {
            let keyinfo = &s.keyinfo[i];
            let with_new = !std::mem::take(&mut is_first);
            let mut undo = || {
                if keyinfo.has(HA_FULLTEXT) {
                    if with_new {
                        self.ft_del(s, i, new_key, newrec, pos)?;
                    }
                    return self.ft_add(s, i, &mut old_key, oldrec, pos);
                }
                let new_length = s.make_key(keyinfo, new_key, newrec, pos);
                let old_length = s.make_key(keyinfo, &mut old_key, oldrec, pos);
                if with_new {
                    self.ck_delete(s, i, new_key, new_length)?;
                }
                self.ck_insert(s, i, &mut old_key, old_length)
            };
            if undo().is_err() {
                break;
            }
        }
    }
}
