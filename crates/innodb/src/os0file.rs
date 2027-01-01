// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/os/os0file.cc, storage/innobase/include/os0file.h.
//! Files: opening them as `innodb_flush_method` says, reading and writing at an offset, making them grow.

#![allow(unsafe_code)]

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::*};

use crate::db0err::*;
use crate::ib_log;
use crate::ut0ut::srv_fatal_error;
use errors::*;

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

/// `srv_is_being_started`
pub static srv_is_being_started: AtomicBool = AtomicBool::new(false);

pub const OS_FILE_NOT_FOUND: i32 = 71;
pub const OS_FILE_DISK_FULL: i32 = 72;
pub const OS_FILE_ALREADY_EXISTS: i32 = 73;
pub const OS_FILE_PATH_ERROR: i32 = 74;
pub const OS_FILE_ACCESS_VIOLATION: i32 = 81;
pub const OS_FILE_NAME_TOO_LONG: i32 = 82;
pub const OS_FILE_TOO_MANY_OPENED: i32 = 83;
pub const OS_FILE_ERROR_MAX: i32 = 100;

/// `os_file_get_last_error`: InnoDB's number for an error, which the log explains.
pub fn os_file_get_last_error(e: &io::Error, report_all_errors: bool) -> i32 {
    let err = e.raw_os_error().unwrap_or(0);
    if report_all_errors || (err != libc::ENOSPC && err != libc::EEXIST) {
        let text = format!("Operating system error number {err} in a file operation.");
        ib_log!(Error, ER_IB_MSG_767, &text);
        match err {
            libc::ENOENT => {
                ib_log!(
                    Error,
                    ER_IB_MSG_768,
                    "The error means the system cannot find the path specified."
                );
                if srv_is_being_started.load(Relaxed) {
                    let text = "If you are installing InnoDB, remember that you must create directories yourself, InnoDB does not \
                                create them.";
                    ib_log!(Error, ER_IB_MSG_769, text);
                }
            }
            libc::EACCES => {
                let text = "The error means mysqld does not have the access rights to the directory.";
                ib_log!(Error, ER_IB_MSG_770, text);
            }
            _ => {
                let text = format!("Error number {err} means '{}'", error_log::my_strerror(e));
                ib_log!(Error, ER_IB_MSG_771, &text);
                let text = "Refer to your operating system documentation for operating system error code information.";
                ib_log!(Information, ER_IB_MSG_772, text);
            }
        }
    }
    match err {
        libc::ENOSPC => OS_FILE_DISK_FULL,
        libc::ENOENT => OS_FILE_NOT_FOUND,
        libc::EEXIST => OS_FILE_ALREADY_EXISTS,
        libc::EXDEV | libc::ENOTDIR | libc::EISDIR => OS_FILE_PATH_ERROR,
        libc::EACCES => OS_FILE_ACCESS_VIOLATION,
        libc::ENAMETOOLONG => OS_FILE_NAME_TOO_LONG,
        libc::EMFILE => OS_FILE_TOO_MANY_OPENED,
        err => OS_FILE_ERROR_MAX + err,
    }
}

/// `os_file_handle_error`, `os_file_handle_error_no_exit`: the log tells of an error; one that nothing foresees can end the server.
pub fn os_file_handle_error(e: &io::Error, name: &str, operation: &str, should_exit: bool) {
    match os_file_get_last_error(e, false) {
        OS_FILE_DISK_FULL => {
            let text = format!("Encountered a problem with file '{name}'");
            ib_log!(Error, ER_IB_MSG_819, &text);
            ib_log!(
                Error,
                ER_IB_MSG_820,
                "Disk is full. Try to clean the disk to free space."
            );
        }
        OS_FILE_PATH_ERROR | OS_FILE_ALREADY_EXISTS | OS_FILE_ACCESS_VIOLATION | OS_FILE_NAME_TOO_LONG => {}
        err => {
            let end = if should_exit { " Cannot continue operation" } else { "" };
            let text = format!("File {name}: '{operation}' returned OS error {err}.{end}");
            ib_log!(Error, ER_IB_MSG_821, &text);
            if should_exit {
                srv_fatal_error();
            }
        }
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
