// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/mf_keycache.cc, mysys/mf_keycaches.cc, include/keycache.h.

//! Key caches: blocks of .MYI files in memory, and the changed ones until their file is flushed.
//!
//! shortcut: a block is read and written under the lock of the cache, where MySQL gives the lock back; worth doing when many sessions wait for disks.

use session::GLOBAL;
use session::keycaches::{DEFAULT_KEY_CACHE, KEY_CACHE_VARIABLES, key_cache_parameter};
use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use parking_lot::{Mutex, RwLock};

/// `null`
const NIL: u32 = u32::MAX;
/// `CHANGED_BLOCKS_HASH`
const FILE_LISTS: usize = 128;

/// `sizeof(BLOCK_LINK)`, `sizeof(HASH_LINK)` and that of a pointer: a cache has as many blocks as fit beside them.
const SIZEOF_BLOCK_LINK: u64 = 112;
const SIZEOF_HASH_LINK: u64 = 48;
const SIZEOF_POINTER: u64 = 8;

/// A .MYI that is open. Its number names it in the caches.
#[derive(Debug)]
pub struct KeyFile {
    pub file: File,
    id: u64,
}

impl KeyFile {
    pub fn new(file: File) -> Arc<KeyFile> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Relaxed);
        Arc::new(KeyFile { file, id })
    }
}

/// `flush_type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlushType {
    /// The blocks stay in the cache.
    Keep,
    Release,
    /// What was changed is given up.
    IgnoreChanged,
}

/// `BLOCK_LINK`, with its `HASH_LINK`
#[derive(Debug)]
struct Block {
    file: Option<Arc<KeyFile>>,
    diskpos: u64,
    buffer: Box<[u8]>,
    /// The changed bytes start here.
    offset: usize,
    length: usize,
    changed: bool,
    hash_next: u32,
    /// In the order of use; `next_used` also links the free ones.
    prev_used: u32,
    next_used: u32,
    prev_changed: u32,
    next_changed: u32,
}

/// What `SHOW STATUS LIKE 'Key%'` tells.
#[derive(Clone, Copy, Debug, Default)]
pub struct KeyCacheStatus {
    pub blocks_used: u64,
    pub blocks_unused: u64,
    pub global_blocks_changed: u64,
    pub global_cache_w_requests: u64,
    pub global_cache_write: u64,
    pub global_cache_r_requests: u64,
    pub global_cache_read: u64,
}

#[derive(Debug, Default)]
struct Cache {
    /// `param_…`, in the order of `KEY_CACHE_VARIABLES`.
    param: [u64; 4],
    block_size: usize,
    /// 0: the cache is off.
    disk_blocks: usize,
    blocks: Vec<Block>,
    hash_root: Vec<u32>,
    free_block_list: u32,
    /// The block whose last use is longest ago, and the one used last.
    used_first: u32,
    used_last: u32,
    /// The changed blocks of each file, and behind them the others.
    lists: Vec<u32>,
    status: KeyCacheStatus,
}

/// `KEY_CACHE`
#[derive(Debug, Default)]
pub struct KeyCache {
    name: String,
    cache: Mutex<Cache>,
}

impl Cache {
    /// `init_key_cache`
    fn init(&mut self, param: [u64; 4]) {
        let [use_mem, block_size, ..] = param;
        self.param = param;
        self.block_size = block_size as usize;
        let align = |n: u64| n.next_multiple_of(8);
        let mut blocks =
            use_mem / (SIZEOF_BLOCK_LINK + 2 * SIZEOF_HASH_LINK + SIZEOF_POINTER * 5 / 4 + block_size.max(1));
        self.hash_root.clear();
        if blocks >= 8 {
            let mut hash_entries = blocks.next_power_of_two() << 1;
            if hash_entries < blocks * 5 / 4 {
                hash_entries <<= 1;
            }
            let hash_links = align(2 * blocks * SIZEOF_HASH_LINK) + align(SIZEOF_POINTER * hash_entries);
            while align(blocks * SIZEOF_BLOCK_LINK) + hash_links + blocks * block_size > use_mem {
                blocks -= 1;
            }
            self.hash_root.resize(hash_entries as usize, NIL);
        } else {
            blocks = 0;
        }
        self.disk_blocks = blocks as usize;
        self.blocks = Vec::new();
        (self.free_block_list, self.used_first, self.used_last) = (NIL, NIL, NIL);
        self.lists = vec![NIL; 2 * FILE_LISTS];
        self.status.blocks_used = 0;
        self.status.blocks_unused = blocks;
        self.status.global_blocks_changed = 0;
    }

    #[inline]
    fn hash(&self, file: &KeyFile, filepos: u64) -> usize {
        (filepos / self.block_size as u64 + file.id) as usize & (self.hash_root.len() - 1)
    }

    #[inline]
    fn at(&mut self, block: u32) -> &mut Block {
        &mut self.blocks[block as usize]
    }

    fn unlink_used(&mut self, block: u32) {
        let (prev, next) = (self.at(block).prev_used, self.at(block).next_used);
        match prev {
            NIL => self.used_first = next,
            _ => self.at(prev).next_used = next,
        }
        match next {
            NIL => self.used_last = prev,
            _ => self.at(next).prev_used = prev,
        }
    }

    fn link_used(&mut self, block: u32) {
        let last = self.used_last;
        (self.at(block).prev_used, self.at(block).next_used) = (last, NIL);
        match last {
            NIL => self.used_first = block,
            _ => self.at(last).next_used = block,
        }
        self.used_last = block;
    }

    fn list_of(&self, block: u32) -> usize {
        let block = &self.blocks[block as usize];
        let id = block.file.as_ref().map_or(0, |f| f.id) as usize % FILE_LISTS;
        if block.changed { id } else { id + FILE_LISTS }
    }

    /// `link_changed`, `link_to_file_list`
    fn link_file(&mut self, block: u32) {
        let list = self.list_of(block);
        let next = std::mem::replace(&mut self.lists[list], block);
        (self.at(block).prev_changed, self.at(block).next_changed) = (NIL, next);
        if next != NIL {
            self.at(next).prev_changed = block;
        }
        self.status.global_blocks_changed += u64::from(self.at(block).changed);
    }

    /// `unlink_changed`
    fn unlink_file(&mut self, block: u32) {
        let (prev, next) = (self.at(block).prev_changed, self.at(block).next_changed);
        match prev {
            NIL => {
                let list = self.list_of(block);
                self.lists[list] = next;
            }
            _ => self.at(prev).next_changed = next,
        }
        if next != NIL {
            self.at(next).prev_changed = prev;
        }
        self.status.global_blocks_changed -= u64::from(self.at(block).changed);
    }

    fn set_changed(&mut self, block: u32, changed: bool) {
        if self.at(block).changed != changed {
            self.unlink_file(block);
            self.at(block).changed = changed;
            self.link_file(block);
        }
    }

    fn unlink_hash(&mut self, block: u32) {
        let file = self.at(block).file.clone().expect("a block in use has a file");
        let hash = self.hash(&file, self.blocks[block as usize].diskpos);
        let next = self.at(block).hash_next;
        let mut link = self.hash_root[hash];
        if link == block {
            self.hash_root[hash] = next;
            return;
        }
        while self.at(link).hash_next != block {
            link = self.at(link).hash_next;
        }
        self.at(link).hash_next = next;
    }

    /// Writes what was changed of a block.
    fn write_block(&mut self, block: u32) -> io::Result<()> {
        self.status.global_cache_write += 1;
        let block = self.at(block);
        let file = block.file.as_ref().expect("a changed block has a file");
        let changed = &block.buffer[block.offset..block.length];
        file.file.write_all_at(changed, block.diskpos + block.offset as u64)
    }

    /// `free_block`
    fn free_block(&mut self, block: u32) {
        self.unlink_used(block);
        self.unlink_file(block);
        self.unlink_hash(block);
        let free = self.free_block_list;
        let freed = self.at(block);
        (freed.file, freed.changed, freed.next_used) = (None, false, free);
        self.free_block_list = block;
        self.status.blocks_unused += 1;
    }

    /// `find_key_block`: the block of this place, and whether it has been read.
    fn find_key_block(&mut self, file: &Arc<KeyFile>, filepos: u64) -> io::Result<(u32, bool)> {
        let hash = self.hash(file, filepos);
        let mut block = self.hash_root[hash];
        while block != NIL {
            let b = &self.blocks[block as usize];
            if b.diskpos == filepos && b.file.as_ref().is_some_and(|f| f.id == file.id) {
                if self.used_last != block {
                    self.unlink_used(block);
                    self.link_used(block);
                }
                return Ok((block, true));
            }
            block = b.hash_next;
        }
        if self.free_block_list != NIL {
            block = self.free_block_list;
            self.free_block_list = self.at(block).next_used;
            self.status.blocks_unused -= 1;
        } else if self.blocks.len() < self.disk_blocks {
            block = self.blocks.len() as u32;
            self.blocks.push(Block {
                file: None,
                diskpos: 0,
                buffer: vec![0; self.block_size].into(),
                offset: 0,
                length: 0,
                changed: false,
                hash_next: NIL,
                prev_used: NIL,
                next_used: NIL,
                prev_changed: NIL,
                next_changed: NIL,
            });
            self.status.blocks_used += 1;
            self.status.blocks_unused -= 1;
        } else {
            block = self.used_first;
            if self.at(block).changed {
                self.write_block(block)?;
            }
            self.unlink_used(block);
            self.unlink_file(block);
            self.unlink_hash(block);
        }
        let next = std::mem::replace(&mut self.hash_root[hash], block);
        let offset = self.block_size;
        let b = self.at(block);
        (b.file, b.diskpos, b.changed) = (Some(file.clone()), filepos, false);
        (b.offset, b.length, b.hash_next) = (offset, 0, next);
        self.link_used(block);
        self.link_file(block);
        Ok((block, false))
    }

    /// `read_block`: as much as there is; less than `min_length` is an error.
    fn read_block(&mut self, file: &KeyFile, block: u32, read_length: usize, min_length: usize) -> io::Result<()> {
        self.status.global_cache_read += 1;
        let b = self.at(block);
        let mut length = 0;
        while length < read_length {
            match file
                .file
                .read_at(&mut b.buffer[length..read_length], b.diskpos + length as u64)
            {
                Ok(0) => break,
                Ok(n) => length += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        b.length = length;
        if length < min_length {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(())
    }

    /// `flush_key_blocks_int`
    fn flush(&mut self, file: &KeyFile, how: FlushType) -> io::Result<()> {
        let mut result = Ok(());
        if self.lists.is_empty() {
            return result;
        }
        let list = file.id as usize % FILE_LISTS;
        let blocks_of = |cache: &Cache, list: usize| {
            let mut found = Vec::new();
            let mut block = cache.lists[list];
            while block != NIL {
                let b = &cache.blocks[block as usize];
                if b.file.as_ref().is_some_and(|f| f.id == file.id) {
                    found.push(block);
                }
                block = b.next_changed;
            }
            found
        };
        let mut changed = blocks_of(self, list);
        changed.sort_unstable_by_key(|&b| self.blocks[b as usize].diskpos);
        for block in changed {
            if how != FlushType::IgnoreChanged
                && let Err(e) = self.write_block(block)
            {
                // The rest is still written, and the block is not kept for another attempt that fails the same way.
                result = Err(e);
            }
            self.set_changed(block, false);
        }
        if how != FlushType::Keep {
            for block in blocks_of(self, list + FILE_LISTS) {
                self.free_block(block);
            }
        }
        result
    }

    /// `flush_all_key_blocks`
    fn flush_all(&mut self) {
        for block in 0..self.blocks.len() as u32 {
            if self.at(block).changed {
                let _ = self.write_block(block);
                self.set_changed(block, false);
            }
        }
    }
}

impl KeyCache {
    fn new(name: &str) -> Arc<KeyCache> {
        let cache = KeyCache {
            name: name.into(),
            cache: Mutex::default(),
        };
        let param = cache.parameters();
        cache.cache.lock().init(param);
        Arc::new(cache)
    }

    pub fn is_default(&self) -> bool {
        self.name.is_empty()
    }

    /// What the variables say now.
    fn parameters(&self) -> [u64; 4] {
        if self.is_default() {
            return [
                GLOBAL.key_buffer_size.get(),
                GLOBAL.key_cache_block_size.get(),
                GLOBAL.key_cache_division_limit.get(),
                GLOBAL.key_cache_age_threshold.get(),
            ];
        }
        KEY_CACHE_VARIABLES.map(|variable| key_cache_parameter(&self.name, variable))
    }

    /// `resize_key_cache`, `change_key_cache_param`: what SET has changed since.
    pub fn sync(&self) {
        let param = self.parameters();
        let mut cache = self.cache.lock();
        if cache.param[..2] != param[..2] {
            cache.flush_all();
            cache.init(param);
        }
        cache.param = param;
    }

    pub fn status(&self) -> KeyCacheStatus {
        self.cache.lock().status
    }

    pub fn is_on(&self) -> bool {
        self.cache.lock().disk_blocks != 0
    }

    pub fn block_size(&self) -> usize {
        self.cache.lock().block_size
    }

    /// `reset_key_cache_counters`
    pub fn reset_counters(&self) {
        let status = &mut self.cache.lock().status;
        *status = KeyCacheStatus {
            blocks_used: status.blocks_used,
            blocks_unused: status.blocks_unused,
            ..KeyCacheStatus::default()
        };
    }

    /// `key_cache_read`
    pub fn read(&self, file: &Arc<KeyFile>, mut filepos: u64, mut buff: &mut [u8]) -> io::Result<()> {
        let mut cache = self.cache.lock();
        let cache = &mut *cache;
        if cache.disk_blocks == 0 {
            cache.status.global_cache_r_requests += 1;
            cache.status.global_cache_read += 1;
            return file.file.read_exact_at(buff, filepos);
        }
        let mut offset = (filepos % cache.block_size as u64) as usize;
        filepos -= offset as u64;
        while !buff.is_empty() {
            let read_length = buff.len().min(cache.block_size - offset);
            cache.status.global_cache_r_requests += 1;
            let (block, is_read) = cache.find_key_block(file, filepos)?;
            if !is_read && let Err(e) = cache.read_block(file, block, cache.block_size, read_length + offset) {
                cache.free_block(block);
                return Err(e);
            }
            let b = &cache.blocks[block as usize];
            if b.length < read_length + offset {
                cache.free_block(block);
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            let (piece, rest) = buff.split_at_mut(read_length);
            piece.copy_from_slice(&b.buffer[offset..offset + read_length]);
            buff = rest;
            filepos += cache.block_size as u64;
            offset = 0;
        }
        Ok(())
    }

    /// `key_cache_insert`: what was read elsewhere. Without room or cache it does nothing.
    pub fn insert(&self, file: &Arc<KeyFile>, mut filepos: u64, mut buff: &[u8]) -> io::Result<()> {
        let mut cache = self.cache.lock();
        let cache = &mut *cache;
        if cache.disk_blocks == 0 {
            return Ok(());
        }
        let mut offset = (filepos % cache.block_size as u64) as usize;
        filepos -= offset as u64;
        while !buff.is_empty() {
            let (piece, rest) = buff.split_at(buff.len().min(cache.block_size - offset));
            cache.status.global_cache_read += 1;
            cache.status.global_cache_r_requests += 1;
            let (block, is_read) = cache.find_key_block(file, filepos)?;
            if !is_read && piece.len() < cache.block_size {
                if let Err(e) = cache.read_block(file, block, cache.block_size, piece.len() + offset) {
                    cache.free_block(block);
                    return Err(e);
                }
            } else if !is_read {
                let b = cache.at(block);
                b.buffer.copy_from_slice(piece);
                b.length = piece.len();
            }
            buff = rest;
            filepos += cache.block_size as u64;
            offset = 0;
        }
        Ok(())
    }

    /// `key_cache_write`; with `dont_write` the file gets it later.
    pub fn write(&self, file: &Arc<KeyFile>, mut filepos: u64, mut buff: &[u8], dont_write: bool) -> io::Result<()> {
        let mut cache = self.cache.lock();
        let cache = &mut *cache;
        if !dont_write {
            cache.status.global_cache_w_requests += 1;
            cache.status.global_cache_write += 1;
            file.file.write_all_at(buff, filepos)?;
        }
        if cache.disk_blocks == 0 {
            if dont_write {
                cache.status.global_cache_w_requests += 1;
                cache.status.global_cache_write += 1;
                file.file.write_all_at(buff, filepos)?;
            }
            return Ok(());
        }
        let mut offset = (filepos % cache.block_size as u64) as usize;
        filepos -= offset as u64;
        while !buff.is_empty() {
            let (piece, rest) = buff.split_at(buff.len().min(cache.block_size - offset));
            let end = offset + piece.len();
            cache.status.global_cache_w_requests += 1;
            let (block, is_read) = cache.find_key_block(file, filepos)?;
            if !is_read && (offset > 0 || end < cache.block_size) {
                let read_length = if end >= cache.block_size {
                    offset
                } else {
                    cache.block_size
                };
                if let Err(e) = cache.read_block(file, block, read_length, offset) {
                    cache.free_block(block);
                    return Err(e);
                }
            }
            if dont_write {
                cache.set_changed(block, true);
            } else if offset == 0 && end >= cache.block_size {
                cache.set_changed(block, false);
            }
            let b = cache.at(block);
            b.buffer[offset..end].copy_from_slice(piece);
            b.offset = b.offset.min(offset);
            b.length = b.length.max(end);
            buff = rest;
            filepos += cache.block_size as u64;
            offset = 0;
        }
        Ok(())
    }

    /// `flush_key_blocks`
    pub fn flush_key_blocks(&self, file: &KeyFile, how: FlushType) -> io::Result<()> {
        self.cache.lock().flush(file, how)
    }
}

/// The caches by name; the default one has none.
static KEY_CACHES: RwLock<Option<HashMap<String, Arc<KeyCache>>>> = RwLock::new(None);
/// `key_cache_hash`: which file is in a cache of a name.
static KEY_CACHE_HASH: RwLock<Option<HashMap<String, Arc<KeyCache>>>> = RwLock::new(None);

/// `get_or_create_key_cache`
pub fn key_cache(name: &str) -> Arc<KeyCache> {
    if let Some(cache) = KEY_CACHES.read().as_ref().and_then(|caches| caches.get(name)) {
        return cache.clone();
    }
    let mut caches = KEY_CACHES.write();
    let caches = caches.get_or_insert_default();
    (caches.entry(name.into()).or_insert_with(|| KeyCache::new(name))).clone()
}

/// The cache that a statement names.
pub fn key_cache_of(name: &str) -> Arc<KeyCache> {
    key_cache(if name == DEFAULT_KEY_CACHE { "" } else { name })
}

/// Tells the server the numbers of the default cache, and hears what SET does with a cache (`update_buffer_size`, `update_keycache_param`).
pub fn init() {
    use session::status_vars::register_status;
    use session::sys_vars::Value::Uint;
    register_status("Key_blocks_not_flushed", |_| {
        Uint(dflt_key_cache().status().global_blocks_changed)
    });
    register_status("Key_blocks_unused", |_| Uint(dflt_key_cache().status().blocks_unused));
    register_status("Key_blocks_used", |_| Uint(dflt_key_cache().status().blocks_used));
    register_status("Key_read_requests", |_| {
        Uint(dflt_key_cache().status().global_cache_r_requests)
    });
    register_status("Key_reads", |_| Uint(dflt_key_cache().status().global_cache_read));
    register_status("Key_write_requests", |_| {
        Uint(dflt_key_cache().status().global_cache_w_requests)
    });
    register_status("Key_writes", |_| Uint(dflt_key_cache().status().global_cache_write));
    for hook in ["update_buffer_size", "update_keycache_param"] {
        session::sys_vars_hooks::register_update(hook, |_, _, _| {
            dflt_key_cache().sync();
            Ok(())
        });
    }
    session::keycaches::on_change(|name| {
        let cache = key_cache_of(name);
        cache.sync();
        if !cache.is_default() && !cache.is_on() {
            move_files(&cache);
        }
    });
}

/// `ha_change_key_cache`: the files of a cache that is gone use the default one.
fn move_files(from: &Arc<KeyCache>) {
    if let Some(hash) = KEY_CACHE_HASH.write().as_mut() {
        hash.retain(|_, cache| !Arc::ptr_eq(cache, from));
    }
    crate::mi_open::change_key_cache(from, &dflt_key_cache());
}

/// `dflt_key_cache`
pub fn dflt_key_cache() -> Arc<KeyCache> {
    key_cache("")
}

/// `multi_key_cache_search`
pub fn multi_key_cache_search(file_name: &str) -> Arc<KeyCache> {
    let named = KEY_CACHE_HASH
        .read()
        .as_ref()
        .and_then(|hash| hash.get(file_name).cloned());
    named.unwrap_or_else(dflt_key_cache)
}

/// `multi_key_cache_set`
pub fn multi_key_cache_set(file_name: &str, cache: &Arc<KeyCache>) {
    let mut hash = KEY_CACHE_HASH.write();
    let hash = hash.get_or_insert_default();
    if cache.is_default() {
        hash.remove(file_name);
    } else {
        hash.insert(file_name.into(), cache.clone());
    }
}
