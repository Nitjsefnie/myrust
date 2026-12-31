// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/fil/fil0fil.cc, storage/innobase/fsp/fsp0file.cc.
//! Tablespace files.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate::buf0checksum::*;
use crate::db0err::*;
use crate::fil0types::*;
use crate::fsp0fsp::*;
use crate::fsp0types::*;
use crate::univ::*;

/// Where pages come from: a file, or the buffer pool. Calls may be nested.
pub trait PageSource {
    fn with_page<R>(&self, id: page_id_t, f: impl FnOnce(&[u8]) -> R) -> DbResult<R>;
}

/// A tablespace of one file, opened for reading without a buffer pool, as `innochecksum`, `ibd2sdi` and
/// `ALTER TABLE … IMPORT TABLESPACE` do.
pub struct Datafile {
    file: File,
    pub space_id: space_id_t,
    pub flags: u32,
    pub page_size: page_size_t,
    /// Pages in the file
    pub size: page_no_t,
}

impl Datafile {
    /// `Datafile::open_read_only`, `validate_first_page`
    pub fn open_read_only(path: &Path) -> io::Result<Datafile> {
        let file = File::open(path)?;
        let mut head = [0; UNIV_PAGE_SIZE_MIN];
        file.read_exact_at(&mut head, 0)?;
        let flags = fsp_header_get_flags(&head);
        let bad = |what: &str| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {what}", path.display()));
        if !fsp_flags_is_valid(flags) {
            return Err(bad("invalid tablespace flags"));
        }
        let page_size = page_size_t::from_flags(flags);
        let size = (file.metadata()?.len() / page_size.physical as u64) as page_no_t;
        let space_id = fsp_header_get_space_id(&head);
        if page_get_space_id(&head) != space_id {
            return Err(bad("page 0 has two different tablespace numbers"));
        }
        Ok(Datafile {
            file,
            space_id,
            flags,
            page_size,
            size,
        })
    }

    /// Reads a page as it is in the file.
    pub fn read_raw(&self, page_no: page_no_t, buf: &mut [u8]) -> io::Result<()> {
        self.file
            .read_exact_at(buf, page_no as u64 * self.page_size.physical as u64)
    }
}

impl PageSource for Datafile {
    fn with_page<R>(&self, id: page_id_t, f: impl FnOnce(&[u8]) -> R) -> DbResult<R> {
        if id.space != self.space_id {
            return Err(dberr_t::DB_TABLESPACE_NOT_FOUND);
        }
        if self.page_size.is_compressed {
            return Err(dberr_t::DB_UNSUPPORTED);
        }
        let mut buf = vec![0; self.page_size.physical];
        self.read_raw(id.page_no, &mut buf).map_err(|_| dberr_t::DB_IO_ERROR)?;
        if matches!(
            fil_page_get_type(&buf),
            FIL_PAGE_COMPRESSED | FIL_PAGE_ENCRYPTED | FIL_PAGE_COMPRESSED_AND_ENCRYPTED
        ) {
            return Err(dberr_t::DB_UNSUPPORTED);
        }
        if buf_page_is_corrupted(&buf, srv_checksum_algorithm_t::CRC32) || page_get_page_no(&buf) != id.page_no {
            return Err(dberr_t::DB_CORRUPTION);
        }
        Ok(f(&buf))
    }
}
