// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/log/log0log.cc, storage/innobase/log/log0buf.cc,
// storage/innobase/log/log0write.cc, storage/innobase/log/log0chkp.cc, storage/innobase/log/log0files_governor.cc,
// storage/innobase/log/log0files_finder.cc.
//! The redo log while the server runs.
//!
//! MySQL has a lock-free buffer and four threads for it; the files are the same with less. A mini-transaction appends
//! its records to the buffer under one mutex, and takes the mutex of the flush order before it leaves the first, so
//! that pages come to the flush list in the order of the log. Whoever needs the log on the disk writes all there is; the
//! others who wait for that find it done.

use std::collections::VecDeque;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::time::Duration;

use crate::buf0buf::*;
use crate::db0err::*;
use crate::dict0persist::dict_persist_to_dd_table_buffer;
use crate::fil0fil::*;
use crate::log0files_io::*;
use crate::os0file::*;
use crate::srv0srv::*;
use crate::sync0debug::*;
use crate::sync0sync::*;
use crate::sync0types::*;
use crate::univ::*;
use crate::ut0mem::*;

const BLOCK: u64 = OS_FILE_LOG_BLOCK_SIZE as u64;
/// Records that wait to be written before the mini-transactions have to
const LOG_BUFFER_LIMIT: usize = 16 * 1024 * 1024;
/// A buffer that has grown larger than this is given back once it is empty.
const LOG_BUFFER_KEEP: usize = 1024 * 1024;

struct log_buffer_t {
    /// Blocks from `start` on, up to `lsn`
    data: Vec<u8>,
    start: lsn_t,
    lsn: lsn_t,
    /// An empty buffer for the next change over
    spare: Vec<u8>,
}

impl log_buffer_t {
    /// `log_buffer_write`
    fn append(&mut self, mut s: &[u8]) {
        let first = self.data.len() / OS_FILE_LOG_BLOCK_SIZE;
        loop {
            let used = self.data.len() % OS_FILE_LOG_BLOCK_SIZE;
            let n = s.len().min(LOG_BLOCK_DATA_END - used);
            self.data.extend_from_slice(&s[..n]);
            if used + n == LOG_BLOCK_DATA_END {
                self.data.extend_from_slice(&[0; LOG_BLOCK_TRL_SIZE]);
                let next = self.start + self.data.len() as u64;
                self.data.extend_from_slice(&log_block_init(next));
            }
            s = &s[n..];
            if s.is_empty() {
                break;
            }
        }
        let last = self.data.len() / OS_FILE_LOG_BLOCK_SIZE;
        if last != first {
            // log_buffer_set_first_record_group
            let o = self.data.len() % OS_FILE_LOG_BLOCK_SIZE;
            log_block_set_first_rec_group(&mut self.data[last * OS_FILE_LOG_BLOCK_SIZE..], o);
        }
        self.lsn = self.start + self.data.len() as u64;
    }

    /// Takes out all blocks, ready for the disk; the last one, if it is not full, stays here too.
    fn take(&mut self) -> (Vec<u8>, lsn_t) {
        let len = self.data.len();
        let part = len % OS_FILE_LOG_BLOCK_SIZE;
        let mut next = std::mem::take(&mut self.spare);
        next.clear();
        next.extend_from_slice(&self.data[len - part..]);
        let mut out = std::mem::replace(&mut self.data, next);
        let start = self.start;
        self.start += (len - part) as u64;
        // A block without data is not written.
        out.resize(
            if part == LOG_BLOCK_HDR_SIZE {
                len - part
            } else {
                (len - part) + OS_FILE_LOG_BLOCK_SIZE
            },
            0,
        );
        if part > LOG_BLOCK_HDR_SIZE {
            log_block_set_data_len(&mut out[len - part..], part);
        }
        (out, start)
    }
}

#[derive(Clone, Debug)]
pub struct log_file_t {
    pub id: u64,
    pub start_lsn: lsn_t,
    pub size: u64,
    pub header: Log_file_header,
}

impl log_file_t {
    pub fn end_lsn(&self) -> lsn_t {
        self.start_lsn + self.size - LOG_FILE_HDR_SIZE
    }

    pub fn contains(&self, lsn: lsn_t) -> bool {
        (self.start_lsn..self.end_lsn()).contains(&lsn)
    }

    pub fn offset(&self, lsn: lsn_t) -> u64 {
        lsn - self.start_lsn + LOG_FILE_HDR_SIZE
    }
}

/// `log_files_t`, `Log_files_dict`: the files, oldest first, and the newest one opened
pub(crate) struct log_files_t {
    dir: PathBuf,
    files: VecDeque<log_file_t>,
    current: File,
    /// Numbers of files that are no longer needed, renamed to wait for their next use
    unused: Vec<u64>,
    next_file_size: u64,
    /// The next checkpoint goes to the first of the two blocks.
    next_checkpoint_first: bool,
}

fn open_log_file(path: &Path) -> DbResult<File> {
    os_file_create(path, false, OS_LOG_FILE, srv_read_only_mode()).map_err(|e| os_file_error(&e))
}

/// `log_files_find_and_analyze`: the log files in `dir`, which must follow each other. Unused ones come beside them.
pub fn log_files_find(dir: &Path) -> DbResult<(Vec<log_file_t>, Vec<u64>)> {
    let (mut files, mut unused) = (Vec::new(), Vec::new());
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok((files, unused));
    };
    for e in entries.flatten() {
        match log_file_parse_name(&e.file_name().to_string_lossy()) {
            Some((id, true)) => unused.push(id),
            Some((id, false)) => {
                let f = open_log_file(&e.path())?;
                let size = f.metadata().map_err(|e| os_file_error(&e))?.len();
                let mut b = [0; OS_FILE_LOG_BLOCK_SIZE];
                os_file_read(&f, &mut b, 0)?;
                let header = Log_file_header::read(&b).ok_or(dberr_t::DB_CORRUPTION)?;
                if header.format != LOG_FORMAT_CURRENT {
                    return Err(dberr_t::DB_UNSUPPORTED);
                }
                let start_lsn = header.start_lsn;
                files.push(log_file_t {
                    id,
                    start_lsn,
                    size,
                    header,
                });
            }
            None => (),
        }
    }
    files.sort_by_key(|f| f.id);
    let follow = |w: &[log_file_t]| {
        w[1].id == w[0].id + 1
            && w[1].start_lsn == w[0].end_lsn()
            && w[1].header.log_uuid == w[0].header.log_uuid
            && w[0].start_lsn.is_multiple_of(BLOCK)
    };
    if !files.windows(2).all(follow) {
        return Err(dberr_t::DB_CORRUPTION);
    }
    if let Some(last) = files.last() {
        let flags = last.header.flags;
        if flags & LOG_HEADER_FLAG_NOT_INITIALIZED != 0 {
            files.clear();
        } else if flags & (LOG_HEADER_FLAG_CRASH_UNSAFE | LOG_HEADER_FLAG_FILE_FULL) != 0 {
            // Redo was switched off when the server stopped, or the newest file is missing.
            return Err(dberr_t::DB_CORRUPTION);
        }
    }
    Ok((files, unused))
}

/// Writes the four blocks at the start of a file.
fn write_file_head(f: &File, header: &Log_file_header, checkpoint: Option<lsn_t>) -> DbResult<()> {
    let mut b = vec![0; LOG_FILE_HDR_SIZE as usize];
    b[..OS_FILE_LOG_BLOCK_SIZE].copy_from_slice(&header.write());
    if let Some(lsn) = checkpoint {
        let o = LOG_CHECKPOINT_1 as usize;
        b[o..o + OS_FILE_LOG_BLOCK_SIZE].copy_from_slice(&log_checkpoint_header_write(lsn));
    }
    os_file_write(f, &b, 0)
}

impl log_files_t {
    /// A file of the size that the next ones have. One that could not be made whole goes: MySQL does not start with it.
    fn sized_file(&self, path: &Path, is_new: bool) -> DbResult<File> {
        let io = |e: std::io::Error| os_file_error(&e);
        let f = os_file_create(path, is_new, OS_LOG_FILE, false).map_err(io)?;
        let (len, size) = (f.metadata().map_err(io)?.len(), self.next_file_size);
        let sized = match len < size {
            true => os_file_set_size(&f, len, size - len),
            false => f.set_len(size).map_err(io),
        };
        if sized.is_err() {
            let _ = std::fs::remove_file(path);
        }
        sized.map(|()| f)
    }

    /// `log_files_next_unused_id`: a number that no file has
    fn next_unused_id(&self) -> u64 {
        let newest = self.files.back().expect("the log has a file").id;
        self.unused.iter().copied().fold(newest, u64::max) + 1
    }

    /// Takes the room for the whole log, as far as the disk has it: a log that cannot go on ends the server.
    fn create_unused(&mut self) {
        while self.files.len() + self.unused.len() < LOG_N_FILES as usize {
            let id = self.next_unused_id();
            let path = log_file_path_for_unused_file(&self.dir, id);
            if self.sized_file(&path, true).is_err() {
                return;
            }
            self.unused.push(id);
        }
    }

    /// `log_files_create_next_as_unused_file`, `log_files_mark_current_file_as_full`
    fn create_next(&mut self) -> DbResult<()> {
        let last = self.files.back().expect("the log has a file").clone();
        let id = last.id + 1;
        let header = Log_file_header::new(last.end_lsn(), last.header.log_uuid);
        let (tmp, reused) = match self.unused.pop() {
            Some(old) => (log_file_path_for_unused_file(&self.dir, old), true),
            None => (log_file_path_for_unused_file(&self.dir, id), false),
        };
        let size = self.next_file_size;
        let f = self.sized_file(&tmp, !reused)?;
        write_file_head(&f, &header, None)?;
        os_file_flush(&f);
        let path = log_file_path(&self.dir, id);
        std::fs::rename(&tmp, &path).map_err(|e| os_file_error(&e))?;
        os_dir_flush(&path);
        // Only now: a full file must not be the newest.
        let mut full = last.header.clone();
        full.flags |= LOG_HEADER_FLAG_FILE_FULL;
        os_file_write(&self.current, &full.write(), 0)?;
        os_file_flush(&self.current);
        self.files.back_mut().unwrap().header = full;
        self.files.push_back(log_file_t {
            id,
            start_lsn: header.start_lsn,
            size,
            header,
        });
        self.current = f;
        Ok(())
    }

    fn write_blocks(&mut self, mut b: &[u8], mut lsn: lsn_t) -> DbResult<()> {
        while !b.is_empty() {
            let last = self.files.back().unwrap();
            if lsn == last.end_lsn() {
                self.create_next()?;
                continue;
            }
            let n = b.len().min((last.end_lsn() - lsn) as usize);
            os_file_write(&self.current, &b[..n], last.offset(lsn))?;
            b = &b[n..];
            lsn += n as u64;
        }
        Ok(())
    }

    /// `log_files_next_checkpoint`: writes the checkpoint to the file that has its position, and gives up the files
    /// before.
    fn write_checkpoint(&mut self, lsn: lsn_t) -> DbResult<()> {
        let i = self.files.iter().position(|f| f.contains(lsn));
        let i = i.ok_or(dberr_t::DB_ERROR)?;
        let other;
        let f = if i + 1 == self.files.len() {
            &self.current
        } else {
            other = open_log_file(&log_file_path(&self.dir, self.files[i].id))?;
            &other
        };
        let place = if self.next_checkpoint_first {
            LOG_CHECKPOINT_1
        } else {
            LOG_CHECKPOINT_2
        };
        os_file_write(f, &log_checkpoint_header_write(lsn), place)?;
        os_file_flush(f);
        self.next_checkpoint_first = !self.next_checkpoint_first;
        for _ in 0..i {
            let old = self.files.pop_front().unwrap();
            let path = log_file_path(&self.dir, old.id);
            if self.files.len() + self.unused.len() < LOG_N_FILES as usize && old.size == self.next_file_size {
                let id = self.next_unused_id();
                let to = log_file_path_for_unused_file(&self.dir, id);
                std::fs::rename(&path, &to).map_err(|e| os_file_error(&e))?;
                self.unused.push(id);
            } else {
                std::fs::remove_file(&path).map_err(|e| os_file_error(&e))?;
            }
        }
        Ok(())
    }
}

pub struct log_t {
    buf: ib_mutex_t<log_buffer_t>,
    /// Held from the end of the append to the entry of the pages in the flush list
    flush_order: ib_mutex_t<()>,
    /// `None`: nothing is written, since `srv_read_only_mode`
    files: ib_mutex_t<Option<log_files_t>>,
    lsn: AtomicU64,
    write_lsn: AtomicU64,
    flushed_to_disk_lsn: AtomicU64,
    last_checkpoint_lsn: AtomicU64,
    /// Log that may lie between the last checkpoint and the newest record
    capacity: u64,
    checkpoint_event: os_event_t,
}

static log_sys_global: Global<log_t> = Global::new();

#[inline]
pub fn log_sys() -> &'static log_t {
    log_sys_global.get()
}

/// Where a mini-transaction's records are in the log. The next one's pages wait for this to be dropped.
pub struct log_written_t {
    pub start_lsn: lsn_t,
    pub end_lsn: lsn_t,
    _order: ib_mutex_guard<'static, ()>,
}

/// `innodb_redo_log_capacity` to the size of a file
fn log_file_size(capacity: u64) -> u64 {
    capacity.clamp(LOG_CAPACITY_MIN, LOG_CAPACITY_MAX) / LOG_N_FILES
}

/// `log_files_create`: a new log that begins at `start_lsn`, a multiple of 512. Files that are there go.
pub fn log_files_create(root: &Path, start_lsn: lsn_t, capacity: u64, uuid: u32) -> DbResult<()> {
    let dir = root.join(LOG_DIRECTORY_NAME);
    std::fs::create_dir_all(&dir).map_err(|e| os_file_error(&e))?;
    for e in std::fs::read_dir(&dir).map_err(|e| os_file_error(&e))?.flatten() {
        if log_file_parse_name(&e.file_name().to_string_lossy()).is_some() {
            std::fs::remove_file(e.path()).map_err(|e| os_file_error(&e))?;
        }
    }
    let f = os_file_create(&log_file_path(&dir, 0), true, OS_LOG_FILE, false).map_err(|e| os_file_error(&e))?;
    os_file_set_size(&f, 0, log_file_size(capacity))?;
    let first = start_lsn + LOG_BLOCK_HDR_SIZE as u64;
    write_file_head(&f, &Log_file_header::new(start_lsn, uuid), Some(first))?;
    os_file_flush(&f);
    os_dir_flush(&log_file_path(&dir, 0));
    Ok(())
}

fn log_sys_create(
    buf: log_buffer_t,
    files: Option<log_files_t>,
    checkpoint_lsn: lsn_t,
    lsn: lsn_t,
    capacity: u64,
) -> &'static log_t {
    log_sys_global.set(log_t {
        buf: ib_mutex_t::new(SYNC_LOG_SN, buf),
        flush_order: ib_mutex_t::new(SYNC_LOG_CLOSER, ()),
        files: ib_mutex_t::new(SYNC_LOG_GOVERNOR_MUTEX, files),
        lsn: AtomicU64::new(lsn),
        write_lsn: AtomicU64::new(lsn),
        flushed_to_disk_lsn: AtomicU64::new(lsn),
        last_checkpoint_lsn: AtomicU64::new(checkpoint_lsn),
        capacity: capacity.clamp(LOG_CAPACITY_MIN, LOG_CAPACITY_MAX),
        checkpoint_event: os_event_t::new(),
    })
}

/// `log_start` in read-only mode: the log stays where it is.
pub(crate) fn log_start_read_only(lsn: lsn_t, capacity: u64) {
    let buf = log_buffer_t {
        data: Vec::new(),
        start: lsn,
        lsn,
        spare: Vec::new(),
    };
    log_sys_create(buf, None, lsn, lsn, capacity);
}

/// `log_start`: opens the log to be continued at `lsn`, up to which its records were applied. `scanned_lsn` is how far
/// blocks go that could be taken for a continuation.
pub fn log_start(
    root: &Path,
    checkpoint_lsn: lsn_t,
    lsn: lsn_t,
    scanned_lsn: lsn_t,
    capacity: u64,
) -> DbResult<&'static log_t> {
    let dir = root.join(LOG_DIRECTORY_NAME);
    let (mut files, unused) = log_files_find(&dir)?;
    while files.last().is_some_and(|f| f.start_lsn > lsn) {
        // The end of the log was cut off before this file.
        let f = files.pop().unwrap();
        std::fs::remove_file(log_file_path(&dir, f.id)).map_err(|e| os_file_error(&e))?;
    }
    let last = files.last_mut().filter(|f| f.contains(lsn)).ok_or(dberr_t::DB_ERROR)?;
    let current = open_log_file(&log_file_path(&dir, last.id))?;
    if last.header.flags & LOG_HEADER_FLAG_FILE_FULL != 0 {
        last.header.flags &= !LOG_HEADER_FLAG_FILE_FULL;
        os_file_write(&current, &last.header.write(), 0)?;
    }
    let start = lsn / BLOCK * BLOCK;
    let part = (lsn % BLOCK) as usize;
    let mut block = [0; OS_FILE_LOG_BLOCK_SIZE];
    if part > LOG_BLOCK_HDR_SIZE {
        os_file_read(&current, &mut block, last.offset(start))?;
    } else {
        block[..LOG_BLOCK_HDR_SIZE].copy_from_slice(&log_block_init(start));
    }
    let group = log_block_get_first_rec_group(&block);
    if group == 0 || group > part {
        log_block_set_first_rec_group(&mut block, part);
    }
    // A block in the buffer has no length until it is written.
    log_block_set_data_len(&mut block, 0);
    let mut old = start + BLOCK;
    while old < scanned_lsn.min(last.end_lsn()) {
        os_file_write(&current, &[0; OS_FILE_LOG_BLOCK_SIZE], last.offset(old))?;
        old += BLOCK;
    }
    os_file_flush(&current);
    let buf = log_buffer_t {
        data: block[..part].to_vec(),
        start,
        lsn,
        spare: Vec::new(),
    };
    let files = log_files_t {
        dir,
        files: files.into(),
        current,
        unused,
        next_file_size: log_file_size(capacity),
        next_checkpoint_first: false,
    };
    Ok(log_sys_create(buf, Some(files), checkpoint_lsn, lsn, capacity))
}

/// `log_sys_close`. Everything has been written.
pub fn log_sys_close() {
    log_sys_global.clear();
}

/// `log_write_up_to(lsn, true)`, for the buffer pool
pub fn log_write_up_to(lsn: lsn_t) {
    if let Some(log) = log_sys_global.try_get() {
        log.write_up_to(lsn, true);
    }
}

impl log_t {
    /// `log_get_lsn`
    #[inline]
    pub fn get_lsn(&self) -> lsn_t {
        self.lsn.load(Acquire)
    }

    pub fn flushed_to_disk_lsn(&self) -> lsn_t {
        self.flushed_to_disk_lsn.load(Acquire)
    }

    pub fn last_checkpoint_lsn(&self) -> lsn_t {
        self.last_checkpoint_lsn.load(Acquire)
    }

    /// `log_buffer_reserve`, `log_buffer_write`
    pub(crate) fn append(&'static self, records: &[u8]) -> log_written_t {
        assert!(!srv_read_only_mode(), "redo in read-only mode");
        let mut b = self.buf.enter();
        while b.data.len() > LOG_BUFFER_LIMIT {
            let lsn = b.lsn;
            drop(b);
            self.write_up_to(lsn, false);
            b = self.buf.enter();
        }
        let start_lsn = b.lsn;
        b.append(records);
        let end_lsn = b.lsn;
        self.lsn.store(end_lsn, Release);
        let order = self.flush_order.enter();
        drop(b);
        log_written_t {
            start_lsn,
            end_lsn,
            _order: order,
        }
    }

    /// `log_write_up_to`: the log is written to its files up to `lsn` at least, and on the disk with `flush`. A log that
    /// cannot be written stops the server.
    pub fn write_up_to(&self, lsn: lsn_t, flush: bool) {
        let done = || {
            let to = if flush {
                &self.flushed_to_disk_lsn
            } else {
                &self.write_lsn
            };
            to.load(Acquire) >= lsn
        };
        if done() {
            return;
        }
        let mut files = self.files.enter();
        if done() {
            return;
        }
        let Some(files) = &mut *files else { return };
        let mut upto = self.write_lsn.load(Acquire);
        if upto < lsn {
            let mut b = self.buf.enter();
            upto = b.lsn;
            let (mut out, start) = b.take();
            drop(b);
            for block in out.as_chunks_mut::<OS_FILE_LOG_BLOCK_SIZE>().0 {
                if Log_data_block_header::read(block).data_len == 0 {
                    log_block_set_data_len(block, OS_FILE_LOG_BLOCK_SIZE);
                }
                log_block_store_checksum(block);
            }
            if let Err(e) = files.write_blocks(&out, start) {
                // Who came next would write behind a gap, and recovery ends there.
                ib_fatal(&format!("cannot write the redo log: {e}"));
            }
            if out.capacity() <= LOG_BUFFER_KEEP {
                self.buf.enter().spare = out;
            }
            self.write_lsn.store(upto, Release);
        }
        if flush {
            if srv_unix_file_flush_method() != srv_unix_flush_t::NOSYNC {
                os_file_flush(&files.current);
            }
            self.flushed_to_disk_lsn.store(upto, Release);
        }
    }

    /// `log_buffer_flush_to_disk`
    pub fn flush_to_disk(&self) {
        self.write_up_to(self.get_lsn(), true);
    }

    /// `log_checkpoint`: everything before the first change that is not yet in the files is done with. True if the
    /// checkpoint moved.
    pub fn checkpoint(&self) -> bool {
        if srv_read_only_mode() {
            return false;
        }
        let limit = dict_persist_to_dd_table_buffer();
        let b = self.buf.enter();
        let lsn = b.lsn.min(limit);
        // Who has appended is in the flush list before the next one gets in here.
        let order = self.flush_order.enter();
        drop(b);
        let lsn = buf_pool().oldest_modification().unwrap_or(lsn).min(lsn);
        drop(order);
        if lsn <= self.last_checkpoint_lsn() {
            return false;
        }
        self.write_up_to(lsn, true);
        fil_flush_file_spaces();
        let mut files = self.files.enter();
        if lsn <= self.last_checkpoint_lsn() {
            return false;
        }
        let Some(files) = &mut *files else { return false };
        // A position at the very end of a file has no block yet.
        while files.files.back().unwrap().end_lsn() <= lsn {
            if let Err(e) = files.create_next() {
                ib_fatal(&format!("cannot create a redo log file: {e}"));
            }
        }
        if let Err(e) = files.write_checkpoint(lsn) {
            ib_fatal(&format!("cannot write a checkpoint: {e}"));
        }
        self.last_checkpoint_lsn.store(lsn, Release);
        true
    }

    /// `log_make_latest_checkpoint`: writes all dirty pages first. The caller has no latch.
    pub fn make_checkpoint_at_latest(&self) {
        dict_persist_to_dd_table_buffer();
        self.flush_to_disk();
        buf_pool().flush_sync(lsn_t::MAX);
        self.checkpoint();
    }

    fn age(&self) -> u64 {
        self.get_lsn() - self.last_checkpoint_lsn()
    }

    /// `log_free_check`: before a mini-transaction that changes pages, with no latch held. Waits while the log is full.
    #[inline]
    pub fn free_check(&self) {
        if self.age() > self.capacity / 4 * 3 {
            self.free_check_wait();
        }
    }

    #[cold]
    fn free_check_wait(&self) {
        sync_check_none();
        self.checkpoint_event.set();
        while self.age() > self.capacity / 8 * 7 {
            let target = self.get_lsn() - self.capacity / 2;
            buf_pool().flush_lists(usize::MAX, target);
            if !self.checkpoint() {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

/// The thread that brings the log to the disk once a second and moves the checkpoint
pub struct log_checkpointer {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl log_checkpointer {
    pub fn start() -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let log = log_sys();
        let thread = std::thread::Builder::new()
            .name("ib_log_checkpt".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                ib_thread(|| {
                    psi::run_thread("thread/innodb/log_checkpointer_thread", || {
                        while !s.load(Acquire) {
                            if let Some(files) = &mut *log.files.enter() {
                                files.create_unused();
                            }
                            log.checkpoint_event.wait_for(Duration::from_secs(1));
                            log.flush_to_disk();
                            // The oldest pages go first, so that the log does not fill up.
                            if log.age() > log.capacity / 2 {
                                buf_pool().flush_lists(usize::MAX, log.get_lsn() - log.capacity / 4);
                            }
                            log.checkpoint();
                        }
                    })
                })
            })?;
        Ok(log_checkpointer {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for log_checkpointer {
    fn drop(&mut self) {
        self.stop.store(true, Release);
        log_sys().checkpoint_event.set();
        if let Some(t) = self.thread.take()
            && t.join().is_err()
            && !std::thread::panicking()
        {
            panic!("the log checkpointer died");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_file_that_waits_has_a_name_of_its_own() {
        let root = std::env::temp_dir().join(format!("log0log-{}", std::process::id()));
        log_files_create(&root, 8192, LOG_CAPACITY_MIN, 1).unwrap();
        let dir = root.join(LOG_DIRECTORY_NAME);
        let (files, unused) = log_files_find(&dir).unwrap();
        let mut log = log_files_t {
            current: open_log_file(&log_file_path(&dir, 0)).unwrap(),
            files: files.into(),
            unused,
            next_file_size: log_file_size(LOG_CAPACITY_MIN),
            next_checkpoint_first: false,
            dir,
        };
        for _ in 0..2 * LOG_N_FILES {
            log.create_unused();
            log.create_next().unwrap();
            let start = log.files.back().unwrap().start_lsn;
            log.write_checkpoint(start + LOG_BLOCK_HDR_SIZE as u64).unwrap();
        }
        for _ in 1..LOG_N_FILES {
            log.create_next().unwrap();
        }
        assert_eq!(log_files_find(&log.dir).unwrap().0.len() as u64, LOG_N_FILES);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
