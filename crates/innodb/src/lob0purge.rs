// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/lob/lob0purge.cc, storage/innobase/lob/lob0first.cc,
// storage/innobase/lob/lob0index.cc, storage/innobase/lob/lob0del.cc, storage/innobase/lob/lob0lob.cc.
//! Freeing external values: all of a value when its record goes or gets another one, or only versions of its pages.
//!
//! The pages after the first are freed in small mini-transactions of their own, in an order in which what is left is
//! whole at any time. The first page goes in the mini-transaction of the record, together with the reference to it.

use crate::btr0btr::*;
use crate::btr0pcur::*;
use crate::data0data::*;
use crate::db0err::*;
use crate::dict0mem::*;
use crate::fil0types::*;
use crate::fut0lst::*;
use crate::lob0impl::*;
use crate::lob0lob::*;
use crate::mach0data::*;
use crate::mtr0mtr::*;
use crate::rem0rec::*;
use crate::row0upd::*;
use crate::sync0rw::*;
use crate::trx0undo::*;
use crate::univ::*;
use crate::zlob0first::*;

/// Why a value may go
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct lob_purge_t {
    pub trx_id: trx_id_t,
    pub undo_no: undo_no_t,
    pub rollback: bool,
    /// Type of the undo record, `TRX_UNDO_…_REC`; 0 if it does not matter
    pub rec_type: u8,
}

/// `ref_t::mark_not_partially_updatable` for all external values that the update replaces: the page then says whose
/// purge may free it. `undo` is the undo record of the update. In a mini-transaction of its own.
pub fn mark_not_partially_updatable(
    mtr: &mtr_t,
    index: &dict_index_t,
    b: block_t,
    rec: usize,
    offsets: &Offsets,
    update: &upd_t,
    undo: (trx_id_t, undo_no_t),
) -> DbResult<()> {
    use first_page::*;
    if !index.is_clustered() {
        return Ok(());
    }
    for (i, f) in update.fields.iter().enumerate() {
        if !f.ext_in_old || update.vals.fields[i].ext || !offsets.nth_extern(index, f.field_no) {
            continue;
        }
        let o = rec + btr_rec_get_field_ref_offs(index, offsets, f.field_no);
        let r = ref_get(mtr, ptr_t::new(b, o));
        if r.is_null_relaxed() || r.page_no == FIL_NULL {
            continue;
        }
        let mut lob_mtr = mtr_t::start();
        lob_mtr.log.mode = mtr.log.mode;
        let b = lob_mtr.page_get(page_id_t::new(r.space_id, r.page_no), RW_X_LATCH)?;
        let typ = fil_page_get_type(lob_mtr.page(b));
        if matches!(typ, FIL_PAGE_TYPE_LOB_FIRST | FIL_PAGE_TYPE_ZLOB_FIRST) {
            let p = ptr_t::new(b, 0);
            let flags = lob_mtr.read_1(p.at(OFFSET_FLAGS)) | 1;
            lob_mtr.write_1(p.at(OFFSET_FLAGS), flags);
            lob_mtr.write_bytes(p.at(OFFSET_LAST_TRX_ID), &undo.0.to_be_bytes()[2..]);
            lob_mtr.write_4(p.at(OFFSET_LAST_UNDO_NO), undo.1 as u32);
        }
    }
    Ok(())
}

/// A value of the newer format, from its first page
struct Lob<'a> {
    index: &'a dict_index_t,
    id: page_id_t,
    temporary: bool,
    /// Of a compressed table, in pages `ZLOB`
    is_zip: bool,
}

impl Lob<'_> {
    /// Where the first page has the list of index entries, and that of free ones
    fn lists(&self) -> (usize, usize) {
        match self.is_zip {
            true => (z_first_page::OFFSET_INDEX_LIST, z_first_page::OFFSET_FREE_LIST),
            false => (first_page::OFFSET_INDEX_LIST, first_page::OFFSET_INDEX_FREE_NODES),
        }
    }

    fn start(&self) -> DbResult<(mtr_t, ptr_t)> {
        let mut mtr = mtr_t::start_for(self.temporary);
        let b = mtr.page_get(self.id, RW_X_LATCH)?;
        Ok((mtr, ptr_t::new(b, 0)))
    }

    fn node(&self, mtr: &mut mtr_t, addr: fil_addr_t) -> DbResult<ptr_t> {
        mtr.fut_get_ptr(self.id.space, addr, RW_X_LATCH)
    }

    /// `index_entry_t::free_data_page`
    fn free_data_page(&self, mtr: &mut mtr_t, e: ptr_t) -> DbResult<()> {
        if self.is_zip {
            return z_free_data_pages(mtr, self.index, e);
        }
        let p = e.at(index_entry::OFFSET_PAGE_NO);
        let page_no = mtr.read_4(p);
        if page_no != self.id.page_no && page_no != FIL_NULL {
            let b = mtr.page_get(page_id_t::new(self.id.space, page_no), RW_X_LATCH)?;
            btr_page_free_low(mtr, self.index, b, 0)?;
            mtr.write_4(p, FIL_NULL);
        }
        Ok(())
    }

    /// `first_page_t::make_empty`: frees all pages but the first.
    fn make_empty(&self) -> DbResult<()> {
        let (mut mtr, first) = self.start()?;
        let mut addr = flst_get_first(mtr.page(first.b), self.lists().0);
        while !addr.is_null() {
            let mut e = self.node(&mut mtr, addr)?;
            self.free_data_page(&mut mtr, e)?;
            let mut version = flst_get_first(mtr.page(e.b), e.o + index_entry::OFFSET_VERSIONS);
            while !version.is_null() {
                let v = self.node(&mut mtr, version)?;
                self.free_data_page(&mut mtr, v)?;
                version = flst_get_next_addr(mtr.page(v.b), v.o);
                mtr.restart();
                e = self.node(&mut mtr, addr)?;
            }
            flst_init(&mut mtr, e.at(index_entry::OFFSET_VERSIONS));
            addr = flst_get_next_addr(mtr.page(e.b), e.o);
            mtr.restart();
        }
        drop(mtr);
        let (mut mtr, first) = self.start()?;
        flst_init(&mut mtr, first.at(self.lists().0));
        flst_init(&mut mtr, first.at(self.lists().1));
        drop(mtr);
        if !self.is_zip {
            // `free_all_index_pages`
            return self.free_linked_pages(FIL_PAGE_NEXT);
        }
        loop {
            let (mut mtr, first) = self.start()?;
            if mtr.read_4(first.at(FIL_PAGE_PREV)) != 0 || !free_frag_page_old(&mut mtr, self.index, first)? {
                break;
            }
        }
        // `free_all_frag_pages_new`, `free_all_frag_node_pages`, `free_all_index_pages`
        self.free_linked_pages(FIL_PAGE_PREV)?;
        self.free_linked_pages(z_first_page::OFFSET_FRAG_NODES_PAGE_NO)?;
        self.free_linked_pages(z_first_page::OFFSET_INDEX_PAGE_NO)
    }

    /// Frees the pages of the list that begins at `link` in the first page.
    fn free_linked_pages(&self, link: usize) -> DbResult<()> {
        loop {
            let (mut mtr, first) = self.start()?;
            if !free_linked_page(&mut mtr, self.index, first.at(link))? {
                return Ok(());
            }
        }
    }

    /// `index_entry_t::purge_version`: takes an entry with its page out of the list `base`; returns the next one.
    fn purge_version(&self, mtr: &mut mtr_t, first: ptr_t, base: ptr_t, e: ptr_t) -> DbResult<fil_addr_t> {
        use index_entry::*;
        let next = flst_get_next_addr(mtr.page(e.b), e.o);
        flst_remove(mtr, base, e)?;
        if self.is_zip {
            z_index_entry_purge(mtr, self.index, first, e)?;
            flst_add_first(mtr, first.at(self.lists().1), e)?;
            return Ok(next);
        }
        self.free_data_page(mtr, e)?;
        for o in [OFFSET_PREV, OFFSET_NEXT] {
            flst_write_addr(mtr, e.at(o), FIL_ADDR_NULL);
        }
        flst_init(mtr, e.at(OFFSET_VERSIONS));
        mtr.write_4(e.at(OFFSET_PAGE_NO), FIL_NULL);
        mtr.write_bytes(e.at(OFFSET_TRXID), &[0; 6]);
        mtr.write_bytes(e.at(OFFSET_TRXID_MODIFIER), &[0; 6]);
        mtr.write_4(e.at(OFFSET_TRX_UNDO_NO), 0);
        mtr.write_4(e.at(OFFSET_DATA_LEN), 0);
        flst_add_first(mtr, first.at(self.lists().1), e)?;
        Ok(next)
    }

    /// `rollback`: takes back what the transaction wrote from `undo_no` on. True if nothing is left.
    fn rollback(&self, why: &lob_purge_t) -> DbResult<bool> {
        use index_entry::*;
        let (mut mtr, mut first) = self.start()?;
        let mut addr = flst_get_first(mtr.page(first.b), self.lists().0);
        while !addr.is_null() {
            let e = self.node(&mut mtr, addr)?;
            let page = mtr.page(e.b);
            let mine = mach_read_from_6(page, e.o + OFFSET_TRXID) == why.trx_id
                && mach_read_from_4(page, e.o + OFFSET_TRX_UNDO_NO) as u64 >= why.undo_no;
            if !mine {
                addr = flst_get_next_addr(page, e.o);
            } else {
                // `make_old_version_current`: the next older version comes back.
                let (versions, base) = (e.at(OFFSET_VERSIONS), first.at(self.lists().0));
                if mtr.read_4(versions) > 0 {
                    let old = flst_get_first(mtr.page(versions.b), versions.o);
                    let old = self.node(&mut mtr, old)?;
                    flst_remove(&mut mtr, versions, old)?;
                    let list = mtr.page(e.b)[versions.o..versions.o + FLST_BASE_NODE_SIZE].to_vec();
                    mtr.write_bytes(old.at(OFFSET_VERSIONS), &list);
                    flst_init(&mut mtr, versions);
                    flst_insert_after(&mut mtr, base, e, old)?;
                }
                addr = self.purge_version(&mut mtr, first, base, e)?;
            }
            drop(mtr);
            (mtr, first) = self.start()?;
        }
        Ok(mtr.read_4(first.at(self.lists().0)) == 0)
    }

    /// Frees the versions of pages that the purged change left behind.
    fn purge_versions(&self, why: &lob_purge_t) -> DbResult<()> {
        use index_entry::*;
        let (mut mtr, mut first) = self.start()?;
        let mut addr = flst_get_first(mtr.page(first.b), self.lists().0);
        while !addr.is_null() {
            let e = self.node(&mut mtr, addr)?;
            let versions = e.at(OFFSET_VERSIONS);
            let mut v = flst_get_first(mtr.page(e.b), versions.o);
            while !v.is_null() {
                let old = self.node(&mut mtr, v)?;
                let page = mtr.page(old.b);
                v = if mach_read_from_6(page, old.o + OFFSET_TRXID_MODIFIER) == why.trx_id
                    && mach_read_from_4(page, old.o + OFFSET_TRX_UNDO_NO_MODIFIER) as u64 == why.undo_no
                {
                    self.purge_version(&mut mtr, first, versions, old)?
                } else {
                    flst_get_next_addr(page, old.o)
                };
            }
            addr = flst_get_next_addr(mtr.page(e.b), e.o);
            drop(mtr);
            (mtr, first) = self.start()?;
        }
        Ok(())
    }
}

/// `lob::purge`: frees what `r` refers to, as far as `why` allows. The caller holds the page with the reference in `mtr`
/// and afterwards has to note there that the value is gone. What is to be freed in `mtr` itself, the first page above all,
/// goes to `blocks`, for [`free_lob_blocks`] after the last value: `mtr` must have no page of the space management
/// before. False if there was nothing to do, and the reference stays.
pub fn lob_purge(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    r: &ref_t,
    why: &lob_purge_t,
    blocks: &mut Vec<block_t>,
) -> DbResult<bool> {
    if r.is_null_relaxed() || !r.is_owner() || r.page_no == FIL_NULL || why.rollback && r.is_inherited() {
        return Ok(false);
    }
    let id = page_id_t::new(r.space_id, r.page_no);
    let b = mtr.page_get(id, RW_X_LATCH)?;
    let page_type = fil_page_get_type(mtr.page(b));
    let next_page_no = match page_type {
        FIL_PAGE_TYPE_BLOB | FIL_PAGE_SDI_BLOB => Some(FIL_PAGE_DATA + LOB_HDR_NEXT_PAGE_NO),
        FIL_PAGE_TYPE_ZBLOB | FIL_PAGE_TYPE_ZBLOB2 | FIL_PAGE_SDI_ZBLOB => Some(FIL_PAGE_NEXT),
        FIL_PAGE_TYPE_LOB_FIRST | FIL_PAGE_TYPE_ZLOB_FIRST => None,
        _ => return Err(dberr_t::DB_CORRUPTION),
    };
    if let Some(at) = next_page_no {
        // `Deleter::destroy`: a plain chain, of dictionary information or of at most 128 KiB.
        let mut page_no = r.page_no;
        while page_no != FIL_NULL {
            let b = mtr.page_get(page_id_t::new(r.space_id, page_no), RW_X_LATCH)?;
            page_no = mtr.read_4(ptr_t::new(b, at));
            blocks.push(b);
        }
        return Ok(true);
    }
    let page = mtr.page(b);
    let last = (
        mach_read_from_6(page, first_page::OFFSET_LAST_TRX_ID),
        mach_read_from_4(page, first_page::OFFSET_LAST_UNDO_NO),
    );
    let whole = page[first_page::OFFSET_FLAGS] & 1 != 0;
    // The mini-transactions of the value need its first page.
    mtr.release_page(b);
    let lob = Lob {
        index,
        id,
        temporary: index.table.is_temporary(),
        is_zip: page_type == FIL_PAGE_TYPE_ZLOB_FIRST,
    };
    let all = if why.rollback {
        lob.rollback(why)? || why.rec_type == TRX_UNDO_INSERT_REC
    } else {
        why.rec_type == TRX_UNDO_DEL_MARK_REC
            || matches!(why.rec_type, TRX_UNDO_UPD_EXIST_REC | TRX_UNDO_UPD_DEL_REC)
                && whole
                && last == (why.trx_id, why.undo_no as u32)
    };
    if all {
        lob.make_empty()?;
        blocks.push(mtr.page_get(id, RW_X_LATCH)?);
    } else if !why.rollback {
        lob.purge_versions(why)?;
    }
    Ok(true)
}

/// `BtrContext::free_lob_blocks`
pub fn free_lob_blocks(mtr: &mut mtr_t, index: &dict_index_t, blocks: Vec<block_t>) -> DbResult<()> {
    blocks.into_iter().try_for_each(|b| btr_page_free_low(mtr, index, b, 0))
}

/// `BtrContext::free_externally_stored_fields`: of the cursor's record, which is about to go
pub fn free_externally_stored_fields(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    pcur: &btr_pcur_t,
    offsets: &Offsets,
    why: &lob_purge_t,
) -> DbResult<()> {
    let mut blocks = Vec::new();
    for i in (0..index.n_total_fields().min(offsets.n_fields())).filter(|&i| offsets.nth_extern(index, i)) {
        purge_rec_field(mtr, index, pcur, offsets, i, why, &mut blocks)?;
    }
    free_lob_blocks(mtr, index, blocks)
}

/// The value of field `n` of the cursor's record
fn purge_rec_field(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    pcur: &btr_pcur_t,
    offsets: &Offsets,
    n: usize,
    why: &lob_purge_t,
    blocks: &mut Vec<block_t>,
) -> DbResult<()> {
    let r = ref_get(mtr, field_ref(pcur, index, offsets, n));
    if lob_purge(mtr, index, &r, why, blocks)? {
        ref_clear(mtr, pcur.block(), pcur.rec(), index, offsets, n);
    }
    Ok(())
}

/// The value whose reference an undo record has at `p`
pub(crate) fn purge_field(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    p: ptr_t,
    why: &lob_purge_t,
    blocks: &mut Vec<block_t>,
) -> DbResult<()> {
    let r = ref_get(mtr, p);
    if lob_purge(mtr, index, &r, why, blocks)? {
        ref_set_page_no(mtr, p, FIL_NULL);
        ref_set_length(mtr, p, 0);
    }
    Ok(())
}

/// `BtrContext::free_updated_extern_fields`: a rollback frees the values that its update brought, but for those that
/// `big_rec` replaces.
#[allow(clippy::too_many_arguments)]
pub fn free_updated_extern_fields(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    pcur: &btr_pcur_t,
    offsets: &Offsets,
    trx_id: trx_id_t,
    undo_no: undo_no_t,
    update: &upd_t,
    big_rec: Option<&big_rec_t>,
) -> DbResult<()> {
    let why = lob_purge_t {
        trx_id,
        undo_no,
        rollback: true,
        rec_type: 0,
    };
    let mut blocks = Vec::new();
    for f in &update.fields {
        let kept = big_rec.is_some_and(|b| b.fields.iter().any(|x| x.field_no == f.field_no));
        if offsets.nth_extern(index, f.field_no) && !kept {
            purge_rec_field(mtr, index, pcur, offsets, f.field_no, &why, &mut blocks)?;
        }
    }
    free_lob_blocks(mtr, index, blocks)
}
