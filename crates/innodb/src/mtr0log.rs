// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/mtr/mtr0log.cc, storage/innobase/include/mtr0log.h,
// storage/innobase/include/mtr0log.ic.
//! Writing and reading redo records. A function that changes a page takes the page and the log of the mini-transaction;
//! recovery calls it with a log that takes nothing in.

use std::sync::Arc;

use crate::data0type::*;
use crate::dict0dict::*;
use crate::dict0mem::*;
use crate::fil0types::*;
use crate::mach0data::*;
use crate::mtr0types::*;
use crate::page0page::*;
use crate::page0zip::zip_ref;
use crate::univ::*;

const INDEX_LOG_VERSION_CURRENT: u8 = 1;
const COMPACT_FLAG: u8 = 1;
const VERSION_FLAG: u8 = 2;
const INSTANT_FLAG: u8 = 4;

/// The redo records of a mini-transaction so far
#[derive(Debug)]
pub struct mlog_t {
    /// The compressed page of the page that is being changed, if it has one
    pub zip: Option<zip_ref>,
    pub(crate) buf: Vec<u8>,
    pub(crate) n_recs: u32,
    pub mode: mtr_log_t,
}

impl mlog_t {
    pub(crate) fn new(mut buf: Vec<u8>, mode: mtr_log_t) -> Self {
        buf.clear();
        mlog_t {
            zip: None,
            buf,
            n_recs: 0,
            mode,
        }
    }

    /// For changes that are not logged: recovery
    pub fn none() -> Self {
        Self::new(Vec::new(), MTR_LOG_NONE)
    }

    /// The same page, without a log: `mtr_set_log_mode(mtr, MTR_LOG_NONE)`
    pub fn silent(&self) -> Self {
        mlog_t {
            zip: self.zip.clone(),
            ..Self::none()
        }
    }

    #[inline]
    pub fn is_on(&self) -> bool {
        matches!(self.mode, MTR_LOG_ALL | MTR_LOG_SHORT_INSERTS)
    }

    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }
}

/// `mlog_write_initial_log_record_low`. Pages of the old doublewrite buffer have no redo; nothing here writes to them.
pub fn mlog_write_initial_log_record_low(log: &mut mlog_t, typ: mlog_id_t, space: space_id_t, page_no: page_no_t) {
    log.buf.push(typ);
    mach_write_compressed(&mut log.buf, space);
    mach_write_compressed(&mut log.buf, page_no);
    log.n_recs += 1;
}

/// `mlog_write_initial_log_record`, `mlog_open`: the buffer to append the record's body to, if anything is logged
#[inline]
pub fn mlog_open<'a>(log: &'a mut mlog_t, page: &[u8], typ: mlog_id_t) -> Option<&'a mut Vec<u8>> {
    if !log.is_on() {
        return None;
    }
    mlog_write_initial_log_record_low(log, typ, page_get_space_id(page), page_get_page_no(page));
    Some(&mut log.buf)
}

fn mlog_push_2(b: &mut Vec<u8>, v: usize) {
    b.extend_from_slice(&(v as u16).to_be_bytes());
}

/// Writes 1, 2 or 4 bytes to a page: `mlog_write_ulint`
pub fn mlog_write_ulint(page: &mut [u8], o: usize, val: u32, typ: mlog_id_t, log: &mut mlog_t) {
    match typ {
        MLOG_1BYTE => mach_write_to_1(page, o, val as usize),
        MLOG_2BYTES => mach_write_to_2(page, o, val as usize),
        MLOG_4BYTES => mach_write_to_4(page, o, val),
        _ => unreachable!("mlog_write_ulint of type {typ}"),
    }
    if let Some(b) = mlog_open(log, page, typ) {
        mlog_push_2(b, o);
        mach_write_compressed(b, val);
    }
}

pub fn mlog_write_1(page: &mut [u8], o: usize, val: usize, log: &mut mlog_t) {
    mlog_write_ulint(page, o, val as u32, MLOG_1BYTE, log);
}

pub fn mlog_write_2(page: &mut [u8], o: usize, val: usize, log: &mut mlog_t) {
    mlog_write_ulint(page, o, val as u32, MLOG_2BYTES, log);
}

pub fn mlog_write_4(page: &mut [u8], o: usize, val: u32, log: &mut mlog_t) {
    mlog_write_ulint(page, o, val, MLOG_4BYTES, log);
}

pub fn mlog_write_ull(page: &mut [u8], o: usize, val: u64, log: &mut mlog_t) {
    mach_write_to_8(page, o, val);
    if let Some(b) = mlog_open(log, page, MLOG_8BYTES) {
        mlog_push_2(b, o);
        mach_u64_write_compressed(b, val);
    }
}

pub fn mlog_write_string(page: &mut [u8], o: usize, s: &[u8], log: &mut mlog_t) {
    page[o..o + s.len()].copy_from_slice(s);
    mlog_log_string(page, o, s.len(), log);
}

/// Logs bytes that the page has already.
pub fn mlog_log_string(page: &[u8], o: usize, len: usize, log: &mut mlog_t) {
    if let Some(b) = mlog_open(log, page, MLOG_WRITE_STRING) {
        mlog_push_2(b, o);
        mlog_push_2(b, len);
        b.extend_from_slice(&page[o..o + len]);
    }
}

/// `mlog_parse_nbytes`; changes the page if there is one. `None` if the record is cut off, or wrong.
pub fn mlog_parse_nbytes(typ: mlog_id_t, r: &mut Reader<'_>, page: Option<&mut [u8]>) -> Option<()> {
    let o = r.u16()?;
    if typ == MLOG_8BYTES {
        let v = r.u64_compressed()?;
        if let Some(p) = page {
            mach_write_to_8(p, o, v);
        }
        return Some(());
    }
    let v = r.compressed()?;
    if typ < MLOG_4BYTES && v >> (8 * typ) != 0 || o + typ as usize > srv_page_size() {
        return None;
    }
    if let Some(p) = page {
        mlog_write_ulint(p, o, v, typ, &mut mlog_t::none());
    }
    Some(())
}

pub fn mlog_parse_string(r: &mut Reader<'_>, page: Option<&mut [u8]>) -> Option<()> {
    let (o, len) = (r.u16()?, r.u16()?);
    if o + len > srv_page_size() {
        return None;
    }
    let s = r.bytes(len)?;
    if let Some(p) = page {
        p[o..o + len].copy_from_slice(s);
    }
    Some(())
}

/// `mlog_open_and_write_index`: the record's head and what recovery has to know of the index
#[inline]
pub fn mlog_open_and_write_index<'a>(
    log: &'a mut mlog_t,
    page: &[u8],
    index: &dict_index_t,
    typ: mlog_id_t,
) -> Option<&'a mut Vec<u8>> {
    let b = mlog_open(log, page, typ)?;
    if index.is_spatial() && !page_is_leaf(page) {
        log_index(b, index, true);
    } else {
        b.extend_from_slice(index.log_index.get_or_init(|| {
            let mut v = Vec::new();
            log_index(&mut v, index, false);
            v
        }));
    }
    Some(b)
}

fn log_index(b: &mut Vec<u8>, index: &dict_index_t, spatial_non_leaf: bool) {
    let (is_instant, is_versioned) = (index.instant_cols, index.row_versions);
    let is_comp = index.table.is_comp();
    b.push(INDEX_LOG_VERSION_CURRENT);
    let flag = |on: bool, f: u8| if on { f } else { 0 };
    b.push(flag(is_instant, INSTANT_FLAG) | flag(is_versioned, VERSION_FLAG) | flag(is_comp, COMPACT_FLAG));
    if !is_versioned && !is_comp {
        return;
    }
    let n = if spatial_non_leaf {
        DICT_INDEX_SPATIAL_NODEPTR_SIZE
    } else if is_versioned {
        index.n_total_fields()
    } else {
        index.n_fields
    };
    mlog_push_2(b, n);
    if is_comp {
        if is_instant {
            mlog_push_2(b, index.get_instant_fields());
        }
        let n_uniq = if spatial_non_leaf {
            index.n_unique_in_tree_nonleaf()
        } else {
            index.n_unique_in_tree()
        };
        mlog_push_2(b, n_uniq);
        for f in &index.fields[..n] {
            let mut len = f.fixed_len as usize;
            if len == 0 && f.col.typ.is_big() {
                len = 0x7FFF;
            }
            if !f.col.is_nullable() {
                len |= 0x8000;
            }
            mlog_push_2(b, len);
        }
    }
    if !is_versioned {
        return;
    }
    // Fields that recovery could not place by itself: added, dropped, or not in the order of the records.
    let mut phy_pos = 0;
    let mut versioned = Vec::new();
    for f in &index.fields[..n] {
        if f.col.is_instant_added() || f.col.is_instant_dropped() {
            versioned.push(f);
        } else if f.phy_pos >= phy_pos {
            phy_pos = f.phy_pos;
        } else {
            versioned.push(f);
        }
    }
    if versioned.is_empty() {
        return;
    }
    mlog_push_2(b, versioned.len());
    for f in versioned {
        let (added, dropped) = (f.col.is_instant_added(), f.col.is_instant_dropped());
        mlog_push_2(b, index.get_logical_pos(f.phy_pos as usize));
        mlog_push_2(
            b,
            f.phy_pos as usize | (added as usize) << 15 | (dropped as usize) << 14,
        );
        if added {
            b.push(f.col.version_added as u8);
        }
        if dropped {
            b.push(f.col.version_dropped as u8);
        }
    }
}

/// `mlog_parse_index`: an index good for finding the fields of records and nothing else
pub fn mlog_parse_index(r: &mut Reader<'_>) -> Option<Arc<dict_index_t>> {
    if r.u8()? != INDEX_LOG_VERSION_CURRENT {
        return None;
    }
    let flag = r.u8()?;
    let has = |f: u8| flag & f != 0;
    let (is_comp, is_versioned, is_instant) = (has(COMPACT_FLAG), has(VERSION_FLAG), has(INSTANT_FLAG));
    let (mut n, mut n_uniq, mut inst_cols) = (1, 1, 0);
    if is_versioned || is_comp {
        n = r.u16()?;
    }
    if is_comp {
        if is_instant {
            inst_cols = r.u16()?;
        }
        n_uniq = r.u16()?;
    }
    let mut cols = Vec::new();
    if is_comp {
        for _ in 0..n {
            let len = r.u16()?;
            let mtype = if (len + 1) & 0x7FFF <= 1 {
                DATA_BINARY
            } else {
                DATA_FIXBINARY
            };
            let prtype = if len & 0x8000 != 0 { DATA_NOT_NULL } else { 0 };
            cols.push(dict_col_t::new("", dtype_t::new(mtype, prtype, len as u32 & 0x7FFF)));
        }
    } else if is_versioned {
        cols.resize(n, dict_col_t::new("", dtype_t::new(DATA_BINARY, DATA_NOT_NULL, 10)));
    }
    let mut phy: Vec<Option<u16>> = vec![None; cols.len()];
    if is_versioned {
        for _ in 0..r.u16()? {
            let (logical, mut pos) = (r.u16()?, r.u16()?);
            let c = cols.get_mut(logical)?;
            if pos & 0x8000 != 0 {
                pos &= !0x8000;
                c.version_added = r.u8()? as row_version_t;
            }
            if pos & 0x4000 != 0 {
                pos &= !0x4000;
                c.version_dropped = r.u8()? as row_version_t;
            }
            *phy.get_mut(logical)? = Some(pos as u16);
        }
    }
    dict_index_build_for_recovery(cols, phy, n, n_uniq, inst_cols, is_comp, is_versioned)
}
