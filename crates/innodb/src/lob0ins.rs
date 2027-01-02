// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/lob/lob0ins.cc, storage/innobase/lob/zlob0ins.cc.
//! Storing a long value the older way, as a plain chain of pages: serialized dictionary information, and in compressed
//! tables values that are not very long.

use std::sync::atomic::Ordering::Relaxed;

use crate::data0data::*;
use crate::db0err::*;
use crate::dict0mem::DICT_SDI;
use crate::fil0types::*;
use crate::lob0impl::*;
use crate::lob0lob::*;
use crate::mtr0mtr::*;
use crate::page0zip::page_zip_level;
use crate::sync0rw::*;
use crate::univ::*;

/// `Inserter::write_one_blob`
pub(crate) fn insert_noindex(ctx: &mut LobContext<'_>, field: &big_rec_field_t) -> DbResult<()> {
    let index = ctx.index;
    let payload = srv_page_size() - FIL_PAGE_DATA - LOB_HDR_SIZE - FIL_PAGE_DATA_END;
    let mut prev = FIL_NULL;
    let mut written = 0;
    for (i, part) in field.data.chunks(payload).enumerate() {
        if i % COMMIT_FREQ == COMMIT_FREQ - 1 {
            ctx.check_redolog()?;
        }
        let r = ctx.field_ref(field.field_no);
        let mtr = &mut *ctx.mtr;
        let b = alloc_lob_page(mtr, index, prev.wrapping_add(1))?;
        let page_no = mtr.id(b).page_no;
        if prev != FIL_NULL {
            let p = mtr.page_get(page_id_t::new(index.space, prev), RW_X_LATCH)?;
            mtr.write_4(ptr_t::new(p, FIL_PAGE_DATA + LOB_HDR_NEXT_PAGE_NO), page_no);
        }
        let p = ptr_t::new(b, 0);
        mtr.write_2(p.at(FIL_PAGE_TYPE), FIL_PAGE_SDI_BLOB as usize);
        mtr.write_bytes(p.at(FIL_PAGE_DATA + LOB_HDR_SIZE), part);
        mtr.write_4(p.at(FIL_PAGE_DATA + LOB_HDR_PART_LEN), part.len() as u32);
        mtr.write_4(p.at(FIL_PAGE_DATA + LOB_HDR_NEXT_PAGE_NO), FIL_NULL);
        written += part.len();
        ref_set_length(mtr, r, written as u32);
        if prev == FIL_NULL {
            ref_update(mtr, r, index.space, page_no, FIL_PAGE_DATA as u32);
        }
        prev = page_no;
    }
    Ok(())
}

/// `zInserter::write_one_blob`: one zlib stream over as many pages as it needs
pub(crate) fn z_insert_single_stream(ctx: &mut LobContext<'_>, field: &big_rec_field_t) -> DbResult<()> {
    let index = ctx.index;
    let level = page_zip_level.load(Relaxed) as u8;
    let stream = miniz_oxide::deflate::compress_to_vec_zlib(&field.data, level);
    let payload = ctx.mtr.page_size(ctx.pcur.block()).physical - FIL_PAGE_DATA;
    let mut prev = FIL_NULL;
    for (i, part) in stream.chunks(payload).enumerate() {
        if i % COMMIT_FREQ == COMMIT_FREQ - 1 {
            ctx.check_redolog()?;
        }
        let rec_page_no = ctx.mtr.id(ctx.pcur.block()).page_no;
        let mtr = &mut *ctx.mtr;
        let b = alloc_lob_page(mtr, index, prev.wrapping_add(1))?;
        let (p, page_no) = (ptr_t::new(b, 0), mtr.id(b).page_no);
        if prev != FIL_NULL {
            let prev = mtr.page_get(page_id_t::new(index.space, prev), RW_X_LATCH)?;
            mtr.write_4(ptr_t::new(prev, FIL_PAGE_NEXT), page_no);
        }
        let typ = match i {
            _ if index.typ & DICT_SDI != 0 => FIL_PAGE_SDI_ZBLOB,
            0 => FIL_PAGE_TYPE_ZBLOB,
            _ => FIL_PAGE_TYPE_ZBLOB2,
        };
        mtr.write_2(p.at(FIL_PAGE_TYPE), typ as usize);
        mtr.write_4(p.at(FIL_PAGE_NEXT), FIL_NULL);
        mtr.write_4(p.at(FIL_PAGE_PREV), FIL_NULL);
        mtr.write_4(p.at(FIL_PAGE_FILE_FLUSH_LSN), index.space);
        mtr.write_4(p.at(FIL_PAGE_FILE_FLUSH_LSN + 4), rec_page_no);
        mtr.write_bytes(p.at(FIL_PAGE_DATA), part);
        if i == 0 {
            ctx.ref_change(field.field_no, |r| {
                (r.space_id, r.page_no, r.version) = (index.space, page_no, FIL_PAGE_NEXT as u32);
                (r.length, r.flags) = (0, 0);
            });
        }
        prev = page_no;
    }
    ctx.ref_change(field.field_no, |r| r.length = field.data.len() as u32);
    Ok(())
}
