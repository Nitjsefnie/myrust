// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/lob/lob0impl.cc, storage/innobase/lob/lob0first.cc,
// storage/innobase/lob/lob0index.cc, storage/innobase/lob/lob0pages.cc, storage/innobase/lob/lob0util.cc,
// storage/innobase/lob/lob0lob.cc.
//! Storing long values outside their record: the first page with ten index entries, further pages for data and for
//! entries. All of it happens in the mini-transaction that has the record's page, which commits and begins anew after
//! every few pages.

use crate::btr0btr::*;
use crate::btr0cur::*;
use crate::btr0pcur::*;
use crate::data0data::*;
use crate::db0err::*;
use crate::dict0mem::*;
use crate::fil0fil::*;
use crate::fil0types::*;
use crate::fsp0fsp::*;
use crate::fsp0types::*;
use crate::fut0lst::*;
use crate::lob0ins::*;
use crate::lob0lob::*;
use crate::log0log::*;
use crate::mtr0log::*;
use crate::mtr0mtr::*;
use crate::page0zip::page_zip_write_blob_ptr;
use crate::rem0rec::*;
use crate::row0upd::*;
use crate::sync0rw::*;
use crate::univ::*;
use crate::zlob0first::*;

/// Pages written before the mini-transaction begins anew
pub(crate) const COMMIT_FREQ: usize = 4;

/// `btr_rec_get_field_ref_offs`: where in the record the reference of an external field is
pub fn btr_rec_get_field_ref_offs(index: &dict_index_t, offsets: &Offsets, n: usize) -> usize {
    let (o, len) = offsets.nth(index, n);
    o + len as usize - BTR_EXTERN_FIELD_REF_SIZE
}

/// The reference of field `n` of the cursor's record
pub(crate) fn field_ref(pcur: &btr_pcur_t, index: &dict_index_t, offsets: &Offsets, n: usize) -> ptr_t {
    ptr_t::new(pcur.block(), pcur.rec() + btr_rec_get_field_ref_offs(index, offsets, n))
}

pub(crate) fn ref_get(mtr: &mtr_t, r: ptr_t) -> ref_t {
    ref_t::parse(&mtr.page(r.b)[r.o..r.o + BTR_EXTERN_FIELD_REF_SIZE])
}

/// `ref_t::set_length`: the flags go with it.
pub(crate) fn ref_set_length(mtr: &mut mtr_t, r: ptr_t, len: u32) {
    mtr.write_4(r.at(BTR_EXTERN_LEN), 0);
    mtr.write_4(r.at(BTR_EXTERN_LEN + 4), len);
}

pub(crate) fn ref_set_page_no(mtr: &mut mtr_t, r: ptr_t, page_no: page_no_t) {
    mtr.write_4(r.at(BTR_EXTERN_PAGE_NO), page_no);
}

/// `ref_t::update`
pub(crate) fn ref_update(mtr: &mut mtr_t, r: ptr_t, space: space_id_t, page_no: page_no_t, version: u32) {
    mtr.write_4(r.at(BTR_EXTERN_SPACE_ID), space);
    ref_set_page_no(mtr, r, page_no);
    mtr.write_4(r.at(BTR_EXTERN_OFFSET), version);
}

/// Changes a reference in a page with a compressed form, and there too (`zblob_write_blobref`). False if the page has none.
fn ref_change(
    page: &mut [u8],
    rec: usize,
    index: &dict_index_t,
    offsets: &Offsets,
    n: usize,
    log: &mut mlog_t,
    f: impl FnOnce(&mut ref_t),
) -> bool {
    let Some(zip) = log.zip.clone() else { return false };
    let o = rec + btr_rec_get_field_ref_offs(index, offsets, n);
    let field = &mut page[o..o + BTR_EXTERN_FIELD_REF_SIZE];
    let mut r = ref_t::parse(field);
    f(&mut r);
    field.copy_from_slice(&r.write());
    page_zip_write_blob_ptr(&mut zip.lock(), page, rec, index, offsets, n, log);
    true
}

/// Sets or takes back a flag of the reference of field `n`: `set_ownership_of_extern_field`, `ref_t::set_being_modified`
fn set_flag_of_extern_field(
    mtr: &mut mtr_t,
    b: block_t,
    rec: usize,
    index: &dict_index_t,
    offsets: &Offsets,
    n: usize,
    (flag, on): (u8, bool),
) {
    let (page, log) = mtr.page_mut(b);
    let change = |r: &mut ref_t| r.flags = if on { r.flags | flag } else { r.flags & !flag };
    if !ref_change(page, rec, index, offsets, n, log, change) {
        let r = ptr_t::new(b, rec + btr_rec_get_field_ref_offs(index, offsets, n));
        ref_set_flag(mtr, r, flag, on);
    }
}

/// The value of field `n` is gone.
pub(crate) fn ref_clear(mtr: &mut mtr_t, b: block_t, rec: usize, index: &dict_index_t, offsets: &Offsets, n: usize) {
    let (page, log) = mtr.page_mut(b);
    let clear = |r: &mut ref_t| (r.page_no, r.length, r.flags) = (FIL_NULL, 0, 0);
    if !ref_change(page, rec, index, offsets, n, log, clear) {
        let p = ptr_t::new(b, rec + btr_rec_get_field_ref_offs(index, offsets, n));
        ref_set_page_no(mtr, p, FIL_NULL);
        ref_set_length(mtr, p, 0);
    }
}

fn ref_set_flag(mtr: &mut mtr_t, r: ptr_t, flag: u8, on: bool) {
    let old = mtr.read_1(r.at(BTR_EXTERN_LEN)) as u8;
    let new = if on { old | flag } else { old & !flag };
    mtr.write_1(r.at(BTR_EXTERN_LEN), new as usize);
}

/// `BtrContext::unmark_extern_fields`: a record that is not marked deleted owns all its external values.
pub fn btr_cur_unmark_extern_fields(
    page: &mut [u8],
    rec: usize,
    index: &dict_index_t,
    offsets: &Offsets,
    log: &mut mlog_t,
) {
    if !offsets.any_extern() {
        return;
    }
    for i in (0..index.n_total_fields().min(offsets.n_fields())).filter(|&i| offsets.nth_extern(index, i)) {
        if ref_change(page, rec, index, offsets, i, log, |r| r.flags &= !BTR_EXTERN_OWNER_FLAG) {
            continue;
        }
        let o = rec + btr_rec_get_field_ref_offs(index, offsets, i) + BTR_EXTERN_LEN;
        let flags = page[o] & !BTR_EXTERN_OWNER_FLAG;
        mlog_write_1(page, o, flags as usize, log);
    }
}

/// `BtrContext::disown_inherited_fields`: the record that an update of the key leaves behind gives its external values
/// to the new one, but for those that the update changes.
pub fn btr_cur_disown_inherited_fields(
    mtr: &mut mtr_t,
    b: block_t,
    rec: usize,
    index: &dict_index_t,
    offsets: &Offsets,
    update: &upd_t,
) {
    for i in 0..index.n_total_fields().min(offsets.n_fields()) {
        if offsets.nth_extern(index, i) && update.find(i).is_none() {
            set_flag_of_extern_field(mtr, b, rec, index, offsets, i, (BTR_EXTERN_OWNER_FLAG, true));
        }
    }
}

/// `alloc_lob_page`
pub(crate) fn alloc_lob_page(mtr: &mut mtr_t, index: &dict_index_t, hint: page_no_t) -> DbResult<block_t> {
    let n = fsp_reserve_free_extents(mtr, index.space, 1, FSP_BLOB, 1)?;
    let b = btr_page_alloc(mtr, index, hint, FSP_NO_DIR, 0);
    if n > 0 {
        fil_space_release_free_extents(&*fil_space_acquire(index.space)?, n);
    }
    b
}

/// The page of a value after `page`: `get_next_page`. Of the first page: the first page of index entries.
const NEXT_PAGE: usize = FIL_PAGE_NEXT;

/// `first_page_t::alloc`
fn first_page_alloc(mtr: &mut mtr_t, index: &dict_index_t) -> DbResult<block_t> {
    use first_page::*;
    let b = alloc_lob_page(mtr, index, FIL_NULL)?;
    let p = ptr_t::new(b, 0);
    mtr.write_2(p.at(FIL_PAGE_TYPE), FIL_PAGE_TYPE_LOB_FIRST as usize);
    mtr.write_1(p.at(OFFSET_VERSION), 0);
    mtr.write_1(p.at(OFFSET_FLAGS), 0);
    mtr.write_4(p.at(OFFSET_DATA_LEN), 0);
    set_trx_id(mtr, p.at(OFFSET_TRX_ID), 0);
    flst_init(mtr, p.at(OFFSET_INDEX_LIST));
    flst_init(mtr, p.at(OFFSET_INDEX_FREE_NODES));
    for i in 0..NODE_COUNT {
        let node = p.at(LOB_PAGE_DATA + i * index_entry::SIZE);
        flst_add_last(mtr, p.at(OFFSET_INDEX_FREE_NODES), node)?;
    }
    mtr.write_4(p.at(NEXT_PAGE), FIL_NULL);
    Ok(b)
}

pub(crate) fn set_trx_id(mtr: &mut mtr_t, p: ptr_t, id: trx_id_t) {
    mtr.write_bytes(p, &id.to_be_bytes()[2..]);
}

/// `first_page_t::alloc_index_entry`
fn alloc_index_entry(mtr: &mut mtr_t, index: &dict_index_t, first: ptr_t) -> DbResult<ptr_t> {
    let free_list = first.at(first_page::OFFSET_INDEX_FREE_NODES);
    let get_first = |mtr: &mtr_t| flst_get_first(mtr.page(free_list.b), free_list.o);
    if get_first(mtr).is_null() {
        // `node_page_t::alloc`
        let b = alloc_lob_page(mtr, index, FIL_NULL)?;
        let p = ptr_t::new(b, 0);
        mtr.write_2(p.at(FIL_PAGE_TYPE), FIL_PAGE_TYPE_LOB_INDEX as usize);
        mtr.write_1(p.at(FIL_PAGE_DATA), 0);
        let next = mtr.read_4(first.at(NEXT_PAGE));
        mtr.write_4(p.at(NEXT_PAGE), next);
        mtr.write_4(first.at(NEXT_PAGE), mtr.id(b).page_no);
        let begin = FIL_PAGE_DATA + 1;
        let n = (srv_page_size() - begin - FIL_PAGE_DATA_END) / index_entry::SIZE;
        for i in 0..n {
            flst_add_last(mtr, free_list, p.at(begin + i * index_entry::SIZE))?;
        }
    }
    let addr = get_first(mtr);
    let node = mtr.fut_get_ptr(index.space, addr, RW_X_LATCH)?;
    flst_remove(mtr, free_list, node)?;
    Ok(node)
}

/// Fills an index entry for a page of a new value and puts it at the end of the list.
fn add_index_entry(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    first: ptr_t,
    page_no: page_no_t,
    len: usize,
    (trx_id, undo_no): (trx_id_t, undo_no_t),
) -> DbResult<()> {
    use index_entry::*;
    let e = alloc_index_entry(mtr, index, first)?;
    flst_init(mtr, e.at(OFFSET_VERSIONS));
    set_trx_id(mtr, e.at(OFFSET_TRXID), trx_id);
    set_trx_id(mtr, e.at(OFFSET_TRXID_MODIFIER), trx_id);
    mtr.write_4(e.at(OFFSET_TRX_UNDO_NO), undo_no as u32);
    mtr.write_4(e.at(OFFSET_TRX_UNDO_NO_MODIFIER), undo_no as u32);
    mtr.write_4(e.at(OFFSET_PAGE_NO), page_no);
    mtr.write_4(e.at(OFFSET_DATA_LEN), len as u32);
    mtr.write_4(e.at(OFFSET_LOB_VERSION), 1);
    flst_add_last(mtr, first.at(first_page::OFFSET_INDEX_LIST), e)
}

/// The cursor and its mini-transaction while external values are written
pub(crate) struct LobContext<'a> {
    pub mtr: &'a mut mtr_t,
    pub index: &'a dict_index_t,
    pub pcur: &'a mut btr_pcur_t,
    pub offsets: &'a Offsets,
}

impl LobContext<'_> {
    pub fn field_ref(&self, n: usize) -> ptr_t {
        field_ref(self.pcur, self.index, self.offsets, n)
    }

    /// Changes the reference of field `n` of the record, which is in a page with a compressed form.
    pub fn ref_change(&mut self, n: usize, f: impl FnOnce(&mut ref_t)) {
        let (page, log) = self.mtr.page_mut(self.pcur.block());
        let changed = ref_change(page, self.pcur.rec(), self.index, self.offsets, n, log, f);
        debug_assert!(changed, "only compressed tables have such values");
    }

    fn set_being_modified(&mut self, n: usize, on: bool) {
        let (b, rec) = (self.pcur.block(), self.pcur.rec());
        let flag = (BTR_EXTERN_BEING_MODIFIED_FLAG, on);
        set_flag_of_extern_field(self.mtr, b, rec, self.index, self.offsets, n, flag);
    }

    /// `check_redolog`: commits and comes back to the record, which cannot have gone: the transaction has a lock on it.
    pub fn check_redolog(&mut self) -> DbResult<()> {
        let mode = match self.pcur.latch_mode {
            BTR_MODIFY_PREV | BTR_CONT_MODIFY_TREE => BTR_MODIFY_TREE,
            m => m,
        };
        self.pcur.store_position(self.mtr, self.index);
        self.mtr.restart();
        log_sys().free_check();
        if self.pcur.restore_position(self.mtr, self.index, mode)? {
            Ok(())
        } else {
            Err(dberr_t::DB_CORRUPTION)
        }
    }
}

/// `lob::insert`: writes one value and sets the reference in the record.
fn insert(ctx: &mut LobContext<'_>, field: &big_rec_field_t, undo: (trx_id_t, undo_no_t)) -> DbResult<()> {
    let (index, r) = (ctx.index, ctx.field_ref(field.field_no));
    if ref_get(ctx.mtr, r).length > 0 {
        ref_set_length(ctx.mtr, r, 0);
    }
    let size = srv_page_size();
    let mtr = &mut *ctx.mtr;
    let b = first_page_alloc(mtr, index)?;
    let first_no = mtr.id(b).page_no;
    let mut first = ptr_t::new(b, 0);
    set_trx_id(mtr, first.at(first_page::OFFSET_LAST_TRX_ID), undo.0);
    mtr.write_4(first.at(first_page::OFFSET_LOB_VERSION), 1);
    let (now, mut rest) = field
        .data
        .split_at(field.data.len().min(size - first_page::DATA_BEGIN - FIL_PAGE_DATA_END));
    mtr.write_bytes(first.at(first_page::DATA_BEGIN), now);
    add_index_entry(mtr, index, first, first_no, now.len(), undo)?;
    set_trx_id(mtr, first.at(first_page::OFFSET_TRX_ID), undo.0);
    mtr.write_4(first.at(first_page::OFFSET_DATA_LEN), now.len() as u32);
    let mut n_pages = 0;
    while !rest.is_empty() {
        let mtr = &mut *ctx.mtr;
        // `data_page_t::alloc`
        let b = alloc_lob_page(mtr, index, FIL_NULL)?;
        let p = ptr_t::new(b, 0);
        mtr.write_2(p.at(FIL_PAGE_TYPE), FIL_PAGE_TYPE_LOB_DATA as usize);
        mtr.write_1(p.at(data_page::OFFSET_VERSION), 0);
        mtr.write_4(p.at(NEXT_PAGE), FIL_NULL);
        let now;
        (now, rest) = rest.split_at(rest.len().min(size - data_page::LOB_PAGE_DATA - FIL_PAGE_DATA_END));
        mtr.write_bytes(p.at(data_page::LOB_PAGE_DATA), now);
        mtr.write_4(p.at(data_page::OFFSET_DATA_LEN), now.len() as u32);
        set_trx_id(mtr, p.at(data_page::OFFSET_TRX_ID), undo.0);
        let page_no = mtr.id(b).page_no;
        add_index_entry(mtr, index, first, page_no, now.len(), undo)?;
        n_pages += 1;
        if n_pages % COMMIT_FREQ == 0 {
            ctx.check_redolog()?;
            first.b = ctx.mtr.page_get(page_id_t::new(index.space, first_no), RW_X_LATCH)?;
        }
    }
    let r = ctx.field_ref(field.field_no);
    ref_update(ctx.mtr, r, index.space, first_no, 1);
    ref_set_length(ctx.mtr, r, field.data.len() as u32);
    Ok(())
}

/// `btr_store_big_rec_extern_fields`: writes the values of `big_rec` and their references in the record of `pcur`, which
/// `mtr` has X-latched. `mtr` commits and begins anew meanwhile, and the cursor may be on another page at the end.
/// `undo` is the last undo record of the transaction, (0, 0) without one.
pub fn btr_store_big_rec_extern_fields(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    pcur: &mut btr_pcur_t,
    offsets: &mut Offsets,
    big_rec: &big_rec_t,
    undo: (trx_id_t, undo_no_t),
) -> DbResult<()> {
    // The pages come out of the tree's segment: as in MySQL who stores them has the latch of the tree.
    debug_assert!(
        mtr.owns_index(index) || index.table.is_intrinsic(),
        "values of index {} stored without its latch",
        index.name
    );
    for f in &big_rec.fields {
        offsets.make_nth_extern(index, f.field_no);
    }
    let mut ctx = LobContext {
        mtr,
        index,
        pcur,
        offsets,
    };
    // Who reads without a transaction must not follow the references before they are complete.
    for f in &big_rec.fields {
        ctx.set_being_modified(f.field_no, true);
    }
    let is_zip = index.table.zip_ssize() != 0;
    let r = ctx.check_redolog().and_then(|()| {
        big_rec.fields.iter().try_for_each(|f| {
            if is_zip && (index.typ & DICT_SDI != 0 || f.data.len() <= Z_CHUNK_SIZE) {
                z_insert_single_stream(&mut ctx, f)
            } else if is_zip {
                z_insert(&mut ctx, f, undo)
            } else if index.typ & DICT_SDI != 0 {
                insert_noindex(&mut ctx, f)
            } else {
                insert(&mut ctx, f, undo)
            }
        })
    });
    if r != Err(dberr_t::DB_CORRUPTION) {
        for f in &big_rec.fields {
            ctx.set_being_modified(f.field_no, false);
        }
    }
    r
}
