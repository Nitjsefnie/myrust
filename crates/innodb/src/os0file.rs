// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/os/os0file.cc, storage/innobase/include/os0file.h.
//! Files: opening them as `innodb_flush_method` says, reading and writing at an offset, making them grow.

#![allow(unsafe_code)]

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::*};

use crate::db0err::*;

/// `innodb_flush_method`
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[repr(u8)]
pub enum srv_unix_flush_t {
    FSYNC = 0,
    O_DSYNC,
    LITTLESYNC,
    NOSYNC,
    #[default]
    O_DIRECT,
    O_DIRECT_NO_FSYNC,
}

static SRV_FLUSH_METHOD: AtomicU8 = AtomicU8::new(srv_unix_flush_t::O_DIRECT as u8);

pub fn srv_unix_file_flush_method_set(m: srv_unix_flush_t) {
    SRV_FLUSH_METHOD.store(m as u8, Relaxed);
}

pub fn srv_unix_file_flush_method() -> srv_unix_flush_t {
    use srv_unix_flush_t::*;
    match SRV_FLUSH_METHOD.load(Relaxed) {
        0 => FSYNC,
        1 => O_DSYNC,
        2 => LITTLESYNC,
        3 => NOSYNC,
        4 => O_DIRECT,
        _ => O_DIRECT_NO_FSYNC,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum os_file_type {
    OS_DATA_FILE,
    OS_LOG_FILE,
    OS_DBLWR_FILE,
}
pub use os_file_type::*;

pub static os_n_file_reads: AtomicU64 = AtomicU64::new(0);
pub static os_n_file_writes: AtomicU64 = AtomicU64::new(0);
pub static os_n_fsyncs: AtomicU64 = AtomicU64::new(0);
pub static os_file_n_bytes_read: AtomicU64 = AtomicU64::new(0);
pub static os_file_n_bytes_written: AtomicU64 = AtomicU64::new(0);

pub fn os_file_error(e: &io::Error) -> dberr_t {
    match e.raw_os_error() {
        Some(libc::ENOSPC | libc::EDQUOT) => dberr_t::DB_OUT_OF_DISK_SPACE,
        Some(libc::EEXIST) => dberr_t::DB_TABLESPACE_EXISTS,
        Some(libc::ENOENT) => dberr_t::DB_CANNOT_OPEN_FILE,
        Some(libc::ENAMETOOLONG) => dberr_t::DB_TOO_LONG_PATH,
        _ => dberr_t::DB_IO_ERROR,
    }
}

/// `os_file_create`. Direct I/O is given up silently where the file system has none.
pub fn os_file_create(path: &Path, create: bool, typ: os_file_type, read_only: bool) -> io::Result<File> {
    use srv_unix_flush_t::*;
    let method = srv_unix_file_flush_method();
    let mut o = OpenOptions::new();
    o.read(true).write(!read_only).create_new(create);
    o.mode(0o640);
    let mut flags = 0;
    if typ != OS_LOG_FILE && matches!(method, O_DIRECT | O_DIRECT_NO_FSYNC) {
        flags |= libc::O_DIRECT;
    }
    if typ == OS_LOG_FILE && method == O_DSYNC {
        flags |= libc::O_SYNC;
    }
    o.custom_flags(flags);
    match o.open(path) {
        Err(e) if e.raw_os_error() == Some(libc::EINVAL) && flags & libc::O_DIRECT != 0 => {
            o.create_new(false).custom_flags(0).open(path)
        }
        r => r,
    }
}

pub fn os_file_read(f: &File, buf: &mut [u8], offset: u64) -> DbResult<()> {
    os_n_file_reads.fetch_add(1, Relaxed);
    os_file_n_bytes_read.fetch_add(buf.len() as u64, Relaxed);
    f.read_exact_at(buf, offset).map_err(|e| {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            dberr_t::DB_FILE_READ_BEYOND_SIZE
        } else {
            os_file_error(&e)
        }
    })
}

pub fn os_file_write(f: &File, buf: &[u8], offset: u64) -> DbResult<()> {
    os_n_file_writes.fetch_add(1, Relaxed);
    os_file_n_bytes_written.fetch_add(buf.len() as u64, Relaxed);
    f.write_all_at(buf, offset).map_err(|e| os_file_error(&e))
}

/// `os_file_flush`. After a failed fsync the kernel may have dropped the data: InnoDB stops rather than go on.
pub fn os_file_flush(f: &File) {
    os_n_fsyncs.fetch_add(1, Relaxed);
    if let Err(e) = f.sync_all() {
        panic!("InnoDB: fsync() failed: {e}");
    }
}

/// Makes the file `len` bytes long from `start` on, with the space taken from the file system: `posix_fallocate`.
pub fn os_file_set_size(f: &File, start: u64, len: u64) -> DbResult<()> {
    if len == 0 {
        return Ok(());
    }
    // SAFETY: a system call on an open file.
    let r = unsafe { libc::posix_fallocate(f.as_raw_fd(), start as libc::off_t, len as libc::off_t) };
    match r {
        0 => Ok(()),
        libc::EINVAL | libc::EOPNOTSUPP | libc::EINTR => f.set_len(start + len).map_err(|e| os_file_error(&e)),
        e => Err(os_file_error(&io::Error::from_raw_os_error(e))),
    }
}

/// Makes the entry of a file made or renamed last: `os_file_fsync_posix` of the directory.
pub fn os_dir_flush(path: &Path) {
    if let Some(d) = path.parent()
        && let Ok(f) = File::open(d)
    {
        let _ = f.sync_all();
    }
}
