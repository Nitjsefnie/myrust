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
use std::time::Duration;

use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, LogLevel, log_message};
use errors::*;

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

/// By the number of a [`srv_unix_flush_t`]
pub fn srv_unix_file_flush_method_set(m: u8) {
    SRV_FLUSH_METHOD.store(m, Relaxed);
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

/// `os_is_o_direct_supported`: whether the file system of the data directory has direct I/O
pub fn os_is_o_direct_supported(datadir: &Path) -> bool {
    let path = datadir.join("o_direct_test");
    let mut o = OpenOptions::new();
    o.write(true).create(true).truncate(true).mode(0o700);
    let file = o.custom_flags(libc::O_DIRECT).open(&path);
    // Without support the file is there all the same.
    if file.is_ok() || file.as_ref().is_err_and(|e| e.raw_os_error() == Some(libc::EINVAL)) {
        let _ = std::fs::remove_file(&path);
    }
    file.is_ok()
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

pub fn ib_log(level: LogLevel, code: u32, text: &str) {
    log_message(level, code, "InnoDB", &[text.into()]);
}

/// Of `os_file_get_last_error_low`: what it says of an error of the system
pub(crate) fn os_file_log_error(e: &io::Error) {
    let n = e.raw_os_error().unwrap_or(0);
    let text = format!("Operating system error number {n} in a file operation.");
    ib_log(ERROR_LEVEL, ER_IB_MSG_767, &text);
    match n {
        libc::ENOENT => {
            let text = "The error means the system cannot find the path specified.";
            ib_log(ERROR_LEVEL, ER_IB_MSG_768, text);
        }
        libc::EACCES => {
            let text = "The error means mysqld does not have the access rights to the directory.";
            ib_log(ERROR_LEVEL, ER_IB_MSG_770, text);
        }
        _ => {
            let text = format!("Error number {n} means '{}'", error_log::my_strerror(e));
            ib_log(ERROR_LEVEL, ER_IB_MSG_771, &text);
        }
    }
}

/// `os_file_lock`: no other server may write the file. The lock is the process's and ends as soon as it closes the file,
/// also where it had opened it a second time.
fn os_file_lock(f: &File, path: &Path) -> io::Result<()> {
    // SAFETY: a structure of numbers, for which 0 is a value.
    let mut lk: libc::flock = unsafe { std::mem::zeroed() };
    lk.l_type = libc::F_WRLCK as libc::c_short;
    lk.l_whence = libc::SEEK_SET as libc::c_short;
    // SAFETY: a system call on an open file with a valid argument.
    if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_SETLK, &raw const lk) } != -1 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    let errno = e.raw_os_error().unwrap_or(0);
    let text = format!("Unable to lock {} error: {errno}", path.display());
    ib_log(ERROR_LEVEL, ER_IB_MSG_749, &text);
    if matches!(errno, libc::EAGAIN | libc::EACCES) {
        let text = "Check that you do not already have another mysqld process using the same InnoDB data or log files.";
        ib_log(INFORMATION_LEVEL, ER_IB_MSG_750, text);
    }
    Err(e)
}

/// `os_file_create` with `OS_FILE_OPEN_RETRY`: waits 100 seconds for a server that is still ending.
pub fn os_file_open_retry(path: &Path, typ: os_file_type, read_only: bool) -> io::Result<File> {
    let f = os_file_open(path, false, typ, read_only)?;
    if read_only {
        return Ok(f);
    }
    let Err(mut e) = os_file_lock(&f, path) else {
        return Ok(f);
    };
    ib_log(INFORMATION_LEVEL, ER_IB_MSG_780, "Retrying to lock the first data file");
    for _ in 0..100 {
        std::thread::sleep(Duration::from_secs(1));
        match os_file_lock(&f, path) {
            Ok(()) => return Ok(f),
            Err(again) => e = again,
        }
    }
    ib_log(INFORMATION_LEVEL, ER_IB_MSG_781, "Unable to open the first data file");
    Err(e)
}

/// `os_file_create`: a file that is opened for writing is locked.
pub fn os_file_create(path: &Path, create: bool, typ: os_file_type, read_only: bool) -> io::Result<File> {
    let f = os_file_open(path, create, typ, read_only)?;
    if !read_only {
        os_file_lock(&f, path)?;
    }
    Ok(f)
}

/// Direct I/O is given up silently where the file system has none.
fn os_file_open(path: &Path, create: bool, typ: os_file_type, read_only: bool) -> io::Result<File> {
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
