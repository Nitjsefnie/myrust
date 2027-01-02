// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/include/lob0lob.h, storage/innobase/include/lob0first.h,
// storage/innobase/include/lob0index.h, storage/innobase/include/lob0pages.h, storage/innobase/lob/lob0lob.cc,
// storage/innobase/lob/lob0impl.cc.
//! Values stored outside their record. Uncompressed tables: a list of pages, each of which an index entry describes; an
//! entry has older versions of its page where a part of the value was updated. Tables with SDI still have the older
//! format, a plain chain of pages.

use miniz_oxide::inflate::TINFLStatus;
use miniz_oxide::inflate::core::inflate_flags::*;
use miniz_oxide::inflate::core::{DecompressorOxide, decompress};

use crate::data0data::BTR_EXTERN_FIELD_REF_SIZE;
use crate::db0err::*;
use crate::fil0fil::PageSource;
use crate::fil0types::*;
use crate::fut0lst::*;
use crate::mach0data::*;
use crate::univ::*;
use crate::zlob0first::*;

pub const BTR_EXTERN_SPACE_ID: usize = 0;
pub const BTR_EXTERN_PAGE_NO: usize = 4;
pub const BTR_EXTERN_OFFSET: usize = 8;
pub const BTR_EXTERN_VERSION: usize = BTR_EXTERN_OFFSET;
/// 8 bytes, of which the first has flags
pub const BTR_EXTERN_LEN: usize = 12;
/// Set where the record does NOT own the value.
pub const BTR_EXTERN_OWNER_FLAG: u8 = 128;
pub const BTR_EXTERN_INHERITED_FLAG: u8 = 64;
pub const BTR_EXTERN_BEING_MODIFIED_FLAG: u8 = 32;

/// Header of a page of the old format
pub const LOB_HDR_PART_LEN: usize = 0;
pub const LOB_HDR_NEXT_PAGE_NO: usize = 4;
pub const LOB_HDR_SIZE: usize = 8;

/// The first page of a value
pub mod first_page {
    use super::*;
    pub const OFFSET_VERSION: usize = FIL_PAGE_DATA;
    pub const OFFSET_FLAGS: usize = FIL_PAGE_DATA + 1;
    pub const OFFSET_LOB_VERSION: usize = OFFSET_FLAGS + 1;
    pub const OFFSET_LAST_TRX_ID: usize = OFFSET_LOB_VERSION + 4;
    pub const OFFSET_LAST_UNDO_NO: usize = OFFSET_LAST_TRX_ID + 6;
    pub const OFFSET_DATA_LEN: usize = OFFSET_LAST_UNDO_NO + 4;
    pub const OFFSET_TRX_ID: usize = OFFSET_DATA_LEN + 4;
    pub const OFFSET_INDEX_LIST: usize = OFFSET_TRX_ID + 6;
    pub const OFFSET_INDEX_FREE_NODES: usize = OFFSET_INDEX_LIST + FLST_BASE_NODE_SIZE;
    pub const LOB_PAGE_DATA: usize = OFFSET_INDEX_FREE_NODES + FLST_BASE_NODE_SIZE;
    pub const NODE_COUNT: usize = 10;
    pub const DATA_BEGIN: usize = LOB_PAGE_DATA + NODE_COUNT * index_entry::SIZE;
}

pub mod index_entry {
    use super::*;
    pub const OFFSET_PREV: usize = 0;
    pub const OFFSET_NEXT: usize = OFFSET_PREV + FIL_ADDR_SIZE;
    /// Older versions of the entry, the newest first
    pub const OFFSET_VERSIONS: usize = OFFSET_NEXT + FIL_ADDR_SIZE;
    pub const OFFSET_TRXID: usize = OFFSET_VERSIONS + FLST_BASE_NODE_SIZE;
    pub const OFFSET_TRXID_MODIFIER: usize = OFFSET_TRXID + 6;
    pub const OFFSET_TRX_UNDO_NO: usize = OFFSET_TRXID_MODIFIER + 6;
    pub const OFFSET_TRX_UNDO_NO_MODIFIER: usize = OFFSET_TRX_UNDO_NO + 4;
    pub const OFFSET_PAGE_NO: usize = OFFSET_TRX_UNDO_NO_MODIFIER + 4;
    pub const OFFSET_DATA_LEN: usize = OFFSET_PAGE_NO + 4;
    pub const OFFSET_LOB_VERSION: usize = OFFSET_DATA_LEN + 4;
    pub const SIZE: usize = OFFSET_LOB_VERSION + 4;
}

pub mod data_page {
    use super::*;
    pub const OFFSET_VERSION: usize = FIL_PAGE_DATA;
    pub const OFFSET_DATA_LEN: usize = OFFSET_VERSION + 1;
    pub const OFFSET_TRX_ID: usize = OFFSET_DATA_LEN + 4;
    pub const LOB_PAGE_DATA: usize = OFFSET_TRX_ID + 6;
}

/// The reference that stands at the end of the local part of a field
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ref_t {
    pub space_id: space_id_t,
    pub page_no: page_no_t,
    /// Offset in the first page (old format), or version of the value
    pub version: u32,
    pub flags: u8,
    pub length: u32,
}

impl ref_t {
    /// `field_ref` ends with the reference.
    pub fn parse(field: &[u8]) -> ref_t {
        let r = &field[field.len() - BTR_EXTERN_FIELD_REF_SIZE..];
        ref_t {
            space_id: mach_read_from_4(r, BTR_EXTERN_SPACE_ID),
            page_no: mach_read_from_4(r, BTR_EXTERN_PAGE_NO),
            version: mach_read_from_4(r, BTR_EXTERN_VERSION),
            flags: r[BTR_EXTERN_LEN],
            length: mach_read_from_4(r, BTR_EXTERN_LEN + 4),
        }
    }

    pub fn write(&self) -> [u8; BTR_EXTERN_FIELD_REF_SIZE] {
        let mut r = [0; BTR_EXTERN_FIELD_REF_SIZE];
        mach_write_to_4(&mut r, BTR_EXTERN_SPACE_ID, self.space_id);
        mach_write_to_4(&mut r, BTR_EXTERN_PAGE_NO, self.page_no);
        mach_write_to_4(&mut r, BTR_EXTERN_VERSION, self.version);
        r[BTR_EXTERN_LEN] = self.flags;
        mach_write_to_4(&mut r, BTR_EXTERN_LEN + 4, self.length);
        r
    }

    /// `is_null_relaxed`: no value yet, whether one is being written or not
    pub fn is_null_relaxed(&self) -> bool {
        self.space_id == 0
            && self.page_no == 0
            && self.version == 0
            && self.length == 0
            && self.flags & !BTR_EXTERN_BEING_MODIFIED_FLAG == 0
    }

    pub fn is_owner(&self) -> bool {
        self.flags & BTR_EXTERN_OWNER_FLAG == 0
    }

    pub fn is_inherited(&self) -> bool {
        self.flags & BTR_EXTERN_INHERITED_FLAG != 0
    }

    pub fn is_being_modified(&self) -> bool {
        self.flags & BTR_EXTERN_BEING_MODIFIED_FLAG != 0
    }
}

/// `lob::read` and the reader of the old format: appends the first `len` bytes of the value to `out`. A value that is
/// still being written reads as empty.
pub fn lob_read<S: PageSource>(src: &S, r: &ref_t, len: usize, out: &mut Vec<u8>) -> DbResult<()> {
    if r.length == 0 || r.is_being_modified() {
        return Ok(());
    }
    let end = out.len() + len.min(r.length as usize);
    let id = |page_no| page_id_t::new(r.space_id, page_no);
    let mut is_zip = false;
    let mut node = src.with_page(id(r.page_no), |p| match fil_page_get_type(p) {
        FIL_PAGE_TYPE_LOB_FIRST => Ok(Some(flst_get_first(p, first_page::OFFSET_INDEX_LIST))),
        FIL_PAGE_TYPE_ZLOB_FIRST => {
            is_zip = true;
            Ok(Some(flst_get_first(p, z_first_page::OFFSET_INDEX_LIST)))
        }
        FIL_PAGE_TYPE_ZBLOB | FIL_PAGE_SDI_ZBLOB => {
            is_zip = true;
            Ok(None)
        }
        FIL_PAGE_TYPE_BLOB | FIL_PAGE_SDI_BLOB => Ok(None),
        _ => Err(dberr_t::DB_CORRUPTION),
    })??;
    if node.is_none() && is_zip {
        return z_read_single_stream(src, r, end, out);
    }
    if node.is_none() {
        let (mut page_no, mut offset) = (r.page_no, r.version as usize);
        while page_no != FIL_NULL && out.len() < end {
            page_no = src.with_page(id(page_no), |p| {
                let part = mach_read_from_4(p, offset + LOB_HDR_PART_LEN) as usize;
                let data = offset + LOB_HDR_SIZE;
                let part = p.get(data..data + part).ok_or(dberr_t::DB_CORRUPTION)?;
                out.extend_from_slice(&part[..part.len().min(end - out.len())]);
                Ok(mach_read_from_4(p, offset + LOB_HDR_NEXT_PAGE_NO))
            })??;
            offset = FIL_PAGE_DATA;
        }
        return Ok(());
    }
    while let Some(addr) = node.filter(|a| !a.is_null() && out.len() < end) {
        let entry = |p: &[u8], e: usize| {
            let version = match is_zip {
                true => z_index_entry::OFFSET_LOB_VERSION,
                false => index_entry::OFFSET_LOB_VERSION,
            };
            let page_no = mach_read_from_4(p, e + index_entry::OFFSET_PAGE_NO);
            (flst_get_next_addr(p, e), page_no, mach_read_from_4(p, e + version))
        };
        let (next, mut page_no, mut version, mut older) = src.with_page(id(addr.page), |p| {
            let (next, page_no, version) = entry(p, addr.boffset);
            let older = flst_get_first(p, addr.boffset + index_entry::OFFSET_VERSIONS);
            (next, page_no, version, older)
        })?;
        // Without a version old enough the newest entry counts, as in lob::read().
        let newest = (page_no, addr);
        let mut at = addr;
        while version > r.version {
            if older.is_null() {
                (page_no, at) = newest;
                break;
            }
            at = older;
            (older, page_no, version) = src.with_page(id(at.page), |p| entry(p, at.boffset))?;
        }
        if is_zip {
            z_read_chunk(src, r.space_id, at, end, out)?;
            node = Some(next);
            continue;
        }
        if page_no != FIL_NULL {
            src.with_page(id(page_no), |p| {
                let (len, data) = if page_no == r.page_no {
                    (first_page::OFFSET_DATA_LEN, first_page::DATA_BEGIN)
                } else {
                    (data_page::OFFSET_DATA_LEN, data_page::LOB_PAGE_DATA)
                };
                let len = mach_read_from_4(p, len) as usize;
                let part = p.get(data..data + len).ok_or(dberr_t::DB_CORRUPTION)?;
                out.extend_from_slice(&part[..len.min(end - out.len())]);
                Ok(())
            })??;
        }
        node = Some(next);
    }
    Ok(())
}

/// Inflates `data` behind `out` up to `end`. False if the stream goes on in the next piece of data.
fn inflate(d: &mut DecompressorOxide, data: &[u8], end: usize, out: &mut Vec<u8>) -> DbResult<bool> {
    let begin = out.len();
    out.resize(end, 0);
    let flags = TINFL_FLAG_PARSE_ZLIB_HEADER | TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF | TINFL_FLAG_HAS_MORE_INPUT;
    let (status, _, n) = decompress(d, data, out, begin, flags);
    out.truncate(begin + n);
    match status {
        TINFLStatus::Done | TINFLStatus::HasMoreOutput => Ok(true),
        TINFLStatus::NeedsMoreInput => Ok(false),
        _ => Err(dberr_t::DB_CORRUPTION),
    }
}

/// `zReader::fetch`: a value that is one zlib stream over a chain of pages
fn z_read_single_stream<S: PageSource>(src: &S, r: &ref_t, end: usize, out: &mut Vec<u8>) -> DbResult<()> {
    let size = src.physical_page_size(r.space_id);
    // The stream refers to what it has given before: it gets a buffer of its own, from the beginning of the value.
    let (mut d, mut value) = (Box::<DecompressorOxide>::default(), Vec::new());
    let end = end - out.len();
    // The reference of an old value can name a place in the page where a number of the next page precedes the data.
    let (mut page_no, mut offset) = (r.page_no, r.version as usize);
    let mut done = false;
    while page_no != FIL_NULL && !done {
        page_no = src.with_page(page_id_t::new(r.space_id, page_no), |p| {
            let begin = if offset == FIL_PAGE_NEXT {
                FIL_PAGE_DATA
            } else {
                offset + 4
            };
            let data = p.get(begin..size).ok_or(dberr_t::DB_CORRUPTION)?;
            done = inflate(&mut d, data, end, &mut value)?;
            Ok(mach_read_from_4(p, FIL_PAGE_NEXT))
        })??;
        offset = FIL_PAGE_NEXT;
    }
    out.extend_from_slice(&value);
    Ok(())
}

/// `z_read_chunk`, `z_read_strm`: the chunk of an index entry
fn z_read_chunk<S: PageSource>(
    src: &S,
    space: space_id_t,
    entry: fil_addr_t,
    end: usize,
    out: &mut Vec<u8>,
) -> DbResult<()> {
    let size = src.physical_page_size(space);
    let (mut page_no, frag_id, data_len, zdata_len) = src.with_page(page_id_t::new(space, entry.page), |p| {
        use z_index_entry::*;
        let e = entry.boffset;
        (
            mach_read_from_4(p, e + OFFSET_PAGE_NO),
            mach_read_from_2(p, e + OFFSET_Z_FRAG_ID),
            mach_read_from_4(p, e + OFFSET_DATA_LEN) as usize,
            mach_read_from_4(p, e + OFFSET_ZDATA_LEN) as usize,
        )
    })?;
    if data_len == 0 {
        return Ok(());
    }
    let mut stream = Vec::new();
    while page_no != FIL_NULL && stream.len() < zdata_len {
        page_no = src.with_page(page_id_t::new(space, page_no), |p| {
            let part = |len: usize, data: usize| p.get(data..data + mach_read_from_4(p, len) as usize);
            let part = match fil_page_get_type(p) {
                FIL_PAGE_TYPE_ZLOB_FRAG => FragPage::data(p, size, frag_id),
                FIL_PAGE_TYPE_ZLOB_FIRST => part(first_page::OFFSET_DATA_LEN, z_first_page::begin_data(size)),
                FIL_PAGE_TYPE_ZLOB_DATA => part(data_page::OFFSET_DATA_LEN, data_page::LOB_PAGE_DATA),
                _ => None,
            };
            let part = part.ok_or(dberr_t::DB_CORRUPTION)?;
            stream.extend_from_slice(&part[..part.len().min(zdata_len - stream.len())]);
            Ok(mach_read_from_4(p, FIL_PAGE_NEXT))
        })??;
    }
    let mut chunk = Vec::new();
    let want = data_len.min(end - out.len());
    inflate(&mut Box::default(), &stream, want, &mut chunk)?;
    if chunk.len() != want {
        return Err(dberr_t::DB_CORRUPTION);
    }
    out.extend_from_slice(&chunk);
    Ok(())
}

/// `lob::btr_copy_externally_stored_field`: the whole value of a field whose local part is `field`
pub fn btr_copy_externally_stored_field<S: PageSource>(src: &S, field: &[u8], out: &mut Vec<u8>) -> DbResult<()> {
    let r = ref_t::parse(field);
    out.extend_from_slice(&field[..field.len() - BTR_EXTERN_FIELD_REF_SIZE]);
    lob_read(src, &r, r.length as usize, out)
}
