// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/temptable/include/temptable/{allocator,block,chunk,header,shared_block_pool}.h.

//! How much memory the tables take, counted as MySQL's allocator does: in blocks of 1 MiB and more, each twice the one before, of which the first is
//! shared by the tables of a session. The memory itself comes from the system's allocator in pieces of its own.
//!
//! shortcut: what MySQL would put into a file (`temptable_max_mmap`) is only counted apart and lies in memory too, map it when someone sets the
//! variable to more than its default of 0.

use errors::HaError;
use handler::HaResult;
use parking_lot::Mutex;
use session::GLOBAL;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, LazyLock};

/// `ALLOCATOR_MAX_BLOCK_MB_EXP`
const MAX_BLOCK_MB_EXP: u32 = 9;
const MIB: u64 = 1 << 20;
/// `Header::SIZE`, `Chunk::METADATA_SIZE_IN_BYTES`
const HEADER_SIZE: u64 = 32;
const CHUNK_METADATA: u64 = 8;

/// `MemoryMonitor`: what all blocks have, and `TempTable_count_hit_max_ram`.
static RAM: AtomicU64 = AtomicU64::new(0);
static MMAP: AtomicU64 = AtomicU64::new(0);
pub static COUNT_HIT_MAX_RAM: AtomicU64 = AtomicU64::new(0);

fn aligned_size(n: u64) -> u64 {
    n.next_multiple_of(8)
}

/// `Block`
#[derive(Debug)]
pub struct Block {
    size: u64,
    is_mmap: bool,
    used_chunks: u64,
    first_pristine_offset: u64,
}

impl Block {
    /// The first block or a later one of a table, for a piece of `n` bytes at least; full if neither RAM nor files have room.
    fn new(number_of_blocks: u32, n: u64) -> HaResult<Block> {
        let size = (MIB << number_of_blocks.min(MAX_BLOCK_MB_EXP)).max(aligned_size(HEADER_SIZE + CHUNK_METADATA + n));
        let take = |used: &AtomicU64, limit: u64| {
            let fits = |now: u64| now.checked_add(size).filter(|&sum| sum <= limit);
            used.try_update(Relaxed, Relaxed, fits).is_ok()
        };
        let mut is_mmap = false;
        if !take(&RAM, GLOBAL.temptable_max_ram.get()) {
            COUNT_HIT_MAX_RAM.fetch_add(1, Relaxed);
            if !take(&MMAP, GLOBAL.temptable_max_mmap.get()) {
                return Err(HaError::RECORD_FILE_FULL);
            }
            is_mmap = true;
        }
        Ok(Block {
            size,
            is_mmap,
            used_chunks: 0,
            first_pristine_offset: HEADER_SIZE,
        })
    }

    fn can_accommodate(&self, n: u64) -> bool {
        self.first_pristine_offset + CHUNK_METADATA + aligned_size(n) <= self.size
    }

    fn allocate(&mut self, n: u64) {
        self.first_pristine_offset += CHUNK_METADATA + aligned_size(n);
        self.used_chunks += 1;
    }

    /// `true` if nothing is left in it. The place of a piece between others is not used again.
    fn deallocate(&mut self) -> bool {
        self.used_chunks -= 1;
        if self.used_chunks == 0 {
            self.first_pristine_offset = HEADER_SIZE;
        }
        self.used_chunks == 0
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        let used = if self.is_mmap { &MMAP } else { &RAM };
        used.fetch_sub(self.size, Relaxed);
    }
}

type SharedBlock = Arc<Mutex<Option<Block>>>;

/// `Lock_free_shared_block_pool`: the first block of each session.
static SHARED_BLOCKS: LazyLock<Mutex<HashMap<u32, SharedBlock>>> = LazyLock::new(Mutex::default);

/// `shared_block_pool_release`: a session ends.
pub fn release_shared_block(thread_id: u32) {
    SHARED_BLOCKS.lock().remove(&thread_id);
}

/// In which block a piece is, to be given back with it: 0 is the shared one.
pub type BlockNumber = u32;

/// `Allocator` with `TableResourceMonitor`: the memory of one table.
#[derive(Debug)]
pub struct Allocator {
    shared_block: SharedBlock,
    blocks: Vec<Option<Block>>,
    current: Option<usize>,
    number_of_blocks: u32,
    /// The table may have so many bytes.
    threshold: u64,
    total_bytes: u64,
    /// The last failure was that of the table's own limit.
    pub hit_table_limit: bool,
}

impl Allocator {
    pub fn new(thread_id: u32, threshold: u64) -> Allocator {
        Allocator {
            shared_block: SHARED_BLOCKS.lock().entry(thread_id).or_default().clone(),
            blocks: Vec::new(),
            current: None,
            number_of_blocks: 0,
            threshold,
            total_bytes: 0,
            hit_table_limit: false,
        }
    }

    /// `allocate`
    pub fn allocate(&mut self, n: usize) -> HaResult<BlockNumber> {
        let n = n as u64;
        self.hit_table_limit = false;
        if n == 0 {
            return Ok(0);
        }
        let mut shared = self.shared_block.lock();
        if shared.is_none() {
            *shared = Some(Block::new(0, n)?);
        }
        let shared = shared.as_mut().filter(|b| b.can_accommodate(n));
        let (block, number) = match shared {
            Some(block) => (block, 0),
            None => {
                let i = Self::own_block(&mut self.blocks, &mut self.current, &mut self.number_of_blocks, n)?;
                (self.blocks[i].as_mut().expect("the current one"), i as u32 + 1)
            }
        };
        if self.total_bytes + n > self.threshold {
            self.hit_table_limit = true;
            return Err(HaError::RECORD_FILE_FULL);
        }
        self.total_bytes += n;
        block.allocate(n);
        Ok(number)
    }

    /// `AllocatorState::get_block_for_new_allocation`
    fn own_block(
        blocks: &mut Vec<Option<Block>>,
        current: &mut Option<usize>,
        count: &mut u32,
        n: u64,
    ) -> HaResult<usize> {
        if let Some(i) = *current {
            let block = blocks[i].as_ref().expect("the current one");
            if block.can_accommodate(n) {
                return Ok(i);
            }
            if block.used_chunks == 0 {
                blocks[i] = None;
                *current = None;
                *count -= 1;
            }
        }
        blocks.push(Some(Block::new(*count, n)?));
        *count += 1;
        *current = Some(blocks.len() - 1);
        Ok(blocks.len() - 1)
    }

    /// `deallocate`
    pub fn deallocate(&mut self, number: BlockNumber, n: usize) {
        if n == 0 {
            return;
        }
        self.total_bytes -= n as u64;
        if number == 0 {
            if let Some(block) = &mut *self.shared_block.lock() {
                block.deallocate();
            }
            return;
        }
        let i = number as usize - 1;
        let is_unused = self.blocks[i].as_mut().is_some_and(Block::deallocate);
        if is_unused && self.current != Some(i) {
            self.blocks[i] = None;
            self.number_of_blocks -= 1;
        }
    }
}
