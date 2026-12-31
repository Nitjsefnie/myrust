// Copyright (c) 2001, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/uniques.h, sql/uniques.cc.

use crate::filesort::*;
use crate::priority_queue::PriorityQueue;
use errors::HaError;
use handler::tree::{Path, SIZEOF_TREE_ELEMENT, Tree};
use handler::{
    Table, TypeConversionStatus, check_unique_fields, close_tmp_table, create_duplicate_weedout_tmp_table,
    create_ondisk_from_heap,
};
use session::io_cache::{DISK_BUFFER_SIZE, IO_SIZE, IoCache, READ_RECORD_BUFFER};
use session::{Reported, Thd};
use std::cmp::Ordering;
use strings::my_charset_bin;

/// `Unique`: values of one length, of which each is kept once. They stand in a tree; when it is larger than the memory it may have it goes to a file,
/// sorted, and the files are merged when the values are read. `compare` is their order.
#[derive(Debug)]
pub struct Unique<C> {
    compare: C,
    size: usize,
    max_in_memory_size: u64,
    /// The values in the tree, one behind the other; a node has the number of its value.
    rows: Vec<u8>,
    tree: Tree<()>,
    file: IoCache,
    chunks: Vec<MergeChunk>,
    /// How many values have gone to the file, some of them more than once.
    pub elements: u64,
}

/// How many values the tree may have.
fn max_elements(size: usize, max_in_memory_size: u64) -> u64 {
    max_in_memory_size / (SIZEOF_TREE_ELEMENT + size).next_multiple_of(8) as u64
}

impl<C: Fn(&[u8], &[u8]) -> Ordering> Unique<C> {
    pub fn new(compare: C, size: usize, max_in_memory_size: u64) -> Unique<C> {
        Unique {
            compare,
            size,
            max_in_memory_size,
            rows: Vec::new(),
            tree: Tree::default(),
            file: IoCache::new(DISK_BUFFER_SIZE),
            chunks: Vec::new(),
            elements: 0,
        }
    }

    pub fn elements_in_tree(&self) -> u64 {
        self.tree.elements_in_tree.into()
    }

    pub fn is_in_memory(&self) -> bool {
        self.elements == 0
    }

    /// `unique_add`: `false` if the value is there, as far as the tree knows.
    pub fn unique_add(&mut self, thd: &mut Thd, value: &[u8]) -> Result<bool, Reported> {
        if self.elements_in_tree() > max_elements(self.size, self.max_in_memory_size) {
            self.flush(thd)?;
        }
        let (rows, size, compare) = (&self.rows, self.size, &self.compare);
        let number = (rows.len() / size) as u32;
        let order = |_: &(), i: u32| compare(&rows[i as usize * size..][..size], value);
        let is_new = self.tree.insert(|| (), number, order);
        if is_new {
            self.rows.extend_from_slice(&value[..size]);
        }
        Ok(is_new)
    }

    /// `tree_walk`: the values of the tree in their order.
    fn walk_tree(&self, mut action: impl FnMut(&[u8]) -> Result<(), Reported>) -> Result<(), Reported> {
        let mut path = Path::default();
        let mut next = self.tree.search_edge(&mut path, false);
        while let Some(i) = next {
            action(&self.rows[i as usize * self.size..][..self.size])?;
            next = self.tree.search_next(&mut path, false);
        }
        Ok(())
    }

    /// `flush`: the tree goes to the file.
    fn flush(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        let mut file = std::mem::replace(&mut self.file, IoCache::new(0));
        let start = file.tell();
        let written = self.walk_tree(|value| file.write(thd, value));
        self.file = file;
        written?;
        self.elements += self.elements_in_tree();
        self.chunks.push(MergeChunk::new(start, self.elements_in_tree()));
        self.tree.reset();
        self.rows.clear();
        Ok(())
    }

    /// `reset`: to be filled again, also after `walk`.
    pub fn reset(&mut self) {
        self.tree.reset();
        self.rows.clear();
        self.chunks.clear();
        self.file.write_again();
        self.elements = 0;
    }

    /// `walk`: calls `action` for each value, in their order. Afterwards only `reset` may be called.
    pub fn walk(
        &mut self,
        thd: &mut Thd,
        mut action: impl FnMut(&mut Thd, &[u8]) -> Result<(), Reported>,
    ) -> Result<(), Reported> {
        if self.elements == 0 {
            return self.walk_tree(|value| action(thd, value));
        }
        self.flush(thd)?;
        self.file.flush(thd)?;
        let least = (self.chunks.len() + 1) * self.size;
        let mut memory = vec![0; least.max(self.max_in_memory_size as usize)];
        let rows = (memory.len() / self.size) as u64;
        let mut merge = UniqueMerge {
            compare: &self.compare,
            size: self.size,
            memory: &mut memory,
            max_keys_per_buffer: rows,
        };
        merge.merge(thd, &self.file, &mut self.chunks, action)
    }

    /// `get`: the values in their order, to be read with `SortedRows::of_unique`. There may be fewer than `found_records` says.
    pub fn get(&mut self, thd: &mut Thd) -> Result<SortResult, Reported> {
        let found_records = self.elements + self.elements_in_tree();
        if self.file.tell() == 0 {
            let mut values = Vec::with_capacity(self.rows.len());
            self.walk_tree(|value| {
                values.extend_from_slice(value);
                Ok(())
            })?;
            let rows = SortedResult::Positions(values);
            return Ok(SortResult { rows, found_records });
        }
        self.flush(thd)?;
        let rows = self.max_in_memory_size / self.size as u64;
        let mut memory = vec![0; rows as usize * self.size];
        let mut merge = UniqueMerge {
            compare: &self.compare,
            size: self.size,
            memory: &mut memory,
            max_keys_per_buffer: rows,
        };
        merge_many_buff(thd, &mut self.chunks, &mut self.file, |thd, from, to, chunks| {
            merge.merge_buffers(thd, from, to, chunks)
        })?;
        self.file.flush(thd)?;
        let mut outfile = IoCache::new(READ_RECORD_BUFFER);
        merge.merge_buffers(thd, &self.file, &mut outfile, &mut self.chunks)?;
        outfile.flush(thd)?;
        outfile.read_from(thd, 0)?;
        let rows = SortedResult::File(outfile);
        Ok(SortResult { rows, found_records })
    }
}

/// `Uniq_param`
struct UniqueMerge<'a, C> {
    compare: &'a C,
    size: usize,
    memory: &'a mut [u8],
    max_keys_per_buffer: u64,
}

impl<C: Fn(&[u8], &[u8]) -> Ordering> UniqueMerge<'_, C> {
    /// `uniq_read_to_buffer`: `false` if there is nothing left of the run.
    fn read_to_buffer(&mut self, thd: &mut Thd, from: &IoCache, chunk: &mut MergeChunk) -> Result<bool, Reported> {
        let count = chunk.max_keys.min(chunk.rowcount);
        if count == 0 {
            return Ok(false);
        }
        let length = count as usize * self.size;
        let start = chunk.buffer.start;
        from.pread(thd, &mut self.memory[start..start + length], chunk.file_position)?;
        chunk.was_read(length, count);
        Ok(true)
    }

    /// `merge_buffers`: merges runs into one without duplicates, at the end of `to`.
    fn merge_buffers(
        &mut self,
        thd: &mut Thd,
        from: &IoCache,
        to: &mut IoCache,
        chunks: &mut [MergeChunk],
    ) -> Result<MergeChunk, Reported> {
        thd.shared.status.filesort_merge_passes.add(1);
        let mut merged = MergeChunk::new(to.tell(), 0);
        self.merge(thd, from, chunks, |thd, value| {
            merged.rowcount += 1;
            to.write(thd, value)
        })?;
        Ok(merged)
    }

    /// Gives each value of the runs once, in their order.
    fn merge(
        &mut self,
        thd: &mut Thd,
        from: &IoCache,
        chunks: &mut [MergeChunk],
        mut action: impl FnMut(&mut Thd, &[u8]) -> Result<(), Reported>,
    ) -> Result<(), Reported> {
        let (size, compare) = (self.size, self.compare);
        let greater = |memory: &[u8], a: &MergeChunk, b: &MergeChunk| {
            let key = |c: &MergeChunk| &memory[c.current_key..][..size];
            compare(key(a), key(b)) == Ordering::Greater
        };
        let maxcount = self.max_keys_per_buffer / chunks.len() as u64;
        let piece = maxcount as usize * size;
        let mut queue = PriorityQueue::with_capacity(chunks.len());
        for i in 0..chunks.len() {
            let chunk = &mut chunks[i];
            chunk.buffer = i * piece..(i + 1) * piece;
            chunk.max_keys = maxcount;
            self.read_to_buffer(thd, from, chunk)?;
            queue.push(i, |&a, &b| greater(self.memory, &chunks[a], &chunks[b]));
        }
        let mut last: Vec<u8> = Vec::with_capacity(size);
        while !queue.is_empty() {
            let i = queue.top();
            let value = &self.memory[chunks[i].current_key..][..size];
            if last.is_empty() || compare(&last, value) != Ordering::Equal {
                last.clear();
                last.extend_from_slice(value);
                action(thd, value)?;
            }
            chunks[i].current_key += size;
            chunks[i].mem_count -= 1;
            if chunks[i].mem_count == 0 && !self.read_to_buffer(thd, from, &mut chunks[i])? {
                queue.pop(|&a, &b| greater(self.memory, &chunks[a], &chunks[b]));
                reuse_freed_buff(chunks, i, &queue);
            } else {
                queue.update_top(|&a, &b| greater(self.memory, &chunks[a], &chunks[b]));
            }
        }
        Ok(())
    }
}

/// `Unique_on_insert`: tells at once whether a row position is new. The positions stand in a temporary table with a key, which goes to disk when
/// it is full.
pub struct UniqueOnInsert {
    table: Table,
}

impl UniqueOnInsert {
    /// `init`, for positions of `size` bytes.
    pub fn new(thd: &mut Thd, size: u32) -> Result<UniqueOnInsert, Reported> {
        let table = create_duplicate_weedout_tmp_table(thd, size)?;
        Ok(UniqueOnInsert { table })
    }

    /// `unique_add`: `false` if the position is there already.
    pub fn unique_add(&mut self, thd: &mut Thd, position: &[u8]) -> Result<bool, Reported> {
        let table = &mut self.table;
        let share = table.share.clone();
        let field = &share.fields[table.hidden_field_count as usize];
        if field.store_str(thd, &mut table.record[0], position, my_charset_bin) != TypeConversionStatus::Ok
            || !check_unique_fields(thd, table)
        {
            return Ok(false);
        }
        match table.ha_write_row(thd) {
            Ok(()) => Ok(true),
            Err(HaError::FOUND_DUPP_KEY) => Ok(false),
            Err(e) => Ok(!create_ondisk_from_heap(thd, &mut [table], e, true, false)?),
        }
    }

    /// `reset`: forgets all positions; `reinit` begins again.
    pub fn reset(&mut self, thd: &mut Thd, reinit: bool) {
        let _ = self.table.ha_index_or_rnd_end();
        let _ = self.table.ha_delete_all_rows(thd);
        if reinit {
            let _ = self.table.ha_index_init(thd, 0, true);
        }
    }

    pub fn cleanup(mut self, thd: &mut Thd) {
        self.reset(thd, false);
        close_tmp_table(thd, &mut self.table);
    }
}

/// The constants of the cost model that `get_use_cost` asks for: comparing two keys, reading a block, moving the head of a disk.
#[derive(Clone, Copy, Debug)]
pub struct UniqueCosts {
    pub key_compare_cost: f64,
    pub io_block_read_cost: f64,
    pub disk_seek_base_cost: f64,
}

/// `log2_n_fact`: about log2(n!), by Stirling's formula.
fn log2_n_fact(n: u64) -> f64 {
    if n <= 1 {
        return 0.0;
    }
    let (n, log2_n) = (n as f64, (n as f64).log2());
    (2.0 * std::f64::consts::PI).log2() / 2.0 + log2_n / 2.0 + n * (log2_n - std::f64::consts::LOG2_E)
}

impl UniqueCosts {
    /// `get_merge_buffers_cost`: one merge of `n_buffers` runs.
    fn merge_buffers(&self, total_buf_elems: u64, n_buffers: u64, elem_size: u64) -> f64 {
        let io_ops = (total_buf_elems * elem_size) as f64 / IO_SIZE as f64;
        let cpu_cost = self.key_compare_cost * (total_buf_elems as f64 * (n_buffers as f64).log2());
        2.0 * (io_ops * self.io_block_read_cost) + cpu_cost
    }

    /// `get_merge_many_buffs_cost`: goes through the merges as `merge_many_buff` does.
    fn merge_many_buffs(&self, mut full: u64, mut per_buffer: u64, mut additional: u64, elem_size: u64) -> f64 {
        if full == 0 && additional == 0 {
            return 0.0;
        }
        let mut total = 0.0;
        if additional == 0 {
            additional = per_buffer;
            full -= 1;
        }
        const BUFF: u64 = MERGEBUFF as u64;
        while full + 1 > MERGEBUFF2 as u64 {
            let merges = (full + 1 - BUFF * 3 / 2).div_ceil(BUFF);
            total += merges as f64 * self.merge_buffers(per_buffer * BUFF, BUFF, elem_size);
            let leftover = full - merges * BUFF;
            total += self.merge_buffers(per_buffer * leftover + additional, leftover + 1, elem_size);
            additional += per_buffer * leftover;
            per_buffer *= BUFF;
            full = merges;
        }
        total + self.merge_buffers(per_buffer * full + additional, full + 1, elem_size)
    }

    /// `Unique::get_use_cost`: what it costs to bring `nkeys` values of `key_size` bytes through a `Unique` with so much memory.
    pub fn get_use_cost(&self, nkeys: u32, key_size: u32, max_in_memory_size: u64) -> f64 {
        let in_tree = max_elements(key_size as usize, max_in_memory_size);
        let (n_full_trees, last) = (u64::from(nkeys) / in_tree, u64::from(nkeys) % in_tree);
        let mut n_compares = 2.0 * log2_n_fact(last + 1);
        if n_full_trees > 0 {
            n_compares += n_full_trees as f64 * log2_n_fact(in_tree + 1);
        }
        let mut result = self.key_compare_cost * n_compares;
        if n_full_trees == 0 {
            return result;
        }
        let blocks = |elements: f64| (f64::from(key_size) * elements / IO_SIZE as f64).ceil();
        result += self.disk_seek_base_cost * n_full_trees as f64 * blocks(in_tree as f64);
        result += self.disk_seek_base_cost * blocks(last as f64);
        result += self.merge_many_buffs(n_full_trees, in_tree, last, key_size.into());
        result + blocks(nkeys.into()) * self.io_block_read_cost
    }
}
