// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/myisam/mi_page.cc.

//! Pages of the trees: reading and writing through the key cache, taking new ones and giving them back.

use crate::myisamdef::*;
use errors::HaError;
use handler::*;
use std::io;

impl MyisamShare {
    fn cache_read(&self, page: u64, buff: &mut [u8]) -> io::Result<()> {
        self.key_cache.read().read(&self.kfile.read(), page, buff)
    }

    fn cache_write(&self, page: u64, buff: &[u8], dont_write: bool) -> HaResult<()> {
        let written = self.key_cache.read().write(&self.kfile.read(), page, buff, dont_write);
        written.map_err(io_error)
    }
}

impl MiInfo {
    /// `_mi_fetch_keypage`
    pub fn fetch_keypage(&mut self, s: &MyisamShare, keyinfo: &MiKeydef, page: u64, buff: &mut [u8]) -> HaResult<()> {
        let buff = &mut buff[..keyinfo.block_length];
        if s.cache_read(page, buff).is_ok() {
            let used = mi_getint(buff);
            if (4..=keyinfo.block_length).contains(&used) {
                self.last_keypage = page;
                return Ok(());
            }
        }
        self.last_keypage = HA_OFFSET_ERROR;
        Err(self.crashed())
    }

    /// The same into `buff`, where the last search left its page.
    pub fn fetch_own_keypage(&mut self, s: &MyisamShare, keyinfo: &MiKeydef, page: u64) -> HaResult<()> {
        self.buff_used = true;
        let mut buff = std::mem::take(&mut self.buff);
        let result = self.fetch_keypage(s, keyinfo, page, &mut buff);
        self.buff = buff;
        result
    }

    /// `_mi_write_keypage`
    pub fn write_keypage(&mut self, s: &MyisamShare, keyinfo: &MiKeydef, page: u64, buff: &[u8]) -> HaResult<()> {
        let end = self.state.key_file_length.get();
        let mut length = keyinfo.block_length;
        if page < s.base.keystart || page + length as u64 > end || page & (MI_MIN_KEY_BLOCK_LENGTH as u64 - 1) != 0 {
            return Err(HaError(libc::EINVAL));
        }
        if length > IO_SIZE * 2 && end != page + length as u64 {
            length = mi_getint(buff).next_multiple_of(IO_SIZE);
        }
        let later = self.lock_type != LockType::Unlock || s.delay_key_write.get() != 0;
        s.cache_write(page, &buff[..length], later)
    }

    /// `_mi_dispose`: the page goes to the front of the free ones.
    pub fn dispose(&mut self, s: &MyisamShare, keyinfo: &MiKeydef, page: u64) -> HaResult<()> {
        let free = &s.state.key_del[keyinfo.block_size_index];
        let old = free.get();
        free.set(page);
        s.state.changed.insert(STATE_NOT_SORTED_PAGES.into());
        s.cache_write(page, &old.to_be_bytes(), self.lock_type != LockType::Unlock)
    }

    /// `_mi_new`
    pub fn new_page(&mut self, s: &MyisamShare, keyinfo: &MiKeydef) -> HaResult<u64> {
        let free = &s.state.key_del[keyinfo.block_size_index];
        let mut page = free.get();
        if page == HA_OFFSET_ERROR {
            page = self.state.key_file_length.get();
            if page >= s.base.max_key_file_length - keyinfo.block_length as u64 {
                return Err(HaError::INDEX_FILE_FULL);
            }
            self.state.key_file_length.add(keyinfo.block_length as u64);
        } else {
            let mut next = [0; 8];
            s.cache_read(page, &mut next).map_err(io_error)?;
            free.set(u64::from_be_bytes(next));
        }
        s.state.changed.insert(STATE_NOT_SORTED_PAGES.into());
        Ok(page)
    }
}
