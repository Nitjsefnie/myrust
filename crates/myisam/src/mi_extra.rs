// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/myisam/mi_extra.cc, mi_info.cc, mi_keycache.cc, mi_preload.cc.

//! What an opening is told beside its reads and writes, what it tells of the table, and which key cache the table uses.

use crate::mf_keycache::{FlushType, KeyCache, multi_key_cache_set};
use crate::myisamdef::*;
use errors::HaError;
use handler::*;
use std::os::unix::fs::FileExt;
use std::sync::Arc;

impl MiInfo {
    /// `mi_extra`
    pub fn mi_extra(&mut self, function: HaExtra) -> HaResult<()> {
        self.sync_status();
        let s = self.s.clone();
        match function {
            HaExtra::ResetState => self.reset_position(),
            HaExtra::PrepareForUpdate if s.options & HA_OPTION_PACK_RECORD == 0 => {}
            HaExtra::PrepareForUpdate | HaExtra::NoReadcheck => self.opt_flag &= !READ_CHECK_USED,
            HaExtra::Keyread => {
                self.opt_flag |= REMEMBER_OLD_POS | KEY_READ_USED;
                self.save_lastkey.clear();
                self.save_lastkey
                    .extend_from_slice(&self.lastkey[..self.lastkey_length]);
                self.save_update = self.update;
                self.save_lastinx = self.lastinx;
                self.save_lastpos = self.lastpos;
                self.read_key_only = true;
            }
            HaExtra::NoKeyread => {
                if self.opt_flag & REMEMBER_OLD_POS != 0 {
                    self.lastkey_length = self.save_lastkey.len();
                    self.lastkey[..self.lastkey_length].copy_from_slice(&self.save_lastkey);
                    self.update = self.save_update | HA_STATE_WRITTEN;
                    self.lastinx = self.save_lastinx;
                    self.lastpos = self.save_lastpos;
                }
                self.read_key_only = false;
                self.opt_flag &= !(KEY_READ_USED | REMEMBER_OLD_POS);
            }
            HaExtra::ForceReopen | HaExtra::PrepareForDrop | HaExtra::PrepareForRename => s.last_version.set(0),
            HaExtra::Flush => return self.flush(&s),
            HaExtra::Normal => self.quick_mode = false,
            HaExtra::ChangeKeyToUnique => s.keyinfo.iter().for_each(|key| key.set_flag(key.flag() | HA_NOSAME)),
            HaExtra::ChangeKeyToDup => s.keyinfo.iter().for_each(|key| key.set_flag(key.flag() & !HA_NOSAME)),
            HaExtra::MarkAsLogTable => s.is_log_table.set(1),
            _ => {}
        }
        Ok(())
    }

    /// `HA_EXTRA_FLUSH`
    fn flush(&mut self, s: &MyisamShare) -> HaResult<()> {
        if s.temporary.get() == 0 {
            let _ = s.key_cache.read().flush_key_blocks(&s.kfile.read(), FlushType::Keep);
        }
        let _ = self.decrement_open_count();
        if s.not_flushed.get() != 0 {
            s.not_flushed.set(0);
            let synced = s.kfile.read().file.sync_all().and_then(|()| self.dfile.sync_all());
            if let Err(e) = synced {
                s.changed.set(1);
                self.crashed_now(("mi_extra.cc", 320));
                return Err(io_error(e));
            }
        }
        Ok(())
    }

    /// `HA_EXTRA_NO_KEYS`: the keys that are not unique are no longer kept, until ENABLE KEYS.
    pub fn no_keys(&mut self) -> HaResult<()> {
        self.sync_status();
        let s = self.s.clone();
        if self.lock_type == LockType::Unlock {
            return Err(HaError(1));
        }
        if s.state.key_map.get() == 0 {
            return Ok(());
        }
        for (i, key) in s.keyinfo.iter().enumerate() {
            if !key.has(HA_NOSAME) && s.base.auto_key != i + 1 {
                s.state.key_map.set(s.state.key_map.get() & !(1 << i));
                self.update |= HA_STATE_CHANGED;
            }
        }
        if s.changed.get() == 0 {
            s.state.changed.insert((STATE_CHANGED | STATE_NOT_ANALYZED).into());
            s.changed.set(1);
            if s.global_changed.get() == 0 {
                s.global_changed.set(1);
                s.state.open_count.add(1);
            }
        }
        self.update_status_now();
        s.state.write(&s.kfile.read().file, true)
    }

    /// `HA_EXTRA_RESET_STATE`
    fn reset_position(&mut self) {
        self.lastinx = 0;
        self.last_search_keypage = HA_OFFSET_ERROR;
        self.lastpos = HA_OFFSET_ERROR;
        self.page_changed = true;
        self.update = self.update & HA_STATE_CHANGED | HA_STATE_NEXT_FOUND | HA_STATE_PREV_FOUND;
    }

    /// `mi_reset`
    pub fn mi_reset(&mut self) {
        // A long blob does not keep its room.
        const KEPT: usize = 1 << 16;
        if self.rec_buff.len() > KEPT.max(self.s.base.pack_reclength * 2) {
            self.rec_buff.truncate(KEPT);
            self.rec_buff.shrink_to_fit();
        }
        self.opt_flag &= !(KEY_READ_USED | REMEMBER_OLD_POS);
        self.read_key_only = false;
        self.quick_mode = false;
        self.reset_position();
    }

    /// `mi_assign_to_key_cache`
    pub fn mi_assign_to_key_cache(&mut self, cache: &Arc<KeyCache>) -> HaResult<()> {
        let s = self.s.clone();
        let old = s.key_cache.read().clone();
        if Arc::ptr_eq(&old, cache) {
            return Ok(());
        }
        let kfile = s.kfile.read();
        let flushed = old.flush_key_blocks(&kfile, FlushType::Release).map_err(io_error);
        if flushed.is_err() {
            self.crashed_now(("mi_keycache.cc", 88));
        }
        let _ = cache.flush_key_blocks(&kfile, FlushType::Release);
        *s.key_cache.write() = cache.clone();
        multi_key_cache_set(&s.unique_file_name, cache);
        flushed
    }

    /// `mi_preload`: the index goes into the key cache, all of it or only the pages that lead to others.
    pub fn mi_preload(&mut self, key_map: u64, ignore_leaves: bool, buffer_size: usize) -> HaResult<()> {
        let s = self.s.clone();
        let end = s.state.state.key_file_length.get();
        let mut pos = s.base.keystart;
        if s.base.keys == 0 || key_map == 0 || end == pos {
            return Ok(());
        }
        let mut block_length = s.keyinfo[0].block_length;
        let cache = s.key_cache.read().clone();
        if !ignore_leaves {
            block_length = cache.block_size();
        } else if s.keyinfo.iter().any(|key| key.block_length != block_length) {
            return Err(HaError::NON_UNIQUE_BLOCK_SIZE);
        }
        let kfile = s.kfile.read();
        cache.flush_key_blocks(&kfile, FlushType::Release).map_err(io_error)?;
        let length = (buffer_size / block_length * block_length).max(block_length);
        let mut buff = vec![0; length];
        while pos < end {
            let buff = &mut buff[..length.min((end - pos) as usize)];
            kfile.file.read_exact_at(buff, pos).map_err(io_error)?;
            if ignore_leaves {
                for (i, page) in buff.chunks(block_length).enumerate() {
                    if s.test_if_nod(page) != 0 {
                        cache
                            .insert(&kfile, pos + (i * block_length) as u64, page)
                            .map_err(io_error)?;
                    }
                }
            } else {
                cache.insert(&kfile, pos, buff).map_err(io_error)?;
            }
            pos += buff.len() as u64;
        }
        Ok(())
    }
}
