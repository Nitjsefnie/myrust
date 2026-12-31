// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/mf_iocache.cc, mysys/mf_cache.cc, mysys/mf_tempfile.cc, mysys/mf_tempdir.cc.

//! Files of a statement (`IO_CACHE` after `open_cached_file`): written from start to end, then read, any number of times. What fits in the
//! buffer never gets a file, and the file has no name, so that it is gone with whoever had it. Of `IO_CACHE` only this is here: not the
//! shared cache of several threads, nor the one that is read while it grows.

use crate::sys_vars_hooks::text_of;
use crate::{GLOBAL, Reported, Thd};
use errors::{EE_CANTCREATEFILE, EE_EOFERR, EE_READ, EE_WRITE};
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// `TEMP_PREFIX`
const TEMP_PREFIX: &str = "MY";
/// A write goes to the file in whole ones of these.
pub const IO_SIZE: usize = 4096;
/// `DISK_BUFFER_SIZE`: the buffer of a file that is written much.
pub const DISK_BUFFER_SIZE: usize = 16 * IO_SIZE;
/// `READ_RECORD_BUFFER`: of one with a result.
pub const READ_RECORD_BUFFER: usize = 8 * IO_SIZE;

/// `my_tmpdir`: the directory for the next temporary file; those of the list take turns.
pub fn mysql_tmpdir() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let list = text_of(GLOBAL.tmpdir.get());
    let dirs: Vec<&str> = list.split(':').filter(|d| !d.is_empty()).collect();
    match dirs[..] {
        [] => std::env::temp_dir().to_string_lossy().into_owned(),
        [dir] => dir.to_owned(),
        _ => dirs[NEXT.fetch_add(1, Relaxed) % dirs.len()].to_owned(),
    }
}

/// `create_temp_file` with `UNLINK_FILE`: a file without a name, and the name that messages give it.
pub fn create_temp_file(thd: &mut Thd, dir: &str) -> Result<(File, String), Reported> {
    let dir = if dir.ends_with('/') {
        dir.to_owned()
    } else {
        format!("{dir}/")
    };
    let mut options = OpenOptions::new();
    options.read(true).write(true).mode(0o600);
    let opened = options.clone().custom_flags(libc::O_TMPFILE).open(&dir).or_else(|e| {
        // Some file systems have no files without a name.
        if !matches!(e.raw_os_error(), Some(libc::EOPNOTSUPP | libc::EISDIR | libc::EINVAL)) {
            return Err(e);
        }
        static NUMBER: AtomicUsize = AtomicUsize::new(0);
        loop {
            let name = format!(
                "{dir}{TEMP_PREFIX}{}-{}",
                std::process::id(),
                NUMBER.fetch_add(1, Relaxed)
            );
            match options.clone().create_new(true).open(&name) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                opened => return opened.and_then(|file| std::fs::remove_file(&name).map(|()| file)),
            }
        }
    });
    match opened {
        Ok(file) => {
            crate::status_vars::GLOBAL_STATUS.my_tmp_file_created.add(1);
            let name = format!("{dir}{TEMP_PREFIX}fd={}", file.as_raw_fd());
            Ok((file, name))
        }
        Err(e) => Err(file_error(thd, EE_CANTCREATEFILE, &format!("{dir}{TEMP_PREFIX}"), &e)),
    }
}

/// `MyOsError`
pub fn file_error(thd: &mut Thd, code: u32, name: &str, error: &io::Error) -> Reported {
    let text = error_log::my_strerror(error);
    thd.my_error(
        code,
        &[name.into(), error.raw_os_error().unwrap_or(0).into(), (&text).into()],
    )
}

/// `IO_CACHE`
#[derive(Debug)]
pub struct IoCache {
    file: Option<(File, String)>,
    /// Bytes that go to the file, or that came from it.
    buffer: Vec<u8>,
    buffer_length: usize,
    /// Where in the file the buffer begins.
    pos_in_file: u64,
    /// The next byte of the buffer that is read; `None` while it is written.
    read_pos: Option<usize>,
    /// How much there is to read.
    end_of_file: u64,
}

impl IoCache {
    /// `open_cached_file`: to be written; the file is made when more than `buffer_length` bytes come.
    pub fn new(buffer_length: usize) -> IoCache {
        IoCache {
            file: None,
            buffer: Vec::new(),
            buffer_length,
            pos_in_file: 0,
            read_pos: None,
            end_of_file: 0,
        }
    }

    /// `my_b_tell`: how many bytes were written, or the place of the next that is read.
    pub fn tell(&self) -> u64 {
        self.pos_in_file + self.read_pos.unwrap_or(self.buffer.len()) as u64
    }

    /// `my_b_write`
    #[inline]
    pub fn write(&mut self, thd: &mut Thd, bytes: &[u8]) -> Result<(), Reported> {
        debug_assert!(self.read_pos.is_none());
        if self.buffer.len() + bytes.len() <= self.buffer_length {
            self.buffer.extend_from_slice(bytes);
            return Ok(());
        }
        self.write_through(thd, bytes)
    }

    #[cold]
    fn write_through(&mut self, thd: &mut Thd, mut bytes: &[u8]) -> Result<(), Reported> {
        let room = self.buffer_length - self.buffer.len();
        self.buffer.extend_from_slice(&bytes[..room]);
        bytes = &bytes[room..];
        self.flush(thd)?;
        let whole = bytes.len() / IO_SIZE * IO_SIZE;
        if whole > 0 {
            self.write_file(thd, &bytes[..whole])?;
        }
        self.buffer.extend_from_slice(&bytes[whole..]);
        Ok(())
    }

    fn write_file(&mut self, thd: &mut Thd, bytes: &[u8]) -> Result<(), Reported> {
        let (file, name) = self.file.as_ref().expect("made by flush");
        if let Err(e) = file.write_all_at(bytes, self.pos_in_file) {
            return Err(file_error(thd, EE_WRITE, name, &e));
        }
        self.pos_in_file += bytes.len() as u64;
        Ok(())
    }

    /// `flush_io_cache`: all that was written goes to the file.
    pub fn flush(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        if self.read_pos.is_some() {
            return Ok(());
        }
        if self.file.is_none() {
            self.file = Some(create_temp_file(thd, &mysql_tmpdir())?);
        }
        let buffer = std::mem::take(&mut self.buffer);
        let written = self.write_file(thd, &buffer);
        self.buffer = buffer;
        self.buffer.clear();
        written
    }

    /// `reinit_io_cache` to `READ_CACHE`: from byte `at` on, up to where it was written.
    pub fn read_from(&mut self, thd: &mut Thd, at: u64) -> Result<(), Reported> {
        if self.read_pos.is_none() {
            self.end_of_file = self.tell();
        }
        let in_buffer = at.checked_sub(self.pos_in_file).map(|n| n as usize);
        if let Some(pos) = in_buffer.filter(|&n| n <= self.buffer.len()) {
            self.read_pos = Some(pos);
            return Ok(());
        }
        self.flush(thd)?;
        self.buffer.clear();
        (self.pos_in_file, self.read_pos) = (at, Some(0));
        Ok(())
    }

    /// `reinit_io_cache` to `WRITE_CACHE` at the start: what was in it is forgotten.
    pub fn write_again(&mut self) {
        self.buffer.clear();
        (self.pos_in_file, self.read_pos) = (0, None);
    }

    /// `my_b_read`: `false` if there are not so many bytes any more.
    #[inline]
    pub fn read(&mut self, thd: &mut Thd, to: &mut [u8]) -> Result<bool, Reported> {
        let pos = self.read_pos.expect("it is read");
        if let Some(bytes) = self.buffer.get(pos..pos + to.len()) {
            to.copy_from_slice(bytes);
            self.read_pos = Some(pos + to.len());
            return Ok(true);
        }
        self.read_through(thd, to)
    }

    #[cold]
    fn read_through(&mut self, thd: &mut Thd, to: &mut [u8]) -> Result<bool, Reported> {
        let pos = self.read_pos.expect("it is read");
        if self.end_of_file - self.tell() < to.len() as u64 {
            return Ok(false);
        }
        let (head, rest) = to.split_at_mut(self.buffer.len() - pos);
        head.copy_from_slice(&self.buffer[pos..]);
        self.pos_in_file += self.buffer.len() as u64;
        self.buffer.clear();
        self.read_pos = Some(0);
        let whole = rest.len() / IO_SIZE * IO_SIZE;
        let (direct, rest) = rest.split_at_mut(whole);
        if whole > 0 {
            self.pread(thd, direct, self.pos_in_file)?;
            self.pos_in_file += whole as u64;
        }
        let length = (self.end_of_file - self.pos_in_file).min(self.buffer_length as u64) as usize;
        let mut buffer = std::mem::take(&mut self.buffer);
        buffer.resize(length, 0);
        let read = self.pread(thd, &mut buffer, self.pos_in_file);
        self.buffer = buffer;
        read?;
        rest.copy_from_slice(&self.buffer[..rest.len()]);
        self.read_pos = Some(rest.len());
        Ok(true)
    }

    /// `mysql_file_pread` of its file, which has all that was flushed.
    pub fn pread(&self, thd: &mut Thd, to: &mut [u8], at: u64) -> Result<(), Reported> {
        if to.is_empty() {
            return Ok(());
        }
        let (file, name) = self.file.as_ref().expect("it was flushed");
        file.read_exact_at(to, at).map_err(|e| {
            let code = match e.kind() {
                io::ErrorKind::UnexpectedEof => EE_EOFERR,
                _ => EE_READ,
            };
            file_error(thd, code, name, &e)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gives_back_what_was_written() {
        let thd = &mut Thd::new(1);
        for sizes in [vec![10; 3], vec![7, 5000, 1, 4096, 9000, 3, 123], vec![100; 500]] {
            let mut cache = IoCache::new(4096);
            for _ in 0..2 {
                let mut all = Vec::new();
                for (i, &size) in sizes.iter().enumerate() {
                    let part: Vec<u8> = (0..size).map(|n| (n * 7 + i) as u8).collect();
                    cache.write(thd, &part).unwrap();
                    all.extend(part);
                    assert_eq!(cache.tell(), all.len() as u64);
                }
                assert_eq!(cache.file.is_none(), all.len() <= 4096);
                for start in [0, 5, all.len() - 6] {
                    cache.read_from(thd, start as u64).unwrap();
                    let mut read = Vec::new();
                    for size in sizes.iter().rev().chain([&3, &1, &1]).cycle() {
                        let mut part = vec![0; *size];
                        if !cache.read(thd, &mut part).unwrap() {
                            break;
                        }
                        read.extend(part);
                    }
                    assert!(all[start..].starts_with(&read));
                    assert!(all.len() - start - read.len() < 9000);
                }
                cache.write_again();
            }
        }
    }
}
