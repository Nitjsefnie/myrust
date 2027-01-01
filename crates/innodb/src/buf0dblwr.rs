// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/buf/buf0dblwr.cc, storage/innobase/include/buf0dblwr.h.
//! Doublewrite: before a page is written to its place it is written to `#ib_<page size>_<n>.dblwr`, so that a write cut
//! short by a crash can be mended. The files are pages one after the other, whatever tablespace they are of; which slot
//! a page goes to means nothing.

use std::collections::HashMap;
use std::fs::File;
use std::path::Path;

use parking_lot::{Condvar, Mutex};

use crate::buf0checksum::*;
use crate::db0err::*;
use crate::fil0fil::*;
use crate::fil0types::*;
use crate::mach0data::*;
use crate::os0file::*;
use crate::univ::*;
use crate::ut0mem::*;

/// `innodb_doublewrite_pages`
pub const DBLWR_N_PAGES: usize = 128;
/// `innodb_doublewrite_files`: the first for the flush list, the second for the LRU list and single pages
const N_FILES: usize = 2;
const SEGMENTS_PER_FILE: usize = 2;
const SYNC_PAGE_FLUSH_SLOTS: usize = 512;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum buf_flush_t {
    BUF_FLUSH_LRU,
    BUF_FLUSH_LIST,
    BUF_FLUSH_SINGLE_PAGE,
}

impl buf_flush_t {
    pub(crate) fn segment_pages(self) -> usize {
        if self == buf_flush_t::BUF_FLUSH_SINGLE_PAGE {
            1
        } else {
            DBLWR_N_PAGES
        }
    }
}

/// Slots of a file that one thread writes at a time, and the copies of the pages for them
pub(crate) struct Segment {
    typ: buf_flush_t,
    /// First page in the file
    start: usize,
    pub buf: aligned_buf_t,
}

pub struct dblwr_t {
    /// None with `innodb_doublewrite=OFF`
    files: Option<[File; N_FILES]>,
    /// Free segments of each kind, by their first page
    free: Mutex<[Vec<usize>; 3]>,
    freed: Condvar,
}

fn file_name(page_size: usize, id: usize) -> String {
    format!("#ib_{page_size}_{id}.dblwr")
}

impl dblwr_t {
    /// Writes without a second copy: `innodb_doublewrite=OFF`
    pub fn disabled() -> Self {
        let single = N_FILES * SEGMENTS_PER_FILE * DBLWR_N_PAGES;
        let batch = || (0..SEGMENTS_PER_FILE).map(|i| i * DBLWR_N_PAGES).collect();
        dblwr_t {
            files: None,
            free: Mutex::new([
                batch(),
                batch(),
                (single / 2..single / 2 + SYNC_PAGE_FLUSH_SLOTS).collect(),
            ]),
            freed: Condvar::new(),
        }
    }

    /// `dblwr::open`: opens the files in `dir`, or makes them and the directory.
    pub fn open(dir: &Path) -> DbResult<Self> {
        std::fs::create_dir_all(dir).map_err(|e| os_file_error(&e))?;
        let page_size = srv_page_size();
        let open = |id: usize| -> DbResult<File> {
            let path = dir.join(file_name(page_size, id));
            let f = os_file_create(&path, !path.exists(), OS_DBLWR_FILE, false).map_err(|e| os_file_error(&e))?;
            let pages = SEGMENTS_PER_FILE * DBLWR_N_PAGES + id * SYNC_PAGE_FLUSH_SLOTS;
            let (want, len) = (
                (pages * page_size) as u64,
                f.metadata().map_err(|e| os_file_error(&e))?.len(),
            );
            if len < want {
                os_file_set_size(&f, len, want - len)?;
                os_file_flush(&f);
            }
            Ok(f)
        };
        let mut d = Self::disabled();
        d.files = Some([open(0)?, open(1)?]);
        Ok(d)
    }

    pub(crate) fn get_segment(&self, typ: buf_flush_t) -> Segment {
        let mut free = self.free.lock();
        let start = loop {
            match free[typ as usize].pop() {
                Some(s) => break s,
                None => self.freed.wait(&mut free),
            }
        };
        drop(free);
        Segment {
            typ,
            start,
            buf: aligned_buf_t::new(typ.segment_pages() * srv_page_size()),
        }
    }

    pub(crate) fn put_segment(&self, s: Segment) {
        self.free.lock()[s.typ as usize].push(s.start);
        self.freed.notify_all();
    }

    /// Writes the first `len` bytes of the segment's buffer and waits for the disk.
    pub(crate) fn write_pages(&self, s: &Segment, len: usize) {
        let Some(files) = &self.files else { return };
        if len == 0 {
            return;
        }
        let f = &files[(s.typ != buf_flush_t::BUF_FLUSH_LIST) as usize];
        if let Err(e) = os_file_write(f, &s.buf[..len], (s.start * srv_page_size()) as u64) {
            panic!("InnoDB: cannot write the doublewrite file: {e}");
        }
        if srv_unix_file_flush_method() != srv_unix_flush_t::NOSYNC {
            os_file_flush(f);
        }
    }
}

/// `dblwr::recv::Pages`: what the doublewrite files held at startup, the newest copy of each page
#[derive(Default)]
pub struct Pages {
    pages: HashMap<page_id_t, Vec<u8>>,
    /// Those that may be of a compressed table: what they are is known with their tablespace.
    zip: HashMap<page_id_t, Vec<u8>>,
}

impl Pages {
    /// `dblwr::recv::load`: from every doublewrite file of this page size in `dir`
    pub fn load(dir: &Path) -> DbResult<Pages> {
        let page_size = srv_page_size();
        let prefix = format!("#ib_{page_size}_");
        let (mut pages, mut zip) = (
            HashMap::<page_id_t, Vec<u8>>::new(),
            HashMap::<page_id_t, Vec<u8>>::new(),
        );
        for e in std::fs::read_dir(dir).map_err(|e| os_file_error(&e))?.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let id = name.strip_prefix(&prefix).and_then(|n| n.strip_suffix(".dblwr"));
            if !id.is_some_and(|i| !i.is_empty() && i.bytes().all(|b| b.is_ascii_digit())) {
                continue;
            }
            let f = os_file_create(&e.path(), false, OS_DBLWR_FILE, true).map_err(|e| os_file_error(&e))?;
            let n = f.metadata().map_err(|e| os_file_error(&e))?.len() / page_size as u64;
            let mut buf = aligned_buf_t::new(page_size);
            let unused = vec![0; page_size];
            for i in 0..n {
                os_file_read(&f, &mut buf, i * page_size as u64)?;
                let lsn = mach_read_from_8(&buf, FIL_PAGE_LSN);
                // A copy cut short itself never got as far as its page.
                if buf[..] == unused[..] {
                    continue;
                }
                let of_zip = buf_page_is_corrupted(&buf, srv_checksum_algorithm_t::CRC32);
                let pages = if of_zip { &mut zip } else { &mut pages };
                let id = page_get_page_id(&buf);
                if pages.get(&id).is_none_or(|p| mach_read_from_8(p, FIL_PAGE_LSN) < lsn) {
                    pages.insert(id, buf.to_vec());
                }
            }
        }
        Ok(Pages { pages, zip })
    }

    pub fn has(&self, id: page_id_t) -> bool {
        self.pages.contains_key(&id) || self.zip.contains_key(&id)
    }

    pub fn len(&self) -> usize {
        self.pages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pages.is_empty() && self.zip.is_empty()
    }

    /// The tablespaces that have copies
    pub fn space_ids(&self) -> std::collections::BTreeSet<space_id_t> {
        self.pages.keys().chain(self.zip.keys()).map(|id| id.space).collect()
    }

    /// `recv::Pages::recover`: writes the copy over each page of the tablespace that is damaged, or still zeros. Returns
    /// how many. Before the buffer pool reads any of them.
    pub fn recover(&self, space: &fil_space_t) -> DbResult<usize> {
        let mut n = 0;
        let zip_size = space.zip_size();
        let mut buf = aligned_buf_t::new(space.page_size().physical);
        let is_corrupted = |buf: &[u8]| match zip_size {
            0 => buf_page_is_corrupted(buf, srv_checksum_algorithm_t::CRC32),
            _ => !page_zip_verify_checksum(buf),
        };
        let pages = if zip_size == 0 { &self.pages } else { &self.zip };
        for (&id, copy) in pages.iter().filter(|p| p.0.space == space.id) {
            let copy = &copy[..buf.len()];
            if is_corrupted(copy) {
                continue;
            }
            if id.page_no >= space.size() {
                continue;
            }
            let whole = fil_io_read(id, &mut buf).is_ok() && !is_corrupted(&buf) && buf.iter().any(|&b| b != 0);
            if !whole {
                buf.copy_from_slice(copy);
                fil_io_write(id, &buf)?;
                n += 1;
            }
        }
        if n > 0 {
            fil_flush(space.id);
        }
        Ok(n)
    }
}
