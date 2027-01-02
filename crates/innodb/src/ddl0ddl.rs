// Copyright (c) 2020, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/ddl/ddl0ddl.cc, ddl0builder.cc, ddl0loader.cc, ddl0rtree.cc.
//! A new secondary index of a table that has rows: reads the clustered index, sorts the entries and puts them into the tree.
//!
//! shortcut: the entries are sorted in batches of memory and go into the tree one by one, where C++ sorts them with files and builds
//! the tree from its leaves; and nobody may change the table meanwhile, so that there is no log of changes to apply.

use std::cmp::Ordering;

use crate::btr0cur::*;
use crate::btr0pcur::*;
use crate::data0data::*;
use crate::db0err::*;
use crate::dict0mem::*;
use crate::gis0sea::*;
use crate::log0log::log_sys;
use crate::mtr0mtr::*;
use crate::page0cur::*;
use crate::page0page::*;
use crate::rem0cmp::*;
use crate::rem0rec::*;
use crate::row0ins::*;
use crate::row0row::*;
use crate::univ::*;

/// Entries that are sorted at once
const BATCH: usize = 1 << 17;

/// Which entries of a UNIQUE index are the same is told by the first `n_uniq` fields, unless one is NULL.
fn cmp_entries(index: &dict_index_t, a: &dtuple_t, b: &dtuple_t) -> Ordering {
    (0..a.n_fields_cmp)
        .map(|i| {
            let typ = &a.fields[i].typ;
            cmp_data(
                typ.mtype,
                typ.prtype,
                index.get_field(i).is_ascending,
                a.field(i),
                b.field(i),
            )
        })
        .find(|o| o.is_ne())
        .unwrap_or(Ordering::Equal)
}

/// Puts an entry into the tree of an index that nobody else knows, which `trx_id` makes. `DB_DUPLICATE_KEY` if its key is there already.
fn insert(index: &dict_index_t, entry: &mut dtuple_t, trx_id: trx_id_t) -> DbResult<()> {
    let flags = BTR_NO_UNDO_LOG_FLAG | BTR_NO_LOCKING_FLAG;
    log_sys().free_check();
    let mut mtr = mtr_t::start_for(index.table.is_temporary());
    let mut offsets = Offsets::new();
    for mode in [BTR_MODIFY_LEAF, BTR_MODIFY_TREE] {
        let (mut cursor, leaf) = (btr_cur_t::default(), mode == BTR_MODIFY_LEAF);
        let mut grows = false;
        if index.is_spatial() {
            match rtr_cur_search_insert(&mut mtr, index, entry, !leaf, &mut cursor) {
                Err(dberr_t::DB_FAIL) if leaf => {
                    mtr.restart();
                    continue;
                }
                r => grows = r?,
            }
        } else {
            btr_cur_search_to_nth_level(&mut mtr, index, 0, entry, PAGE_CUR_LE, mode, &mut cursor)?;
        }
        if index.is_unique() && !entry.contains_null(index.n_uniq) {
            let on_rec = page_rec_is_user_rec(cursor.rec);
            if on_rec && cursor.low_match >= index.n_uniq || cursor.up_match >= index.n_uniq {
                return Err(dberr_t::DB_DUPLICATE_KEY);
            }
        }
        // A leaf of an R-tree may have room, and only the rectangles above it have to grow.
        let mut done = Err(dberr_t::DB_FAIL);
        if leaf || index.is_spatial() {
            done = btr_cur_optimistic_insert(&mut mtr, flags, index, &mut cursor, &mut offsets, entry, None);
        }
        if !leaf && matches!(done, Err(dberr_t::DB_FAIL)) {
            done = btr_cur_pessimistic_insert(&mut mtr, flags, index, &mut cursor, &mut offsets, entry, None);
        }
        match done {
            Err(dberr_t::DB_FAIL) if leaf => mtr.restart(),
            done => {
                done?;
                enlarge(&mut mtr, index, &cursor, entry, grows)?;
                let (page, log) = mtr.page_mut(cursor.block);
                page_update_max_trx_id(page, trx_id, log);
                return Ok(());
            }
        }
    }
    Err(dberr_t::DB_FAIL)
}

/// `ddl::Context::build`: fills index number `n` of the table. With `DB_DUPLICATE_KEY` comes the row that has the key of another.
pub fn ddl_build_index(
    table: &dict_table_t,
    n: usize,
    trx_id: trx_id_t,
    is_interrupted: &dyn Fn() -> bool,
) -> Result<(), (dberr_t, Option<dtuple_t>)> {
    let (clust, index) = (table.first_index(), &table.indexes[n]);
    let comp = clust.table.is_comp();
    let has_virtual = index.has_virtual();
    let failed = |e| (e, None);
    let mut batch: Vec<dtuple_t> = Vec::new();
    let (mut row, mut ext, mut offsets) = (dtuple_t::default(), row_ext_t::default(), Offsets::new());
    let mut mtr = mtr_t::start();
    let mut pcur = btr_pcur_t::default();
    pcur.open_at_side(&mut mtr, true, clust, BTR_SEARCH_LEAF)
        .map_err(failed)?;
    loop {
        let more = pcur.move_to_next_user_rec(&mut mtr, clust).map_err(failed)?;
        if more {
            let (p, rec) = (mtr.page(pcur.block()), pcur.rec());
            if !rec_get_deleted_flag(p, rec, comp) {
                rec_get_offsets(p, rec, clust, &mut offsets, ULINT_UNDEFINED);
                row_build(&mut row, p, rec, clust, &offsets);
                ext.fill(&clust.table, &row).map_err(failed)?;
                if has_virtual {
                    row_compute_v_cols(&mut row, &clust.table).map_err(failed)?;
                }
                let mut entry = dtuple_t::default();
                row_build_index_entry(&mut entry, &row, Some(&ext), index).map_err(failed)?;
                batch.push(entry);
            }
        }
        if more && batch.len() < BATCH {
            continue;
        }
        if more {
            pcur.store_position(&mtr, clust);
        }
        pcur.commit(&mut mtr);
        // `RTree_inserter` takes the rows as they come.
        if !index.is_spatial() {
            batch.sort_by(|a, b| cmp_entries(index, a, b));
        }
        for mut entry in batch.drain(..) {
            if is_interrupted() {
                return Err(failed(dberr_t::DB_INTERRUPTED));
            }
            insert(index, &mut entry, trx_id).map_err(|e| (e, Some(entry)))?;
        }
        if !more {
            return Ok(());
        }
        mtr.restart();
        pcur.restore_position(&mut mtr, clust, BTR_SEARCH_LEAF)
            .map_err(failed)?;
    }
}
