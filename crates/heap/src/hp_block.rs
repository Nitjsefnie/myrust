// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/heap/hp_block.cc, storage/heap/hp_create.cc (init_block).

const HP_MAX_LEVELS: usize = 4;
const HP_PTRS_IN_NOD: u32 = 128;
/// `sizeof(HP_PTRS)`
const SIZEOF_HP_PTRS: u64 = 8 * HP_PTRS_IN_NOD as u64;

/// `HP_BLOCK`: memory that grows by blocks of equal size and never moves. `level_info` is kept only to know how large MySQL's would be, with
/// its tree of pointers to the blocks.
#[derive(Debug)]
pub struct HpBlock<T> {
    blocks: Vec<Box<[T]>>,
    pub records_in_block: usize,
    /// Items of `T` for one record.
    stride: usize,
    /// `recbuffer`: bytes of a record as MySQL has it.
    recbuffer: u64,
    free_ptrs_in_block: [u32; HP_MAX_LEVELS + 1],
    levels: usize,
    pub last_allocated: u32,
}

impl<T: Clone + Default> HpBlock<T> {
    /// `init_block`. `record_cache_size` is the global `read_buffer_size`.
    pub fn new(
        reclength: usize,
        stride: usize,
        min_records: u64,
        max_records: u64,
        record_cache_size: u64,
    ) -> HpBlock<T> {
        let max_records = match min_records.max(max_records) {
            0 => 1000,
            n => n,
        };
        let recbuffer = reclength.next_multiple_of(8) as u64;
        let room = record_cache_size - SIZEOF_HP_PTRS * HP_MAX_LEVELS as u64;
        let mut records_in_block = (max_records / 10).max(10);
        if records_in_block.saturating_mul(recbuffer) > room {
            records_in_block = room / recbuffer + 1;
        }
        HpBlock {
            blocks: Vec::new(),
            records_in_block: records_in_block as usize,
            stride,
            recbuffer,
            free_ptrs_in_block: [0; HP_MAX_LEVELS + 1],
            levels: 0,
            last_allocated: 0,
        }
    }

    /// `hp_find_block`
    #[inline]
    pub fn find(&self, pos: u32) -> &[T] {
        let (block, at) = self.place(pos);
        &self.blocks[block][at..at + self.stride]
    }

    #[inline]
    pub fn find_mut(&mut self, pos: u32) -> &mut [T] {
        let (block, at) = self.place(pos);
        &mut self.blocks[block][at..at + self.stride]
    }

    #[inline]
    fn place(&self, pos: u32) -> (usize, usize) {
        let pos = pos as usize;
        (pos / self.records_in_block, pos % self.records_in_block * self.stride)
    }

    /// Whether record number `pos`, the first behind all others, needs another block.
    pub fn is_full(&self, pos: u32) -> bool {
        (pos as usize).is_multiple_of(self.records_in_block)
    }

    /// `hp_get_new_block`: returns the bytes that MySQL takes for it.
    pub fn get_new_block(&mut self) -> u64 {
        self.blocks
            .push(vec![T::default(); self.records_in_block * self.stride].into());
        let used = self.free_ptrs_in_block[..self.levels].iter().position(|&n| n > 0);
        let i = used.unwrap_or(self.levels);
        if i == 0 {
            self.levels = 1;
        } else {
            if i == self.levels {
                self.levels += 1;
                self.free_ptrs_in_block[i] = HP_PTRS_IN_NOD - 1;
            }
            self.free_ptrs_in_block[i] -= 1;
            self.free_ptrs_in_block[1..i].fill(HP_PTRS_IN_NOD - 1);
        }
        SIZEOF_HP_PTRS * i as u64 + self.records_in_block as u64 * self.recbuffer
    }

    /// `hp_free_level` of all.
    pub fn clear(&mut self) {
        self.blocks = Vec::new();
        self.free_ptrs_in_block = [0; HP_MAX_LEVELS + 1];
        self.levels = 0;
        self.last_allocated = 0;
    }

    /// The bytes of the address of a record, in the order in which a B-tree of MySQL compares them: the lowest first. Blocks stand as if each
    /// had been taken from the system, sixteen bytes behind the start of a page.
    pub fn address_order(&self, pos: u32) -> u64 {
        let (block, at) = self.place(pos);
        ((block as u64 + 1) << 32 | (16 + (at / self.stride) as u64 * self.recbuffer)).swap_bytes()
    }
}
