// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/filesort.cc, sql/sql_sort.h, sql/merge_many_buff.h, sql/bounded_queue.h.

use crate::filesort_utils::{FilesortBuffer, RecordPointer, SortAlgorithm};
use crate::priority_queue::PriorityQueue;
use crate::sort_param::*;
use handler::HA_POS_ERROR;
use session::io_cache::{DISK_BUFFER_SIZE, IoCache, READ_RECORD_BUFFER};
use session::{Reported, Thd};
use std::ops::Range;

/// How many sorted runs are merged at once while there are more than `MERGEBUFF2`, and how many in the last merge.
pub const MERGEBUFF: usize = 7;
pub const MERGEBUFF2: usize = 15;

/// `Filesort`: how to sort, for one or more executions, and the memory for it (`Filesort_info`).
#[derive(Debug, Default)]
pub struct Filesort {
    /// `HA_POS_ERROR`: all rows.
    pub limit: u64,
    /// The memory is kept for the next sort of a subquery.
    pub keep_buffers: bool,
    pub remove_duplicates: bool,
    /// The rows are read again by their positions, whatever their columns.
    pub force_sort_rowids: bool,
    pub param: SortParam,
    pub buffer: FilesortBuffer,
    pub summary: FilesortSummary,
}

/// What `filesort_summary` of the optimizer trace says of the last sort, beside what `Filesort::param` has.
#[derive(Clone, Debug, Default)]
pub struct FilesortSummary {
    pub memory_available: u64,
    pub num_rows_estimate: u64,
    pub num_rows_found: u64,
    pub num_initial_chunks: usize,
    pub peak_memory_used: usize,
    pub sort_algorithm: SortAlgorithm,
    /// `filesort_priority_queue_optimization`: why it was not chosen; `None` if it was.
    pub no_priority_queue: Option<&'static str>,
}

/// `Sort_result`: where the sorted rows are. `SortedRows` reads them.
#[derive(Debug, Default)]
pub enum SortedResult {
    #[default]
    None,
    /// `io_cache`: what was behind the keys, one after the other.
    File(IoCache),
    /// `sorted_result_in_fsbuf`: the records, in the buffer of the `Filesort`.
    Buffer,
    /// `sorted_result`: positions, one after the other.
    Positions(Vec<u8>),
}

#[derive(Debug, Default)]
pub struct SortResult {
    pub rows: SortedResult,
    pub found_records: u64,
}

impl Filesort {
    /// `sortorder` are the items of ORDER BY.
    pub fn new(sortorder: Vec<SortField>, limit: u64, remove_duplicates: bool, force_sort_rowids: bool) -> Filesort {
        let mut param = SortParam::default();
        param.sortorder = sortorder;
        Filesort {
            limit,
            remove_duplicates,
            force_sort_rowids,
            param,
            ..Filesort::default()
        }
    }

    /// `using_addon_fields`: whether whole rows are sorted, or their positions. It is decided once.
    pub fn using_addon_fields(&mut self, tables: &impl SortTables, fulltext_searched: bool) -> bool {
        self.param
            .decide_addon_fields(tables, fulltext_searched, self.force_sort_rowids);
        self.param.using_addon_fields()
    }

    /// `filesort`: reads all rows of `source` and sorts them. `Table::prepare_for_position`, if `using_addon_fields` is false, and the start of the source
    /// are the caller's. `num_rows_estimate` helps to choose the way. The second number is how many rows there were (`found_rows`).
    pub fn sort(
        &mut self,
        source: &mut impl SortSource,
        num_rows_estimate: u64,
    ) -> Result<(SortResult, u64), Reported> {
        let sorted = self.sort_rows(source, num_rows_estimate);
        let in_buffer = matches!(&sorted, Ok((result, _)) if matches!(result.rows, SortedResult::Buffer));
        self.summary.peak_memory_used = self.buffer.peak_memory_used();
        if !self.keep_buffers && !in_buffer {
            self.buffer.free_sort_buffer();
        }
        if sorted.is_ok() {
            source
                .thd()
                .shared
                .status
                .filesort_rows
                .add(self.summary.num_rows_found);
        }
        sorted
    }

    fn sort_rows(
        &mut self,
        source: &mut impl SortSource,
        mut num_rows_estimate: u64,
    ) -> Result<(SortResult, u64), Reported> {
        let memory_available = source.thd().variables.sort_buffer_size;
        let max_sort_length = source.thd().variables.max_sort_length;
        self.param.decide_addon_fields(source, false, self.force_sort_rowids);
        self.param
            .init_for_filesort(source, max_sort_length, self.limit, self.remove_duplicates);
        source.thd().shared.status.filesort_scan_count.add(1);
        let param = &mut self.param;
        self.summary = FilesortSummary {
            memory_available,
            no_priority_queue: check_if_pq_applicable(param, num_rows_estimate, memory_available),
            ..FilesortSummary::default()
        };
        let mut queue = None;
        param.using_pq = self.summary.no_priority_queue.is_none();
        self.buffer
            .set_max_size(memory_available as usize, param.max_record_length() as usize);
        if param.using_pq {
            if !self.buffer.preallocate_records(param.max_rows_per_buffer as usize) {
                return Err(out_of_sort_memory(source.thd()));
            }
            queue = Some(PriorityQueue::with_capacity(param.max_rows as usize + 1));
            param.addon_fields_status = AddonFieldsStatus::UsingPriorityQueue;
        } else {
            // A record that is replaced by another must have room for any.
            param.try_to_pack_addons();
            num_rows_estimate = num_rows_estimate.max(MERGEBUFF2 as u64);
            let keys = memory_available / (u64::from(param.max_record_length()) + 8);
            param.max_rows_per_buffer = num_rows_estimate.min(keys) as u32;
            self.buffer
                .set_max_size(memory_available as usize, param.max_record_length() as usize);
        }
        self.summary.num_rows_estimate = num_rows_estimate;

        let (mut chunks, mut tempfile) = (Vec::new(), IoCache::new(DISK_BUFFER_SIZE));
        let found = self.read_all_rows(source, queue.as_mut(), &mut chunks, &mut tempfile)?;
        self.summary.num_initial_chunks = chunks.len();
        let result = if chunks.is_empty() {
            self.save_index(queue.map_or(found as usize, |q| q.len()))
        } else {
            let thd = source.thd();
            let mut outfile = IoCache::new(READ_RECORD_BUFFER);
            self.merge(thd, chunks, tempfile, &mut outfile)?;
            outfile.flush(thd)?;
            outfile.read_from(thd, 0)?;
            SortResult {
                rows: SortedResult::File(outfile),
                found_records: found,
            }
        };
        self.summary.num_rows_found = found.min(self.param.max_rows);
        Ok((result, found))
    }

    /// `read_all_rows`: the sorted runs that did not fit in memory go to `tempfile`, and what they are to `chunks`. If there is any, all are there.
    fn read_all_rows(
        &mut self,
        source: &mut impl SortSource,
        mut queue: Option<&mut PriorityQueue<RecordPointer>>,
        chunks: &mut Vec<MergeChunk>,
        tempfile: &mut IoCache,
    ) -> Result<u64, Reported> {
        let mut found = 0;
        let (mut longest_addons, mut records_this_chunk) = (0, 0);
        if queue.is_none() {
            self.buffer.reset();
            self.buffer.clear_peak_memory_used();
        }
        while source.read()? {
            source.thd().check_killed()?;
            found += 1;
            if let Some(queue) = &mut queue {
                self.push(queue, source)?;
                continue;
            }
            if !self.alloc_and_make_sortkey(source, &mut longest_addons)? {
                if records_this_chunk > 0 {
                    self.write_keys(source.thd(), records_this_chunk, chunks, tempfile)?;
                    records_this_chunk = 0;
                    self.buffer.reset();
                }
                if !self.alloc_and_make_sortkey(source, &mut longest_addons)? {
                    return Err(out_of_sort_memory(source.thd()));
                }
            }
            records_this_chunk += 1;
            source.thd().check_error()?;
        }
        if !chunks.is_empty() && records_this_chunk != 0 {
            self.write_keys(source.thd(), records_this_chunk, chunks, tempfile)?;
        }
        Ok(found)
    }

    /// `alloc_and_make_sortkey`: `false` if there is no memory left.
    #[inline]
    fn alloc_and_make_sortkey(
        &mut self,
        source: &mut impl SortSource,
        longest_addons: &mut usize,
    ) -> Result<bool, Reported> {
        let mut min_bytes = 1;
        while let Some(place) = self.buffer.get_next_record_pointer(min_bytes) {
            let size = place.len();
            if let Some(length) = self.param.make_sortkey(place, source, longest_addons)? {
                self.buffer.commit_used_memory(length);
                return Ok(true);
            }
            min_bytes = size + 1;
        }
        Ok(false)
    }

    /// `Bounded_queue::push`: the first `max_rows + 1` records fill the queue, each later one replaces the greatest.
    fn push(&mut self, queue: &mut PriorityQueue<RecordPointer>, source: &mut impl SortSource) -> Result<(), Reported> {
        let is_full = queue.len() as u64 > self.param.max_rows;
        let place = if is_full {
            queue.top()
        } else {
            self.buffer.pointer(queue.len())
        };
        let length = self.param.max_record_length() as usize;
        let made = self.param.make_sortkey(
            &mut self.buffer.record_mut(place)[..length + SPARE_BYTE],
            source,
            &mut 0,
        )?;
        debug_assert!(made.is_some());
        let (buffer, param) = (&self.buffer, &self.param);
        // Here the position is part of the order.
        let whole = param.max_compare_length() as usize;
        let less = |a: &RecordPointer, b: &RecordPointer| {
            let (a, b) = (buffer.record(*a), buffer.record(*b));
            if param.using_varlen_keys() {
                param.is_less(a, b)
            } else {
                a[..whole] < b[..whole]
            }
        };
        if is_full {
            queue.update_top(less);
        } else {
            queue.push(place, less);
        }
        Ok(())
    }

    /// `write_keys`: sorts the records in memory and writes them behind the runs before.
    fn write_keys(
        &mut self,
        thd: &mut Thd,
        count: usize,
        chunks: &mut Vec<MergeChunk>,
        tempfile: &mut IoCache,
    ) -> Result<(), Reported> {
        let (count, algorithm) = self.buffer.sort_buffer(&self.param, count, self.param.max_rows);
        self.summary.sort_algorithm = algorithm;
        chunks.push(MergeChunk::new(tempfile.tell(), count as u64));
        for i in 0..count {
            let record = self.buffer.get_sorted_record(i);
            let (length, _) = self.param.record_lengths(record);
            tempfile.write(thd, &record[..length])?;
        }
        Ok(())
    }

    /// `save_index`: all is in memory. Whole rows stay where they are, positions are copied together.
    fn save_index(&mut self, count: usize) -> SortResult {
        let (count, algorithm) = self.buffer.sort_buffer(&self.param, count, self.param.max_rows);
        self.summary.sort_algorithm = algorithm;
        let rows = if self.param.using_addon_fields() {
            SortedResult::Buffer
        } else {
            let mut positions = Vec::with_capacity(self.param.fixed_res_length as usize * count);
            for i in 0..count {
                let record = self.buffer.get_sorted_record(i);
                let (length, rest) = self.param.record_lengths(record);
                positions.extend_from_slice(&record[length - rest..length]);
            }
            SortedResult::Positions(positions)
        };
        SortResult {
            rows,
            found_records: count as u64,
        }
    }

    /// Merges the runs into `outfile`, without their keys.
    fn merge(
        &mut self,
        thd: &mut Thd,
        mut chunks: Vec<MergeChunk>,
        mut tempfile: IoCache,
        outfile: &mut IoCache,
    ) -> Result<(), Reported> {
        let param = &mut self.param;
        let size = self.buffer.max_size_in_bytes();
        param.max_rows_per_buffer = (size / param.max_record_length() as usize) as u32;
        let param = &self.param;
        let memory = self.buffer.get_contiguous_buffer();
        let mut merge = |thd: &mut Thd, from: &IoCache, to: &mut IoCache, chunks: &mut [MergeChunk], last: bool| {
            merge_buffers(thd, param, from, to, memory, chunks, !last)
        };
        merge_many_buff(thd, &mut chunks, &mut tempfile, |thd, from, to, chunks| {
            merge(thd, from, to, chunks, false)
        })?;
        tempfile.flush(thd)?;
        merge(thd, &tempfile, outfile, &mut chunks, true)?;
        Ok(())
    }
}

/// `make_sortkey` asks for one byte more than a record can have.
const SPARE_BYTE: usize = 1;

/// `check_if_pq_applicable`: whether only the first rows are kept while reading. If not, the reason for the optimizer trace.
fn check_if_pq_applicable(param: &mut SortParam, num_rows: u64, memory_available: u64) -> Option<&'static str> {
    /// So many times slower it is for each row.
    const PQ_SLOWNESS: f64 = 3.0;
    if param.max_rows == HA_POS_ERROR {
        return Some("not applicable (no LIMIT)");
    }
    if param.remove_duplicates {
        return Some("duplicate removal not supported yet");
    }
    if param.max_rows + 2 >= u32::MAX.into() {
        return Some("limit too large");
    }
    if param.max_record_length() == INFINITE {
        return Some("contains records of unbounded length");
    }
    let num_available_keys = memory_available / (u64::from(param.max_record_length()) + 8);
    param.max_rows_per_buffer = param.max_rows as u32 + 1;
    if num_rows < num_available_keys {
        // All rows fit in memory.
        return if (param.max_rows as f64) < num_rows as f64 / PQ_SLOWNESS {
            None
        } else {
            Some("sort_is_cheaper")
        };
    }
    if u64::from(param.max_rows_per_buffer) < num_available_keys {
        None
    } else {
        Some("")
    }
}

/// `Merge_chunk`: a sorted run in a file, and the piece of it that is in memory.
#[derive(Clone, Debug)]
pub(crate) struct MergeChunk {
    pub file_position: u64,
    /// How many of its records have not been read yet.
    pub rowcount: u64,
    /// Its part of the memory for merging; of it `valid_end` is the end of what was read.
    pub buffer: Range<usize>,
    pub valid_end: usize,
    pub current_key: usize,
    /// How many records are in memory from `current_key` on.
    pub mem_count: u64,
    /// How many there may be, for records of fixed length.
    pub max_keys: u64,
}

impl MergeChunk {
    pub fn new(file_position: u64, rowcount: u64) -> MergeChunk {
        MergeChunk {
            file_position,
            rowcount,
            buffer: 0..0,
            valid_end: 0,
            current_key: 0,
            mem_count: 0,
            max_keys: 0,
        }
    }

    /// The piece that was read has `count` records in `length` bytes.
    pub fn was_read(&mut self, length: usize, count: u64) {
        self.current_key = self.buffer.start;
        self.file_position += length as u64;
        self.rowcount -= count;
        self.mem_count = count;
    }
}

/// `reuse_freed_buff`: the memory of a run that is through goes to the one beside it.
pub(crate) fn reuse_freed_buff(chunks: &mut [MergeChunk], old: usize, queue: &PriorityQueue<usize>) {
    let (freed, max_keys) = (chunks[old].buffer.clone(), chunks[old].max_keys);
    for &i in queue.iter() {
        let chunk = &mut chunks[i];
        if chunk.buffer.end == freed.start {
            chunk.buffer.end = freed.end;
        } else if chunk.buffer.start == freed.end {
            chunk.buffer.start = freed.start;
        } else {
            continue;
        }
        chunk.max_keys += max_keys;
        return;
    }
}

/// `merge_many_buff`: merges runs until there are `MERGEBUFF2` at most. `merge_buffers` makes one of several and tells which.
pub(crate) fn merge_many_buff(
    thd: &mut Thd,
    chunks: &mut Vec<MergeChunk>,
    t_file: &mut IoCache,
    mut merge_buffers: impl FnMut(&mut Thd, &IoCache, &mut IoCache, &mut [MergeChunk]) -> Result<MergeChunk, Reported>,
) -> Result<(), Reported> {
    if chunks.len() <= MERGEBUFF2 {
        return Ok(());
    }
    let mut to_file = IoCache::new(DISK_BUFFER_SIZE);
    while chunks.len() > MERGEBUFF2 {
        t_file.flush(thd)?;
        to_file.write_again();
        let mut merged = Vec::new();
        let mut i = 0;
        while i < chunks.len() - MERGEBUFF * 3 / 2 {
            merged.push(merge_buffers(thd, t_file, &mut to_file, &mut chunks[i..i + MERGEBUFF])?);
            i += MERGEBUFF;
        }
        merged.push(merge_buffers(thd, t_file, &mut to_file, &mut chunks[i..])?);
        std::mem::swap(t_file, &mut to_file);
        *chunks = merged;
    }
    Ok(())
}

/// `read_to_buffer`: reads as many whole records of a run as fit in its memory; `false` if there are none any more.
fn read_to_buffer(
    thd: &mut Thd,
    from: &IoCache,
    chunk: &mut MergeChunk,
    param: &SortParam,
    memory: &mut [u8],
    file_end: u64,
) -> Result<bool, Reported> {
    if chunk.rowcount == 0 {
        return Ok(false);
    }
    let start = chunk.buffer.start;
    let varlen_keys = param.using_varlen_keys();
    if !param.using_packed_addons() && !varlen_keys {
        let count = chunk.max_keys.min(chunk.rowcount);
        if count == 0 {
            return Err(out_of_sort_memory(thd));
        }
        let length = param.max_record_length() as usize * count as usize;
        from.pread(thd, &mut memory[start..start + length], chunk.file_position)?;
        chunk.valid_end = start + length;
        chunk.was_read(length, count);
        return Ok(true);
    }
    let length = (file_end - chunk.file_position).min(chunk.buffer.len() as u64) as usize;
    from.pread(thd, &mut memory[start..start + length], chunk.file_position)?;
    chunk.valid_end = start + length;
    let records = &memory[start..start + length];
    let (mut at, mut count, mut beyond) = (0, 0, 0);
    // The last record is most likely cut.
    while count < chunk.rowcount {
        let rest = &records[at..];
        if varlen_keys && rest.len() <= SIZE_OF_LENGTH_FIELD {
            break;
        }
        let key = param.key_length(rest);
        if key >= rest.len() || param.using_packed_addons() && key + SIZE_OF_LENGTH_FIELD >= rest.len() {
            break;
        }
        let (length, _) = param.record_lengths(rest);
        if length > rest.len() {
            // If it is the first, its key is enough for merging: the rest goes from file to file when it is written.
            if count == 0 {
                (count, beyond) = (1, length);
            }
            break;
        }
        at += length;
        count += 1;
    }
    if count == 0 {
        return Err(out_of_sort_memory(thd));
    }
    chunk.was_read(at + beyond, count);
    Ok(true)
}

/// `copy_row`: writes a part of the current record of a run; what is not in memory comes from its file.
fn copy_row(
    thd: &mut Thd,
    to: &mut IoCache,
    from: &IoCache,
    chunk: &MergeChunk,
    memory: &[u8],
    part: Range<usize>,
) -> Result<(), Reported> {
    let start = chunk.current_key + part.start;
    let in_memory = part.len().min(chunk.valid_end.saturating_sub(start));
    to.write(thd, &memory[start..start + in_memory])?;
    let mut rest = part.len() - in_memory;
    if rest == 0 {
        return Ok(());
    }
    let mut buf = [0; 4096];
    while rest > 0 {
        let piece = &mut buf[..rest.min(4096)];
        from.pread(thd, piece, chunk.file_position - rest as u64)?;
        to.write(thd, piece)?;
        rest -= piece.len();
    }
    Ok(())
}

/// `merge_buffers`: merges runs into one at the end of `to`. Without `include_keys` only what was behind the keys is written.
fn merge_buffers(
    thd: &mut Thd,
    param: &SortParam,
    from: &IoCache,
    to: &mut IoCache,
    memory: &mut [u8],
    chunks: &mut [MergeChunk],
    include_keys: bool,
) -> Result<MergeChunk, Reported> {
    thd.shared.status.filesort_merge_passes.add(1);
    let start = to.tell();
    let file_end = from.tell();
    let mut max_rows = param.max_rows;
    let maxcount = u64::from(param.max_rows_per_buffer) / chunks.len() as u64;
    let piece = memory.len() / chunks.len();
    let greater = |memory: &[u8], a: &MergeChunk, b: &MergeChunk| {
        param.is_less(&memory[b.current_key..], &memory[a.current_key..])
    };
    let mut queue = PriorityQueue::with_capacity(chunks.len());
    for i in 0..chunks.len() {
        let chunk = &mut chunks[i];
        chunk.buffer = i * piece..(i + 1) * piece;
        chunk.max_keys = maxcount;
        read_to_buffer(thd, from, chunk, param, memory, file_end)?;
        chunk.max_keys = chunk.mem_count;
        queue.push(i, |&a, &b| greater(memory, &chunks[a], &chunks[b]));
    }
    // The key written last.
    let mut last_key: Option<Vec<u8>> = None;
    let is_new = |last_key: &mut Option<Vec<u8>>, key: &[u8]| {
        if last_key.as_ref().is_some_and(|last| !param.is_less(last, key)) {
            return false;
        }
        let last = last_key.get_or_insert_default();
        last.clear();
        last.extend_from_slice(key);
        true
    };
    let done = |max_rows| MergeChunk::new(start, param.max_rows - max_rows);
    while queue.len() > 1 {
        thd.check_killed()?;
        loop {
            let i = queue.top();
            let record = &memory[chunks[i].current_key..];
            let (length, rest) = param.record_lengths(record);
            let key = length - rest;
            if !param.remove_duplicates || is_new(&mut last_key, &record[..key]) {
                let part = if include_keys { 0 } else { key }..length;
                copy_row(thd, to, from, &chunks[i], memory, part)?;
                max_rows -= 1;
                if max_rows == 0 {
                    return Ok(done(max_rows));
                }
            }
            chunks[i].current_key += length;
            chunks[i].mem_count -= 1;
            if chunks[i].mem_count == 0 && !read_to_buffer(thd, from, &mut chunks[i], param, memory, file_end)? {
                queue.pop(|&a, &b| greater(memory, &chunks[a], &chunks[b]));
                reuse_freed_buff(chunks, i, &queue);
                break;
            }
            queue.update_top(|&a, &b| greater(memory, &chunks[a], &chunks[b]));
        }
    }
    // The rest of the last run, which now has all of the memory.
    let chunk = &mut chunks[queue.top()];
    chunk.buffer = 0..memory.len();
    chunk.max_keys = param.max_rows_per_buffer.into();
    let mut is_first = true;
    loop {
        for _ in 0..chunk.mem_count {
            let record = &memory[chunk.current_key..];
            let (length, rest) = param.record_lengths(record);
            let key = length - rest;
            // Within a run there are no duplicates.
            let check = param.remove_duplicates && std::mem::take(&mut is_first);
            if !check || is_new(&mut last_key, &record[..key]) {
                let part = if include_keys { 0 } else { key }..length;
                copy_row(thd, to, from, chunk, memory, part)?;
                max_rows -= 1;
                if max_rows == 0 {
                    return Ok(done(max_rows));
                }
            }
            chunk.current_key += length;
        }
        if !read_to_buffer(thd, from, chunk, param, memory, file_end)? {
            return Ok(done(max_rows));
        }
    }
}
