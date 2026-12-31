// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/filesort_utils.h, sql/filesort_utils.cc.

//! The memory that records are sorted in: blocks, each half as large again as the one before, and an array of pointers to the records, which is
//! what gets sorted. How full it is is counted as in MySQL, since it decides when a sorted run goes to disk.

use crate::sort_param::{INFINITE, SortParam};
use crate::stl;

/// `MIN_SORT_MEMORY`
const MIN_SORT_MEMORY: usize = 32 << 10;
/// What a pointer to a record takes.
const POINTER_BYTES: usize = 8;

/// Where a record stands: the block in the upper 24 bits, the byte in it in the others.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RecordPointer(u64);

const OFFSET_BITS: u32 = 40;

impl RecordPointer {
    fn new(block: usize, offset: usize) -> RecordPointer {
        RecordPointer((block as u64) << OFFSET_BITS | offset as u64)
    }

    fn block(self) -> usize {
        (self.0 >> OFFSET_BITS) as usize
    }

    fn offset(self) -> usize {
        (self.0 & ((1 << OFFSET_BITS) - 1)) as usize
    }
}

/// `Sort_param::enum_sort_algorithm`, with the name that the optimizer trace gives it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortAlgorithm {
    #[default]
    None,
    StdSort,
    StdStable,
}

impl SortAlgorithm {
    pub fn text(self) -> &'static str {
        match self {
            SortAlgorithm::None => "none",
            SortAlgorithm::StdSort => "std::sort",
            SortAlgorithm::StdStable => "std::stable_sort",
        }
    }
}

/// `Filesort_buffer`
#[derive(Debug, Default)]
pub struct FilesortBuffer {
    blocks: Vec<Box<[u8]>>,
    pointers: Vec<RecordPointer>,
    /// The next free byte of the last block.
    next: usize,
    max_record_length: usize,
    max_size_in_bytes: usize,
    /// Of the last block; 0 when it has been given back.
    current_block_size: usize,
    space_used_other_blocks: usize,
    peak_memory_used: usize,
}

impl FilesortBuffer {
    /// `set_max_size`: how much memory it may take, and how long a record can be.
    pub fn set_max_size(&mut self, max_size: usize, record_length: usize) {
        (self.max_size_in_bytes, self.max_record_length) = (max_size, record_length);
    }

    pub fn max_size_in_bytes(&self) -> usize {
        self.max_size_in_bytes
    }

    /// `peak_memory_used`: since `clear_peak_memory_used`.
    pub fn peak_memory_used(&mut self) -> usize {
        self.update_peak_memory_used();
        self.peak_memory_used
    }

    pub fn clear_peak_memory_used(&mut self) {
        self.peak_memory_used = 0;
    }

    fn update_peak_memory_used(&mut self) {
        let blocks = self.current_block_size + self.space_used_other_blocks;
        let now = self.pointers.capacity() * POINTER_BYTES + blocks;
        self.peak_memory_used = self.peak_memory_used.max(now);
    }

    /// `free_sort_buffer`
    pub fn free_sort_buffer(&mut self) {
        self.update_peak_memory_used();
        (self.pointers, self.blocks) = (Vec::new(), Vec::new());
        (self.next, self.current_block_size, self.space_used_other_blocks) = (0, 0, 0);
    }

    /// `reset`: no records; of the memory the last block stays, which is the largest.
    pub fn reset(&mut self) {
        self.update_peak_memory_used();
        self.pointers.clear();
        if self.blocks.len() > 1 {
            self.blocks.drain(..self.blocks.len() - 1);
        }
        if self.max_record_length > self.current_block_size {
            self.free_sort_buffer();
        }
        (self.next, self.space_used_other_blocks) = (0, 0);
    }

    /// `get_next_record_pointer`: the free rest of a block, of `min_size` bytes at least; `None` if the memory is used up.
    #[inline]
    pub fn get_next_record_pointer(&mut self, min_size: usize) -> Option<&mut [u8]> {
        if self.next + min_size > self.current_block_size && !self.allocate_block(min_size) {
            return None;
        }
        let block = self.blocks.last_mut().expect("just made");
        Some(&mut block[self.next..self.current_block_size])
    }

    /// `commit_used_memory`: the record that was written there takes `num_bytes`.
    #[inline]
    pub fn commit_used_memory(&mut self, num_bytes: usize) {
        if self.pointers.len() == self.pointers.capacity() {
            // As the vector of the C++ library grows: this memory counts.
            self.pointers.reserve_exact(self.pointers.len().max(1));
        }
        self.pointers.push(RecordPointer::new(self.blocks.len() - 1, self.next));
        self.next += num_bytes;
    }

    /// `preallocate_records`: `num_records` of the greatest length; `false` if they do not fit.
    pub fn preallocate_records(&mut self, num_records: usize) -> bool {
        if self.max_record_length == INFINITE as usize {
            return false;
        }
        self.reset();
        let needed = num_records * self.max_record_length;
        if needed + num_records * POINTER_BYTES > self.max_size_in_bytes {
            return false;
        }
        if self.blocks.is_empty() || needed > self.current_block_size {
            self.free_sort_buffer();
            self.allocate_sized_block(needed);
            self.pointers.reserve_exact(num_records);
        }
        for _ in 0..num_records {
            self.commit_used_memory(self.max_record_length);
        }
        true
    }

    /// `allocate_block`: `false` if there is no room for `num_bytes`.
    fn allocate_block(&mut self, num_bytes: usize) -> bool {
        let next_block_size = match self.current_block_size {
            0 => MIN_SORT_MEMORY,
            n => n + n / 2,
        };
        if self.next == 0 {
            // Nothing is in it: a larger one takes its place.
            self.blocks.pop();
            self.current_block_size = 0;
        }
        let blocks = self.current_block_size + self.space_used_other_blocks;
        let space_used = blocks + self.pointers.capacity() * POINTER_BYTES;
        let mut space_left = self.max_size_in_bytes.saturating_sub(space_used);
        // The records that come will need pointers too; how many is guessed from the longest possible ones.
        let rows = self.pointers.len() + space_left / (self.max_record_length + POINTER_BYTES);
        if rows > self.pointers.capacity() {
            space_left -= (rows - self.pointers.capacity()) * POINTER_BYTES;
        }
        let size = next_block_size.max(num_bytes).min(space_left);
        if size < num_bytes {
            // Many short records leave a large array of pointers, where then a very long one finds no room.
            let excess = (self.pointers.capacity() - self.pointers.len()) * POINTER_BYTES;
            if excess >= 32768 {
                let old = self.pointers.capacity();
                self.pointers.shrink_to_fit();
                return self.pointers.capacity() < old && self.allocate_block(num_bytes);
            }
            return false;
        }
        self.allocate_sized_block(size);
        true
    }

    fn allocate_sized_block(&mut self, size: usize) {
        self.space_used_other_blocks += self.current_block_size;
        // The queue wants a byte behind the last record.
        self.blocks.push(vec![0; size + 1].into());
        (self.next, self.current_block_size) = (0, size);
    }

    /// `get_contiguous_buffer`: all of the memory in one piece, for merging. The records are gone.
    pub fn get_contiguous_buffer(&mut self) -> &mut [u8] {
        if self.current_block_size != self.max_size_in_bytes {
            self.free_sort_buffer();
            self.allocate_sized_block(self.max_size_in_bytes);
        }
        let block = self.blocks.last_mut().expect("just made");
        &mut block[..self.max_size_in_bytes]
    }

    pub(crate) fn pointer(&self, i: usize) -> RecordPointer {
        self.pointers[i]
    }

    /// `get_sorted_record`; what follows it in its block comes with it.
    #[inline]
    pub fn get_sorted_record(&self, i: usize) -> &[u8] {
        record(&self.blocks, self.pointers[i])
    }

    #[inline]
    pub(crate) fn record(&self, pointer: RecordPointer) -> &[u8] {
        record(&self.blocks, pointer)
    }

    #[inline]
    pub(crate) fn record_mut(&mut self, pointer: RecordPointer) -> &mut [u8] {
        &mut self.blocks[pointer.block()][pointer.offset()..]
    }

    /// `sort_buffer`: brings the first `num_input_rows` into order and returns how many of them count, no more than `max_output_rows`, and how
    /// it was done.
    pub fn sort_buffer(
        &mut self,
        param: &SortParam,
        num_input_rows: usize,
        max_output_rows: u64,
    ) -> (usize, SortAlgorithm) {
        let max_output_rows = usize::try_from(max_output_rows).unwrap_or(usize::MAX);
        let count = num_input_rows.min(max_output_rows);
        if max_output_rows == 0 || num_input_rows <= 1 {
            return (count, SortAlgorithm::None);
        }
        if param.max_compare_length() == 0 {
            let count = if param.remove_duplicates { 1 } else { count };
            return (count, SortAlgorithm::None);
        }
        let blocks = &self.blocks;
        let mut rows = &mut self.pointers[..num_input_rows];
        let less = &mut |a: &RecordPointer, b: &RecordPointer| param.is_less(record(blocks, *a), record(blocks, *b));
        // Only the first rows are wanted: sorting them alone is much less work.
        if max_output_rows < num_input_rows / 2 && !param.remove_duplicates {
            stl::nth_element(rows, max_output_rows - 1, less);
            rows = &mut rows[..max_output_rows];
        }
        let algorithm = if param.using_varlen_keys() || num_input_rows <= 100 {
            stl::sort(rows, less);
            SortAlgorithm::StdSort
        } else {
            let length = param.fixed_key_length();
            let key = |p: &RecordPointer| &record(blocks, *p)[..length];
            rows.sort_by(|a, b| key(a).cmp(key(b)));
            SortAlgorithm::StdStable
        };
        if param.remove_duplicates {
            let equal = &mut |a: &RecordPointer, b: &RecordPointer| !less(a, b) && !less(b, a);
            return (stl::unique(rows, equal).min(max_output_rows), algorithm);
        }
        (count, algorithm)
    }
}

#[inline]
fn record(blocks: &[Box<[u8]>], pointer: RecordPointer) -> &[u8] {
    &blocks[pointer.block()][pointer.offset()..]
}
