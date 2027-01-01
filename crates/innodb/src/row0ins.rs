// Copyright (c) 1996, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/row/row0ins.cc.
//! Inserting a row: its entry into every index, with a look for duplicates in the unique ones.
//!
//! An error `DB_LOCK_WAIT` leaves the node where it was: after the wait the same call goes on from there.

use std::sync::atomic::Ordering::Relaxed;

use crate::btr0cur::*;
use crate::btr0pcur::*;
use crate::data0data::*;
use crate::data0type::*;
use crate::db0err::*;
use crate::dict0boot::*;
use crate::dict0mem::*;
use crate::dict0persist::*;
use crate::gis0rtree::*;
use crate::gis0sea::*;
use crate::lob0impl::*;
use crate::lock0lock::*;
use crate::log0log::*;
use crate::mtr0mtr::*;
use crate::page0cur::*;
use crate::page0page::*;
use crate::rem0cmp::*;
use crate::rem0rec::*;
use crate::row0row::*;
use crate::row0upd::*;
use crate::trx0trx::*;
use crate::univ::*;

/// `ins_node_t`: a row on its way into the indexes. `row` is filled by the caller, for `row_init`'s types.
#[derive(Default)]
pub struct ins_node_t {
    pub row: dtuple_t,
    entry: dtuple_t,
    /// The index whose turn it is
    index: usize,
}

/// `BTR_NO_LOCKING_FLAG` for a temporary table: nobody else sees it. One of the server itself has no transaction either.
pub(crate) fn dml_flags(table: &dict_table_def) -> u32 {
    match (table.is_temporary(), table.is_intrinsic()) {
        (_, true) => BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG,
        (true, false) => BTR_NO_LOCKING_FLAG,
        _ => 0,
    }
}

/// `row_ins_set_rec_lock`: held until the end of the statement at least, whatever the isolation level
#[allow(clippy::too_many_arguments)]
fn row_ins_set_rec_lock(
    mtr: &mtr_t,
    b: block_t,
    rec: usize,
    index: &dict_index_t,
    offsets: &Offsets,
    mode: u32,
    gap_mode: u32,
    trx: &trx_t,
) -> DbResult<()> {
    trx.shared.inherit_all.store(true, Relaxed);
    lock_rec_read_check_and_lock(mtr, b, rec, index, offsets, SELECT_ORDINARY, mode, gap_mode, trx).map(|_| ())
}

/// `row_ins_dupl_error_with_rec`: whether the record is in the way of the entry. One that is marked deleted is not.
fn dupl_error_with_rec(p: &[u8], rec: usize, entry: &dtuple_t, index: &dict_index_t, offsets: &Offsets) -> bool {
    let mut matched = 0;
    cmp_dtuple_rec_with_match(entry, p, rec, index, offsets, &mut matched);
    matched >= index.n_uniq
        && !(index.nulls_are_distinct() && entry.contains_null(index.n_uniq))
        && !rec_get_deleted_flag(p, rec, offsets.comp())
}

fn duplicate(trx: &mut trx_t, index: &dict_index_t) -> dberr_t {
    trx.error_index = Some(index.id);
    dberr_t::DB_DUPLICATE_KEY
}

/// `row_ins_duplicate_error_in_clust`: locks the record with the same key, so that whether it is there does not change.
fn duplicate_error_in_clust(
    mtr: &mtr_t,
    flags: u32,
    cursor: &btr_cur_t,
    index: &dict_index_t,
    entry: &dtuple_t,
    trx: &mut trx_t,
) -> DbResult<()> {
    let page = mtr.page(cursor.block);
    let mode = if trx.allow_duplicates { LOCK_X } else { LOCK_S };
    let mut offsets = Offsets::new();
    let next = page_rec_get_next(page, cursor.rec);
    let at = [
        (
            cursor.low_match >= index.n_uniq && !page_rec_is_infimum(cursor.rec),
            cursor.rec,
        ),
        (cursor.up_match >= index.n_uniq && !page_rec_is_supremum(next), next),
    ];
    for (_, rec) in at.into_iter().filter(|a| a.0) {
        rec_get_offsets(page, rec, index, &mut offsets, ULINT_UNDEFINED);
        if flags & BTR_NO_LOCKING_FLAG == 0 {
            row_ins_set_rec_lock(mtr, cursor.block, rec, index, &offsets, mode, LOCK_REC_NOT_GAP, trx)?;
        }
        if dupl_error_with_rec(page, rec, entry, index, &offsets) {
            return Err(duplicate(trx, index));
        }
    }
    Ok(())
}

/// `row_ins_scan_sec_index_for_duplicate`: goes through the records with the key of the entry, and locks them and the gaps
/// between.
fn scan_sec_index_for_duplicate(
    flags: u32,
    index: &dict_index_t,
    entry: &mut dtuple_t,
    trx: &mut trx_t,
) -> DbResult<()> {
    if index.nulls_are_distinct() && entry.contains_null(index.n_uniq) {
        return Ok(());
    }
    let n_fields_cmp = std::mem::replace(&mut entry.n_fields_cmp, index.n_uniq);
    let r = scan_for_duplicate(flags, index, entry, trx);
    entry.n_fields_cmp = n_fields_cmp;
    r
}

fn scan_for_duplicate(flags: u32, index: &dict_index_t, entry: &dtuple_t, trx: &mut trx_t) -> DbResult<()> {
    let mut mtr = mtr_t::start();
    let mut pcur = btr_pcur_t::default();
    let mut offsets = Offsets::new();
    pcur.open(&mut mtr, index, entry, PAGE_CUR_GE, BTR_SEARCH_LEAF)?;
    loop {
        let (b, rec) = (pcur.block(), pcur.rec());
        let page = mtr.page(b);
        if !page_rec_is_infimum(rec) {
            let supremum = page_rec_is_supremum(rec);
            rec_get_offsets(page, rec, index, &mut offsets, ULINT_UNDEFINED);
            let is_next = !supremum && cmp_dtuple_rec(entry, page, rec, index, &offsets).is_lt();
            if flags & BTR_NO_LOCKING_FLAG == 0 {
                let (mode, gap) = match (trx.allow_duplicates, is_next) {
                    (true, _) => (LOCK_X, LOCK_ORDINARY),
                    (false, true) => (LOCK_S, LOCK_GAP),
                    (false, false) => (LOCK_S, LOCK_ORDINARY),
                };
                row_ins_set_rec_lock(&mtr, b, rec, index, &offsets, mode, gap, trx)?;
            }
            if is_next {
                return Ok(());
            }
            if !supremum && dupl_error_with_rec(page, rec, entry, index, &offsets) {
                return Err(duplicate(trx, index));
            }
        }
        if !pcur.move_to_next(&mut mtr, index)? {
            return Ok(());
        }
    }
}

/// Whether the entry takes the place of a record with its key that is marked deleted: `row_ins_must_modify_rec`
fn must_modify_rec(cursor: &btr_cur_t, index: &dict_index_t) -> bool {
    cursor.low_match >= index.n_unique_in_tree() && !page_rec_is_infimum(cursor.rec)
}

/// `row_ins_clust_index_entry_by_modify`
fn clust_by_modify(
    mtr: &mut mtr_t,
    pcur: &mut btr_pcur_t,
    flags: u32,
    index: &dict_index_t,
    entry: &dtuple_t,
    trx: &mut trx_t,
    tree: bool,
) -> DbResult<()> {
    let mut offsets = Offsets::new();
    pcur.btr_cur.get_offsets(mtr, index, &mut offsets);
    let page = mtr.page(pcur.block());
    let mut update = row_upd_build_difference_binary(index, entry, page, pcur.rec(), &offsets, true)?;
    let (trx_id, undo_no) = (trx.id, trx.undo_no);
    if !tree {
        let c = &mut pcur.btr_cur;
        let r = btr_cur_optimistic_update(mtr, flags, index, c, &mut offsets, &mut update, 0, Some(trx), trx_id);
        return leaf_result(r);
    }
    let flags = flags | BTR_KEEP_POS_FLAG;
    let big_rec = btr_cur_pessimistic_update(
        mtr,
        flags,
        index,
        pcur,
        &mut offsets,
        &mut update,
        0,
        Some(trx),
        trx_id,
        undo_no,
    )?;
    if let Some(b) = big_rec {
        btr_store_big_rec_extern_fields(mtr, index, pcur, &mut offsets, &b, trx.last_undo())?;
    }
    Ok(())
}

/// What the leaf alone was not enough for is `DB_FAIL`.
pub(crate) fn leaf_result(r: DbResult<()>) -> DbResult<()> {
    match r {
        Err(dberr_t::DB_OVERFLOW | dberr_t::DB_UNDERFLOW | dberr_t::DB_ZIP_OVERFLOW) => Err(dberr_t::DB_FAIL),
        r => r,
    }
}

fn mode_of(tree: bool) -> u32 {
    if tree { BTR_MODIFY_TREE } else { BTR_MODIFY_LEAF }
}

/// `row_ins_clust_index_entry_low`
fn clust_index_entry_low(index: &dict_index_t, entry: &mut dtuple_t, trx: &mut trx_t, tree: bool) -> DbResult<()> {
    let flags = dml_flags(&index.table);
    let mut mtr = mtr_t::start_for(index.table.is_temporary());
    let mut pcur = btr_pcur_t::default();
    pcur.open(&mut mtr, index, entry, PAGE_CUR_LE, mode_of(tree))?;
    let cursor = &mut pcur.btr_cur;
    if index.is_unique() && (cursor.up_match >= index.n_uniq || cursor.low_match >= index.n_uniq) {
        duplicate_error_in_clust(&mtr, flags, cursor, index, entry, trx)?;
    }
    if must_modify_rec(cursor, index) {
        return clust_by_modify(&mut mtr, &mut pcur, flags, index, entry, trx, tree);
    }
    let mut offsets = Offsets::new();
    if let Some(n) = row_get_autoinc_counter(index, entry) {
        dict_table_autoinc_log(&mut mtr, &index.table, n);
    }
    let r = btr_cur_optimistic_insert(&mut mtr, flags, index, cursor, &mut offsets, entry, Some(trx));
    let (_, big_rec) = if tree && matches!(r, Err(dberr_t::DB_FAIL)) {
        btr_cur_pessimistic_insert(&mut mtr, flags, index, cursor, &mut offsets, entry, Some(trx))?
    } else {
        r?
    };
    let Some(big_rec) = big_rec else { return Ok(()) };
    // `row_ins_index_entry_big_rec`
    drop(mtr);
    log_sys().free_check();
    let mut mtr = mtr_t::start_for(index.table.is_temporary());
    pcur.open(&mut mtr, index, entry, PAGE_CUR_LE, BTR_MODIFY_TREE)?;
    pcur.btr_cur.get_offsets(&mtr, index, &mut offsets);
    let r = btr_store_big_rec_extern_fields(&mut mtr, index, &mut pcur, &mut offsets, &big_rec, trx.last_undo());
    dtuple_convert_back_big_rec(entry, big_rec);
    r
}

/// `row_ins_clust_index_entry`
pub fn row_ins_clust_index_entry(index: &dict_index_t, entry: &mut dtuple_t, trx: &mut trx_t) -> DbResult<()> {
    log_sys().free_check();
    let r = clust_index_entry_low(index, entry, trx, false);
    if r != Err(dberr_t::DB_FAIL) {
        return r;
    }
    log_sys().free_check();
    clust_index_entry_low(index, entry, trx, true)
}

/// `row_ins_sec_index_entry_low`
fn sec_index_entry_low(index: &dict_index_t, entry: &mut dtuple_t, trx: &mut trx_t, tree: bool) -> DbResult<()> {
    let flags = dml_flags(&index.table);
    let temporary = index.table.is_temporary();
    let mut mtr = mtr_t::start_for(temporary);
    let mut pcur = btr_pcur_t::default();
    let mut grows = false;
    if index.is_spatial() {
        grows = rtr_cur_search_insert(&mut mtr, index, entry, tree, &mut pcur.btr_cur)?;
    } else {
        pcur.open(&mut mtr, index, entry, PAGE_CUR_LE, mode_of(tree))?;
    }
    let c = &pcur.btr_cur;
    if index.is_unique() && (c.low_match >= index.n_uniq || c.up_match >= index.n_uniq) {
        mtr.commit();
        scan_sec_index_for_duplicate(flags, index, entry, trx)?;
        // Nobody can have come between: the gap is locked.
        mtr = mtr_t::start_for(temporary);
        pcur.open(&mut mtr, index, entry, PAGE_CUR_LE, mode_of(tree))?;
    }
    let mut offsets = Offsets::new();
    if must_modify_rec(&pcur.btr_cur, index) {
        // `row_ins_sec_index_entry_by_modify`
        pcur.btr_cur.get_offsets(&mtr, index, &mut offsets);
        let page = mtr.page(pcur.block());
        let mut update = row_upd_build_sec_rec_difference_binary(page, pcur.rec(), index, &offsets, entry);
        if !rec_get_deleted_flag(page, pcur.rec(), offsets.comp()) {
            return Err(dberr_t::DB_CORRUPTION);
        }
        let (flags, u) = (flags | BTR_KEEP_SYS_FLAG, &mut update);
        let (trx_id, undo_no) = (trx.id, trx.undo_no);
        let t = Some(trx);
        if !tree {
            let c = &mut pcur.btr_cur;
            let r = btr_cur_optimistic_update(&mut mtr, flags, index, c, &mut offsets, u, 0, t, trx_id);
            return leaf_result(r);
        }
        btr_cur_pessimistic_update(
            &mut mtr,
            flags,
            index,
            &mut pcur,
            &mut offsets,
            u,
            0,
            t,
            trx_id,
            undo_no,
        )?;
        return enlarge(&mut mtr, index, &pcur.btr_cur, entry, grows);
    }
    let c = &mut pcur.btr_cur;
    let r = btr_cur_optimistic_insert(&mut mtr, flags, index, c, &mut offsets, entry, Some(trx));
    if tree && matches!(r, Err(dberr_t::DB_FAIL)) {
        btr_cur_pessimistic_insert(&mut mtr, flags, index, c, &mut offsets, entry, Some(trx))?;
    } else {
        r?;
    }
    enlarge(&mut mtr, index, &pcur.btr_cur, entry, grows)
}

/// What an insert into an R-tree leaves to be done if the rectangles above the leaf do not cover the new one
pub(crate) fn enlarge(
    mtr: &mut mtr_t,
    index: &dict_index_t,
    c: &btr_cur_t,
    entry: &dtuple_t,
    grows: bool,
) -> DbResult<()> {
    if grows {
        rtr_ins_enlarge_mbr(mtr, index, c.block, &rtr_get_mbr_from_tuple(entry))?;
    }
    Ok(())
}

/// `row_ins_sec_index_entry`
pub fn row_ins_sec_index_entry(index: &dict_index_t, entry: &mut dtuple_t, trx: &mut trx_t) -> DbResult<()> {
    log_sys().free_check();
    let r = sec_index_entry_low(index, entry, trx, false);
    if r != Err(dberr_t::DB_FAIL) {
        return r;
    }
    log_sys().free_check();
    sec_index_entry_low(index, entry, trx, true)
}

/// Whether the trees of the table can be changed: `DB_UNSUPPORTED` where an index needs what is not ported, as rectangles on a globe.
pub fn check_trees_writable(table: &dict_table_t) -> DbResult<()> {
    let bad = |i: &std::sync::Arc<dict_index_t>| i.typ & DICT_MULTI_VALUE != 0 || i.is_geographic();
    match table.indexes.iter().any(bad) {
        true => Err(dberr_t::DB_UNSUPPORTED),
        false => Ok(()),
    }
}

/// Whether rows of the table can be changed. A FULLTEXT index has to hear of them, but not of what is rolled back.
pub fn check_writable(table: &dict_table_t) -> DbResult<()> {
    if table.flags2 & (DICT_TF2_FTS | DICT_TF2_FTS_HAS_DOC_ID) != 0 {
        return Err(dberr_t::DB_UNSUPPORTED);
    }
    check_trees_writable(table)
}

impl ins_node_t {
    /// The next row: every column NULL
    pub fn reset(&mut self, table: &dict_table_t) {
        row_init(&mut self.row, table);
        self.index = 0;
    }

    /// `row_ins_alloc_row_id_step`
    fn alloc_row_id(&mut self, table: &dict_table_t) -> DbResult<()> {
        if !table.first_index().is_unique() {
            let id = match table.is_intrinsic() {
                true => {
                    table
                        .state
                        .sess_row_id
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                        + 1
                }
                false => dict_sys_get_new_row_id()?,
            };
            let n = table.sys_col_no(DATA_ROW_ID);
            self.row.set_field(n, Some(&id.to_be_bytes()[2..]));
        }
        Ok(())
    }

    /// `row_insert_for_mysql_using_cursor`: a row of an intrinsic table. The unique indexes come first, so that nothing is written yet
    /// when a duplicate is found.
    pub fn row_ins_intrinsic(&mut self, table: &dict_table_t, trx: &mut trx_t) -> DbResult<()> {
        self.alloc_row_id(table)?;
        self.row
            .set_field(table.sys_col_no(DATA_TRX_ID), Some(&[0; DATA_TRX_ID_LEN]));
        let (clust, others) = table.indexes.split_first().ok_or(dberr_t::DB_CORRUPTION)?;
        let unique = others.iter().filter(|i| i.is_unique());
        let not_unique = others.iter().filter(|i| !i.is_unique());
        for index in unique.chain(not_unique) {
            if !row_build_index_entry(&mut self.entry, &self.row, None, index)? {
                return Err(dberr_t::DB_CORRUPTION);
            }
            row_ins_sec_index_entry(index, &mut self.entry, trx)?;
        }
        row_build_index_entry(&mut self.entry, &self.row, None, clust)?;
        row_ins_clust_index_entry(clust, &mut self.entry, trx)
    }

    /// `row_ins`: the row goes into the indexes that it is not in yet.
    pub fn row_ins(&mut self, table: &dict_table_t, trx: &mut trx_t) -> DbResult<()> {
        if self.index == 0 {
            self.alloc_row_id(table)?;
            self.row
                .set_field(table.sys_col_no(DATA_TRX_ID), Some(&trx.id.to_be_bytes()[2..]));
            self.row
                .set_field(table.sys_col_no(DATA_ROLL_PTR), Some(&[0; DATA_ROLL_PTR_LEN]));
        }
        while let Some(index) = table.indexes.get(self.index) {
            if !row_build_index_entry(&mut self.entry, &self.row, None, index)? {
                return Err(dberr_t::DB_CORRUPTION);
            }
            if index.is_clustered() {
                row_ins_clust_index_entry(index, &mut self.entry, trx)?;
            } else {
                row_ins_sec_index_entry(index, &mut self.entry, trx)?;
            }
            self.index += 1;
        }
        Ok(())
    }
}
