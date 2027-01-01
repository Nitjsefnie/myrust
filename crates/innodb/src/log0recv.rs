// Copyright (c) 1997, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/log/log0recv.cc, storage/innobase/include/log0recv.h.
//! Recovery: the log from the last checkpoint on is read, its records are sorted by page, and each page gets those that
//! are newer than itself. A mini-transaction whose end is missing is left out.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::*};

use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, WARNING_LEVEL, log_message};
use errors::*;

use crate::btr0btr::*;
use crate::btr0cur::*;
use crate::buf0buf::*;
use crate::buf0checksum::*;
use crate::buf0dblwr::*;
use crate::db0err::*;
use crate::dict0mem::*;
use crate::fil0fil::*;
use crate::fil0types::*;
use crate::fsp0fsp::*;
use crate::fsp0types::*;
use crate::fut0lst::*;
use crate::ibuf0ibuf::*;
use crate::log0files_io::*;
use crate::log0log::*;
use crate::mach0data::*;
use crate::mtr0log::*;
use crate::mtr0types::*;
use crate::os0file::*;
use crate::page0cur::*;
use crate::page0page::*;
use crate::page0zip::*;
use crate::srv0srv::*;
use crate::sync0rw::*;
use crate::trx0rec::*;
use crate::trx0undo::*;
use crate::univ::*;
use crate::ut0mem::aligned_buf_t;

const BLOCK: u64 = OS_FILE_LOG_BLOCK_SIZE as u64;
const RECV_SCAN_SIZE: usize = 1024 * 1024;
/// No mini-transaction is longer: what cannot be read after so many bytes is damaged.
const RECV_MAX_MTR_SIZE: usize = 256 * 1024 * 1024;

static RECV_RECOVERY_ON: AtomicBool = AtomicBool::new(false);

/// Whether the log is being applied: nothing may be logged then.
pub fn recv_recovery_is_on() -> bool {
    RECV_RECOVERY_ON.load(Acquire)
}

/// `PersistentTableMetadata`: what the log says of a table beside its pages
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PersistentTableMetadata {
    pub version: u64,
    pub autoinc: u64,
    /// Tablespace and number of the indexes found damaged
    pub corrupted: Vec<(space_id_t, index_id_t)>,
}

const PM_INDEX_CORRUPTED: u8 = 1;
const PM_TABLE_AUTO_INC: u8 = 2;

/// What a recovery did
#[derive(Debug, Default)]
pub struct recv_result_t {
    pub checkpoint_lsn: lsn_t,
    pub recovered_lsn: lsn_t,
    /// How far whole blocks went
    pub scanned_lsn: lsn_t,
    pub n_records: usize,
    pub n_pages: usize,
    pub n_mended: usize,
    pub metadata: BTreeMap<table_id_t, PersistentTableMetadata>,
}

struct recv_t {
    typ: mlog_id_t,
    start_lsn: lsn_t,
    end_lsn: lsn_t,
    /// Place of the body in `bodies`
    data: (usize, usize),
}

struct recv_sys_t {
    /// Data of the blocks, from `recovered_lsn` on at `parsed`
    buf: Vec<u8>,
    parsed: usize,
    recovered_lsn: lsn_t,
    checkpoint_lsn: lsn_t,
    pages: HashMap<page_id_t, Vec<recv_t>>,
    bodies: Vec<u8>,
    max_memory: usize,
    deleted: HashSet<space_id_t>,
    missing_ids: HashSet<space_id_t>,
    indexes: HashMap<Vec<u8>, Arc<dict_index_t>>,
    no_index: Arc<dict_index_t>,
    result: recv_result_t,
}

/// The records of a mini-transaction: type, page, body and length of the whole record
type parsed_t = (mlog_id_t, page_id_t, (usize, usize), usize);

/// Steps over what `mlog_open_and_write_index()` wrote.
fn mlog_skip_index<'a>(r: &mut Reader<'a>) -> Option<&'a [u8]> {
    let start = r.pos;
    let (_, flag) = (r.u8()?, r.u8()?);
    let (comp, versioned, instant) = (flag & 1 != 0, flag & 2 != 0, flag & 4 != 0);
    if comp || versioned {
        let n = r.u16()?;
        if comp {
            r.bytes(2 + 2 * instant as usize + 2 * n)?;
        }
        if versioned {
            for _ in 0..r.u16()? {
                r.u16()?;
                let pos = r.u16()?;
                r.bytes((pos >> 15) + (pos >> 14 & 1))?;
            }
        }
    }
    Some(&r.buf[start..r.pos])
}

fn has_index(typ: mlog_id_t) -> bool {
    matches!(
        typ,
        MLOG_REC_INSERT
            | MLOG_REC_CLUST_DELETE_MARK..=MLOG_LIST_START_DELETE
            | MLOG_ZIP_PAGE_REORGANIZE
            | MLOG_ZIP_PAGE_COMPRESS_NO_DATA
    )
}

/// Whether the type is one of ours.
fn is_known(typ: mlog_id_t) -> bool {
    matches!(
        typ,
        MLOG_1BYTE
            | MLOG_2BYTES
            | MLOG_4BYTES
            | MLOG_8BYTES
            | MLOG_REC_SEC_DELETE_MARK
            | MLOG_PAGE_CREATE..=MLOG_UNDO_INIT
            | MLOG_UNDO_HDR_REUSE..=MLOG_IBUF_BITMAP_INIT
            | MLOG_INIT_FILE_PAGE..=MLOG_COMP_PAGE_CREATE
            | MLOG_PAGE_CREATE_RTREE..=MLOG_INIT_FILE_PAGE2
            | MLOG_INDEX_LOAD..=MLOG_FILE_EXTEND
            | MLOG_REC_INSERT..=MLOG_PAGE_REORGANIZE
            | MLOG_LIST_END_DELETE
            | MLOG_LIST_START_DELETE
            | MLOG_ZIP_WRITE_NODE_PTR..=MLOG_ZIP_PAGE_COMPRESS
            | MLOG_ZIP_PAGE_REORGANIZE
            | MLOG_ZIP_PAGE_COMPRESS_NO_DATA
    )
}

/// `recv_parse_or_apply_log_rec_body`: steps over the body of a record, and changes the page if there is one. `None` if
/// the record is cut off.
fn recv_parse_or_apply_log_rec_body(
    typ: mlog_id_t,
    r: &mut Reader<'_>,
    id: page_id_t,
    page: Option<&mut [u8]>,
    index: &dict_index_t,
    zip: Option<zip_ref>,
) -> Option<()> {
    let none = &mut mlog_t::none();
    none.zip.clone_from(&zip);
    match typ {
        MLOG_1BYTE..=MLOG_8BYTES => {
            let o = Reader::at(r.buf, r.pos).u16()?;
            let Some(page) = page else {
                return mlog_parse_nbytes(typ, r, None);
            };
            mlog_parse_nbytes(typ, r, Some(page))?;
            if let Some(zip) = zip.filter(|_| fil_page_index_page_check(page) && o < PAGE_DATA) {
                zip.lock().data[o..PAGE_DATA].copy_from_slice(&page[o..PAGE_DATA]);
            }
            if typ == MLOG_4BYTES && id.page_no == 0 {
                recv_space_header_changed(id.space, page, o);
            }
            Some(())
        }
        MLOG_WRITE_STRING => mlog_parse_string(r, page),
        MLOG_REC_INSERT => page_cur_parse_insert_rec(false, r, page, index, zip),
        MLOG_REC_CLUST_DELETE_MARK => btr_cur_parse_del_mark_set_clust_rec(r, page, index, zip.as_ref()),
        MLOG_REC_SEC_DELETE_MARK => btr_cur_parse_del_mark_set_sec_rec(r, page, zip.as_ref()),
        MLOG_REC_UPDATE_IN_PLACE => btr_cur_parse_update_in_place(r, page, index, zip.as_ref()),
        MLOG_REC_DELETE | MLOG_LIST_END_DELETE | MLOG_LIST_START_DELETE => {
            let rec = r.u16()?;
            if let Some(p) = page {
                match typ {
                    MLOG_LIST_END_DELETE => page_delete_rec_list_end(p, rec, index, true, none),
                    MLOG_LIST_START_DELETE => page_delete_rec_list_start(p, rec, index, true, none),
                    _ => {
                        let mut offsets = crate::rem0rec::Offsets::new();
                        crate::rem0rec::rec_get_offsets(p, rec, index, &mut offsets, ULINT_UNDEFINED);
                        page_cur_delete_rec(p, rec, index, &offsets, true, none);
                    }
                }
            }
            Some(())
        }
        MLOG_LIST_END_COPY_CREATED => page_parse_copy_rec_list_to_created_page(r, page, index),
        MLOG_PAGE_REORGANIZE => {
            if let Some(p) = page {
                btr_page_reorganize_low(p, index, none);
            }
            Some(())
        }
        MLOG_ZIP_PAGE_REORGANIZE => {
            // The level of the compression
            r.u8()?;
            if let Some(p) = page {
                btr_page_reorganize_low(p, index, none);
            }
            Some(())
        }
        MLOG_ZIP_WRITE_NODE_PTR..=MLOG_ZIP_PAGE_COMPRESS | MLOG_ZIP_PAGE_COMPRESS_NO_DATA => {
            let mut lock = zip.as_ref().map(|z| z.lock());
            if page.is_some() && lock.is_none() {
                return None;
            }
            let both = page.zip(lock.as_deref_mut());
            match typ {
                MLOG_ZIP_WRITE_NODE_PTR | MLOG_ZIP_WRITE_BLOB_PTR => page_zip_parse_write_stored(typ, r, both),
                MLOG_ZIP_WRITE_HEADER => page_zip_parse_write_header(r, both),
                MLOG_ZIP_PAGE_COMPRESS => page_zip_parse_compress(r, both),
                _ => page_zip_parse_compress_no_data(r, both, index),
            }
        }
        MLOG_PAGE_CREATE
        | MLOG_COMP_PAGE_CREATE
        | MLOG_PAGE_CREATE_RTREE
        | MLOG_COMP_PAGE_CREATE_RTREE
        | MLOG_PAGE_CREATE_SDI
        | MLOG_COMP_PAGE_CREATE_SDI => {
            if let Some(p) = page {
                let (comp, t) = match typ {
                    MLOG_PAGE_CREATE => (false, FIL_PAGE_INDEX),
                    MLOG_COMP_PAGE_CREATE => (true, FIL_PAGE_INDEX),
                    MLOG_PAGE_CREATE_RTREE => (false, FIL_PAGE_RTREE),
                    MLOG_COMP_PAGE_CREATE_RTREE => (true, FIL_PAGE_RTREE),
                    MLOG_PAGE_CREATE_SDI => (false, FIL_PAGE_SDI),
                    _ => (true, FIL_PAGE_SDI),
                };
                page_create_low(p, comp, t);
            }
            Some(())
        }
        MLOG_UNDO_INSERT => trx_undo_parse_add_undo_rec(r, page),
        MLOG_UNDO_ERASE_END => {
            if let Some(p) = page {
                trx_undo_erase_page_end(p, none);
            }
            Some(())
        }
        MLOG_UNDO_INIT => {
            let t = r.compressed()? as usize;
            if let Some(p) = page {
                trx_undo_page_init(p, t, none);
            }
            Some(())
        }
        MLOG_UNDO_HDR_CREATE | MLOG_UNDO_HDR_REUSE => {
            let trx_id = r.u64_compressed()?;
            if let Some(p) = page {
                if typ == MLOG_UNDO_HDR_CREATE {
                    trx_undo_header_create(p, trx_id, none);
                } else {
                    trx_undo_insert_header_reuse(p, trx_id, none);
                }
            }
            Some(())
        }
        MLOG_REC_MIN_MARK | MLOG_COMP_REC_MIN_MARK => {
            let rec = r.u16()?;
            if let Some(p) = page {
                btr_set_min_rec_mark(p, rec, none);
            }
            Some(())
        }
        MLOG_IBUF_BITMAP_INIT => {
            if let Some(p) = page {
                ibuf_bitmap_page_init(p, none);
            }
            Some(())
        }
        MLOG_INIT_FILE_PAGE | MLOG_INIT_FILE_PAGE2 => {
            if let Some(p) = page {
                fsp_init_file_page(p, id, none);
            }
            Some(())
        }
        _ => None,
    }
}

/// The copies of numbers of page 0 that the tablespace keeps
fn recv_space_header_changed(space_id: space_id_t, page: &[u8], o: usize) {
    let Some(space) = fil_space_get(space_id) else { return };
    let val = mach_read_from_4(page, o);
    match o.wrapping_sub(FSP_HEADER_OFFSET) {
        FSP_SPACE_FLAGS => space.set_flags(val),
        FSP_SIZE => {
            space.size_in_header.store(val, Relaxed);
            if space.size() < val && !fil_space_extend(&space, val) {
                eprintln!("InnoDB: cannot extend tablespace {space_id} to {val} pages");
            }
        }
        FSP_FREE_LIMIT => space.free_limit.store(val, Relaxed),
        o if o == FSP_FREE + FLST_LEN => space.free_len.store(val, Relaxed),
        _ => (),
    }
}

/// `parse_path_from_redo`
fn parse_path(r: &mut Reader<'_>) -> Option<()> {
    let len = r.u16()?;
    r.bytes(len).map(|_| ())
}

impl recv_sys_t {
    /// Reads one record at `pos`: `recv_parse_log_rec`. `Ok(None)` if it is cut off.
    fn parse_log_rec(&mut self, pos: usize, ignore: bool) -> DbResult<Option<parsed_t>> {
        let buf = std::mem::take(&mut self.buf);
        let res = self.parse_log_rec_low(&buf, pos, ignore);
        self.buf = buf;
        res
    }

    fn parse_log_rec_low(&mut self, buf: &[u8], pos: usize, ignore: bool) -> DbResult<Option<parsed_t>> {
        let mut r = Reader::at(buf, pos);
        let Some(first) = r.u8() else { return Ok(None) };
        let typ = first & !MLOG_SINGLE_REC_FLAG;
        if !is_known(typ) {
            eprintln!("InnoDB: unknown redo record of type {typ} at {}", self.recovered_lsn);
            return Err(dberr_t::DB_CORRUPTION);
        }
        let mut id = page_id_t::new(SPACE_UNKNOWN, FIL_NULL);
        let mut step = || -> Option<DbResult<(usize, usize)>> {
            match typ {
                MLOG_MULTI_REC_END | MLOG_DUMMY_RECORD => {
                    if first != typ {
                        return Some(Err(dberr_t::DB_CORRUPTION));
                    }
                    return Some(Ok((0, 0)));
                }
                MLOG_TABLE_DYNAMIC_META => {
                    let (table, version) = (r.much_compressed()?, r.much_compressed()?);
                    return Some(self.parse_metadata(&mut r, table, version, ignore)?.map(|()| (0, 0)));
                }
                _ => (),
            }
            id = page_id_t::new(r.compressed()?, r.compressed()?);
            let start = r.pos;
            match typ {
                MLOG_FILE_CREATE | MLOG_FILE_DELETE | MLOG_FILE_RENAME => {
                    if typ == MLOG_FILE_CREATE {
                        r.u32()?;
                    }
                    parse_path(&mut r)?;
                    if typ == MLOG_FILE_RENAME {
                        parse_path(&mut r)?;
                    }
                }
                MLOG_FILE_EXTEND => {
                    r.bytes(16)?;
                }
                MLOG_INDEX_LOAD => {
                    r.bytes(8)?;
                }
                _ => {
                    if has_index(typ) {
                        mlog_skip_index(&mut r)?;
                    }
                    recv_parse_or_apply_log_rec_body(typ, &mut r, id, None, &self.no_index, None)?;
                }
            }
            Some(Ok((start, r.pos)))
        };
        match step() {
            None => Ok(None),
            Some(body) => Ok(Some((typ, id, body?, r.pos - pos))),
        }
    }

    /// `MetadataRecover::parseMetadataLog`
    fn parse_metadata(
        &mut self,
        r: &mut Reader<'_>,
        table: table_id_t,
        version: u64,
        ignore: bool,
    ) -> Option<DbResult<()>> {
        let typ = r.u8()?;
        let mut new = PersistentTableMetadata {
            version,
            ..Default::default()
        };
        match typ {
            PM_INDEX_CORRUPTED => {
                for _ in 0..r.u8()? {
                    new.corrupted.push((r.u32()?, r.u64()?));
                }
            }
            PM_TABLE_AUTO_INC => new.autoinc = r.much_compressed()?,
            _ => return Some(Err(dberr_t::DB_CORRUPTION)),
        }
        if !ignore {
            let m = self.result.metadata.entry(table).or_default();
            if typ == PM_TABLE_AUTO_INC && version >= m.version {
                let old = if version == m.version { m.autoinc } else { 0 };
                (m.version, m.autoinc) = (version, new.autoinc.max(old));
            }
            for c in new.corrupted {
                if !m.corrupted.contains(&c) {
                    m.corrupted.push(c);
                }
            }
        }
        Some(Ok(()))
    }

    /// `recv_parse_log_recs`: takes over all whole mini-transactions of the buffer.
    fn parse_log_recs(&mut self) -> DbResult<()> {
        let mut recs: Vec<parsed_t> = Vec::new();
        loop {
            recs.clear();
            let (mut pos, mut multi) = (self.parsed, false);
            let ignore = self.recovered_lsn < self.checkpoint_lsn;
            loop {
                let Some(rec) = self.parse_log_rec(pos, ignore)? else {
                    if self.buf.len() - self.parsed > RECV_MAX_MTR_SIZE {
                        return Err(dberr_t::DB_CORRUPTION);
                    }
                    return Ok(());
                };
                let single = self.buf[pos] & MLOG_SINGLE_REC_FLAG != 0 || rec.0 == MLOG_DUMMY_RECORD;
                if single && multi {
                    return Err(dberr_t::DB_CORRUPTION);
                }
                multi = true;
                pos += rec.3;
                recs.push(rec);
                if single || rec.0 == MLOG_MULTI_REC_END {
                    break;
                }
            }
            let end_lsn = log_lsn_add(self.recovered_lsn, (pos - self.parsed) as u64);
            for &(typ, id, body, len) in &recs {
                let start_lsn = self.recovered_lsn;
                self.recovered_lsn = log_lsn_add(start_lsn, len as u64);
                if self.recovered_lsn > self.checkpoint_lsn {
                    self.add_record(typ, id, body, start_lsn, end_lsn)?;
                }
            }
            self.parsed = pos;
        }
    }

    /// `Fil_system::check_missing_tablespaces`
    fn check_missing_tablespaces(&self) -> DbResult<()> {
        // The start before this one may have deleted an undo tablespace that was not finished, and the log does not tell.
        let mut missing = self
            .missing_ids
            .iter()
            .filter(|&&id| !fsp_is_undo_tablespace(id))
            .peekable();
        if missing.peek().is_none() || srv_force_recovery() > 0 {
            return Ok(());
        }
        for id in missing {
            let text = format!("Could not find any file associated with the tablespace ID: {id}");
            ib_log(ERROR_LEVEL, ER_IB_MSG_354, &text);
        }
        log_message(ERROR_LEVEL, ER_IB_MSG_1139, "InnoDB", &[]);
        Err(dberr_t::DB_ERROR)
    }

    /// `recv_add_to_hash_table`, and what files the log has made, grown or dropped
    fn add_record(
        &mut self,
        typ: mlog_id_t,
        id: page_id_t,
        body: (usize, usize),
        start_lsn: lsn_t,
        end_lsn: lsn_t,
    ) -> DbResult<()> {
        self.result.n_records += 1;
        match typ {
            MLOG_MULTI_REC_END | MLOG_DUMMY_RECORD | MLOG_TABLE_DYNAMIC_META | MLOG_INDEX_LOAD => return Ok(()),
            MLOG_FILE_CREATE | MLOG_FILE_RENAME => return Ok(()),
            MLOG_FILE_DELETE => {
                self.deleted.insert(id.space);
                self.missing_ids.remove(&id.space);
                self.pages.retain(|p, _| p.space != id.space);
                if fil_system().get_scanned_filename_by_space_id(id.space).is_some() {
                    fil_system().erase_path(id.space);
                    buf_pool().LRU_remove_pages(id.space);
                    fil_space_free(id.space);
                }
                return Ok(());
            }
            _ => (),
        }
        if self.deleted.contains(&id.space) {
            return Ok(());
        }
        if id.space != TRX_SYS_SPACE && fil_system().get_scanned_filename_by_space_id(id.space).is_none() {
            self.missing_ids.insert(id.space);
            return Ok(());
        }
        if typ == MLOG_FILE_EXTEND {
            let space = fil_tablespace_open_for_recovery(id.space)?;
            let mut r = Reader::at(&self.buf, body.0);
            let (offset, len) = (r.u64().unwrap_or(0), r.u64().unwrap_or(0));
            return fil_space_extend_file(&space, offset, len);
        }
        let at = self.bodies.len();
        self.bodies.extend_from_slice(&self.buf[body.0..body.1]);
        self.pages.entry(id).or_default().push(recv_t {
            typ,
            start_lsn,
            end_lsn,
            data: (at, self.bodies.len()),
        });
        Ok(())
    }

    /// `recv_apply_hashed_log_recs`
    fn apply_hashed_log_recs(&mut self) -> DbResult<()> {
        let mut pages: Vec<_> = std::mem::take(&mut self.pages).into_iter().collect();
        pages.sort_unstable_by_key(|p| p.0);
        for (id, recs) in pages {
            fil_tablespace_open_for_recovery(id.space)?;
            self.recover_page(id, &recs)?;
        }
        self.bodies.clear();
        Ok(())
    }

    /// `recv_recover_page_func`
    fn recover_page(&mut self, id: page_id_t, recs: &[recv_t]) -> DbResult<()> {
        let is_new = matches!(recs[0].typ, MLOG_INIT_FILE_PAGE | MLOG_INIT_FILE_PAGE2);
        let mut g = match buf_pool().page_get(id, RW_X_LATCH) {
            // Its first writing was cut short: the log has all of it.
            Err(dberr_t::DB_CORRUPTION) if is_new => buf_pool().page_create(id)?,
            r => r?,
        };
        let page_lsn = g.newest_modification();
        let mut changed = false;
        for rec in recs.iter().filter(|r| r.start_lsn >= page_lsn) {
            let body = &self.bodies[rec.data.0..rec.data.1];
            let mut r = Reader::new(body);
            let mut index = self.no_index.clone();
            if has_index(rec.typ) {
                let info = mlog_skip_index(&mut r).ok_or(dberr_t::DB_CORRUPTION)?;
                index = match self.indexes.get(info) {
                    Some(i) => i.clone(),
                    None => {
                        let i = mlog_parse_index(&mut Reader::new(info)).ok_or(dberr_t::DB_CORRUPTION)?;
                        self.indexes.insert(info.to_vec(), i.clone());
                        i
                    }
                };
            }
            let zip = g.zip();
            if recv_parse_or_apply_log_rec_body(rec.typ, &mut r, id, Some(g.data_mut()), &index, zip).is_none() {
                eprintln!(
                    "InnoDB: redo record of type {} at {} does not fit {id}",
                    rec.typ, rec.start_lsn
                );
                g.note_modification(self.checkpoint_lsn, rec.end_lsn);
                return Err(dberr_t::DB_CORRUPTION);
            }
            changed = true;
        }
        if changed {
            // All as old as the checkpoint, so that the flush list needs no sorting: no new one is made before the end.
            g.note_modification(self.checkpoint_lsn, recs.last().unwrap().end_lsn);
            self.result.n_pages += 1;
        }
        Ok(())
    }
}

/// `recv_find_max_checkpoint`: the newest checkpoint of all files
pub fn recv_find_max_checkpoint(dir: &Path, files: &[log_file_t]) -> DbResult<Option<lsn_t>> {
    let mut max = None;
    for f in files {
        let file =
            os_file_create(&log_file_path(dir, f.id), false, OS_LOG_FILE, true).map_err(|e| os_file_error(&e))?;
        for place in [LOG_CHECKPOINT_1, LOG_CHECKPOINT_2] {
            let mut b = [0; OS_FILE_LOG_BLOCK_SIZE];
            os_file_read(&file, &mut b, place)?;
            max = max.max(log_checkpoint_header_read(&b).filter(|&l| f.contains(l)));
        }
        let mut b = [0; OS_FILE_LOG_BLOCK_SIZE];
        os_file_read(&file, &mut b, LOG_ENCRYPTION)?;
        if b.iter().any(|&x| x != 0) {
            return Err(dberr_t::DB_UNSUPPORTED);
        }
    }
    Ok(max)
}

/// `recv_read_log_seg`: blocks from `lsn` on, as many as there are in the file, up to the length of `buf`
fn recv_read_log_seg(dir: &Path, files: &[log_file_t], buf: &mut [u8], lsn: lsn_t) -> DbResult<usize> {
    let Some(f) = files.iter().find(|f| f.contains(lsn)) else {
        return Ok(0);
    };
    let n = ((f.end_lsn() - lsn) as usize).min(buf.len());
    let file = os_file_create(&log_file_path(dir, f.id), false, OS_LOG_FILE, true).map_err(|e| os_file_error(&e))?;
    os_file_read(&file, &mut buf[..n], f.offset(lsn))?;
    Ok(n)
}

/// Whether the block is the one that the log has at `lsn`, or what an older log left there.
fn recv_block_fits(block: &[u8; OS_FILE_LOG_BLOCK_SIZE], h: &Log_data_block_header, lsn: lsn_t) -> bool {
    h.hdr_no == log_block_convert_lsn_to_hdr_no(lsn)
        && log_block_checksum_is_ok(block)
        && (LOG_BLOCK_HDR_SIZE..=OS_FILE_LOG_BLOCK_SIZE).contains(&h.data_len)
}

/// The LSN of the last clean end, and whether the log goes on after the checkpoint at `lsn`. The server ended cleanly if the two LSNs are the
/// same and nothing follows.
fn recv_state_of_log(dir: &Path, files: &[log_file_t], lsn: lsn_t) -> DbResult<(lsn_t, bool)> {
    let start = lsn / BLOCK * BLOCK;
    let mut block = [0; OS_FILE_LOG_BLOCK_SIZE];
    recv_read_log_seg(dir, files, &mut block, start)?;
    let h = Log_data_block_header::read(&block);
    let has_more = recv_block_fits(&block, &h, start) && start + h.data_len as u64 > lsn;
    let mut page = aligned_buf_t::new(srv_page_size());
    fil_io_read(page_id_t::new(TRX_SYS_SPACE, 0), &mut page)?;
    // A page that was written in part tells nothing.
    let flushed = match buf_page_is_corrupted(&page, srv_checksum_algorithm_t::CRC32) {
        true => 0,
        false => mach_read_from_8(&page, FIL_PAGE_FILE_FLUSH_LSN),
    };
    Ok((flushed, has_more))
}

/// `recv_recovery_from_checkpoint_start` in read-only mode: what the log has after the checkpoint cannot be applied.
fn recv_check_log_is_clean(dir: &Path, capacity: u64) -> DbResult<recv_result_t> {
    let (files, _) = log_files_find(dir)?;
    let Some(lsn) = recv_find_max_checkpoint(dir, &files)? else {
        if files.is_empty() {
            log_message(
                ERROR_LEVEL,
                ER_IB_MSG_LOG_FILES_CREATE_AND_READ_ONLY_MODE,
                "InnoDB",
                &[],
            );
        } else {
            log_message(ERROR_LEVEL, ER_IB_MSG_RECOVERY_CHECKPOINT_NOT_FOUND, "InnoDB", &[]);
        }
        return Err(dberr_t::DB_ERROR);
    };
    let (flushed, has_more) = recv_state_of_log(dir, &files, lsn)?;
    if flushed != lsn {
        let args = [flushed.into(), lsn.into()];
        log_message(INFORMATION_LEVEL, ER_IB_MSG_RECOVERY_IS_NEEDED, "InnoDB", &args);
    } else if has_more {
        let code = ER_IB_MSG_RECOVERY_SKIPPED_IN_READ_ONLY_MODE;
        log_message(WARNING_LEVEL, code, "InnoDB", &[]);
    }
    if flushed != lsn || has_more {
        log_message(ERROR_LEVEL, ER_IB_MSG_RECOVERY_IN_READ_ONLY, "InnoDB", &[]);
        return Err(dberr_t::DB_ERROR);
    }
    log_start_read_only(lsn, capacity);
    Ok(recv_result_t {
        checkpoint_lsn: lsn,
        recovered_lsn: lsn,
        scanned_lsn: lsn,
        ..Default::default()
    })
}

/// `recv_recovery_from_checkpoint_start`: brings the pages to the end of the log and opens the log to go on there. The
/// system tablespace is open and the others have been looked for (`fil_system_t::scan`). `copies` is what the
/// doublewrite files have. After a clean end they are not looked at: a page that was damaged since would silently get older rows.
pub fn recv_recovery_from_checkpoint_start(root: &Path, copies: &Pages, capacity: u64) -> DbResult<recv_result_t> {
    let dir = root.join(LOG_DIRECTORY_NAME);
    if srv_force_recovery() >= SRV_FORCE_NO_LOG_REDO {
        log_message(INFORMATION_LEVEL, ER_IB_MSG_728, "InnoDB", &[]);
        log_start_read_only(0, capacity);
        return Ok(recv_result_t::default());
    }
    if srv_read_only_mode() {
        return recv_check_log_is_clean(&dir, capacity);
    }
    let (files, _) = log_files_find(&dir)?;
    let Some(checkpoint_lsn) = recv_find_max_checkpoint(&dir, &files)? else {
        return Err(dberr_t::DB_ERROR);
    };
    let mut n_mended = 0;
    let needed_recovery = recv_state_of_log(&dir, &files, checkpoint_lsn)? != (checkpoint_lsn, false);
    for space in copies.space_ids().into_iter().filter(|_| needed_recovery) {
        if let Ok(s) = fil_tablespace_open_for_recovery(space) {
            n_mended += copies.recover(&s)?;
        }
    }
    RECV_RECOVERY_ON.store(true, Release);
    let res = recv_recovery_begin(&dir, &files, checkpoint_lsn);
    RECV_RECOVERY_ON.store(false, Release);
    let mut result = res?;
    result.n_mended = n_mended;
    log_start(root, checkpoint_lsn, result.recovered_lsn, result.scanned_lsn, capacity)?;
    Ok(result)
}

/// `recv_recovery_begin`, `recv_scan_log_recs`
fn recv_recovery_begin(dir: &Path, files: &[log_file_t], checkpoint_lsn: lsn_t) -> DbResult<recv_result_t> {
    let page_size = srv_page_size();
    let mut sys = recv_sys_t {
        buf: Vec::new(),
        parsed: 0,
        recovered_lsn: checkpoint_lsn,
        checkpoint_lsn,
        pages: HashMap::new(),
        bodies: Vec::new(),
        max_memory: (buf_pool().curr_size() as usize * page_size / 2).max(1 << 20),
        deleted: HashSet::new(),
        missing_ids: HashSet::new(),
        indexes: HashMap::new(),
        no_index: mlog_parse_index(&mut Reader::new(&[1, 0])).expect("an index without fields"),
        result: recv_result_t {
            checkpoint_lsn,
            ..Default::default()
        },
    };
    let mut raw = vec![0; RECV_SCAN_SIZE];
    let mut start = checkpoint_lsn / BLOCK * BLOCK;
    let mut scanned = checkpoint_lsn;
    let (mut parsing, mut epoch, mut finished) = (false, None, false);
    while !finished {
        let n = recv_read_log_seg(dir, files, &mut raw, start)?;
        if n == 0 {
            break;
        }
        for block in raw[..n].as_chunks::<OS_FILE_LOG_BLOCK_SIZE>().0 {
            let h = Log_data_block_header::read(block);
            let fits =
                recv_block_fits(block, &h, start) && epoch.is_none_or(|e| h.epoch_no == e || h.epoch_no == e + 1);
            if !fits {
                finished = true;
                break;
            }
            if h.is_encrypted {
                return Err(dberr_t::DB_UNSUPPORTED);
            }
            let mut from = LOG_BLOCK_HDR_SIZE;
            if !parsing && h.first_rec_group > 0 {
                parsing = true;
                from = h.first_rec_group;
                sys.recovered_lsn = start + from as u64;
            }
            let end = h.data_len.min(LOG_BLOCK_DATA_END);
            if parsing && from < end {
                sys.buf.extend_from_slice(&block[from..end]);
            }
            scanned = scanned.max(start + h.data_len as u64);
            epoch = Some(h.epoch_no);
            if h.data_len < OS_FILE_LOG_BLOCK_SIZE {
                finished = true;
                break;
            }
            start += BLOCK;
        }
        sys.parse_log_recs()?;
        sys.buf.drain(..sys.parsed);
        sys.parsed = 0;
        if sys.bodies.len() > sys.max_memory {
            sys.apply_hashed_log_recs()?;
        }
    }
    sys.apply_hashed_log_recs()?;
    sys.check_missing_tablespaces()?;
    if sys.recovered_lsn < checkpoint_lsn {
        return Err(dberr_t::DB_CORRUPTION);
    }
    sys.result.recovered_lsn = sys.recovered_lsn;
    sys.result.scanned_lsn = scanned;
    Ok(sys.result)
}
