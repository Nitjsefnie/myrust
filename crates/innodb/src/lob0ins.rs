// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/lob/lob0ins.cc.
//! Storing a long value the older way, as a plain chain of pages: serialized dictionary information.

use crate::data0data::*;
use crate::db0err::*;
use crate::fil0types::*;
use crate::lob0impl::*;
use crate::lob0lob::*;
use crate::mtr0mtr::*;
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
