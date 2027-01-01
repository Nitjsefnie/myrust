// Copyright (c) 1997, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/row/row0undo.cc, storage/innobase/include/row0undo.h.
//! Undoing the changes of a transaction one by one, the last one first.

use std::sync::Arc;

use crate::btr0cur::*;
use crate::btr0pcur::*;
use crate::data0data::*;
use crate::db0err::*;
use crate::dict0dict::*;
use crate::dict0mem::*;
use crate::lock0lock::*;
use crate::log0log::*;
use crate::mtr0mtr::*;
use crate::rem0rec::*;
use crate::row0row::*;
use crate::row0uins::*;
use crate::row0umod::*;
use crate::row0upd::*;
use crate::trx0rec::*;
use crate::trx0undo::*;
use crate::univ::*;

/// Neither locks nor undo records, and the system columns are the update's.
pub const ROLLBACK_FLAGS: u32 = BTR_NO_LOCKING_FLAG | BTR_NO_UNDO_LOG_FLAG | BTR_KEEP_SYS_FLAG | BTR_KEEP_POS_FLAG;

/// `undo_node_t`: the change that is being undone
#[derive(Default)]
pub struct undo_node_t {
    pub trx_id: trx_id_t,
    /// Only the last statement or what came after a savepoint, with gap locks: they stay.
    pub partial: bool,
    pub roll_ptr: roll_ptr_t,
    pub undo_no: undo_no_t,
    pub rec_type: u8,
    pub cmpl_info: u32,
    /// The transaction that wrote the version which comes back
    pub new_trx_id: trx_id_t,
    pub update: upd_t,
    pub table: Option<Arc<dict_table_t>>,
    /// The record in the clustered index
    pub pcur: btr_pcur_t,
    pub row: dtuple_t,
    pub ext: row_ext_t,
    /// The row as it will be, for `TRX_UNDO_UPD_EXIST_REC`
    pub undo_row: dtuple_t,
    pub undo_ext: row_ext_t,
}

/// `row_undo_search_clust_to_pcur`: puts the cursor on the record that the undo record is of. False if there is none: the
/// server had stopped before the change, or after it was undone.
fn search_clust_to_pcur(
    node: &mut undo_node_t,
    clust: &dict_index_t,
    r: &dtuple_t,
    v_row: &dtuple_t,
) -> DbResult<bool> {
    let mut mtr = mtr_t::start_for(clust.table.is_temporary());
    if !row_search_on_row_ref(&mut mtr, &mut node.pcur, BTR_MODIFY_LEAF, clust, r)? {
        return Ok(false);
    }
    let (page, rec) = (mtr.page(node.pcur.block()), node.pcur.rec());
    let mut offsets = Offsets::new();
    rec_get_offsets(page, rec, clust, &mut offsets, ULINT_UNDEFINED);
    if row_get_rec_roll_ptr(page, rec, clust, &offsets) != node.roll_ptr {
        return Ok(false);
    }
    row_build(&mut node.row, page, rec, clust, &offsets);
    if clust.table.has_indexed_v_cols() {
        // `row_upd_replace_vcol`: the undo record has the values before the change of all of them, and after it of those that it changed.
        node.row.copy_v_fields(v_row);
        for (i, &v) in node.update.v_cols.iter().enumerate() {
            let typ = clust.table.v_cols[v].typ;
            node.row.set_v_field(v, typ, node.update.v_change(i).0);
        }
    }
    if clust.table.has_atomic_blobs() {
        node.ext.fill(&clust.table, &node.row)?;
    }
    if node.rec_type == TRX_UNDO_UPD_EXIST_REC {
        node.undo_row = node.row.clone();
        row_upd_replace(&mut node.undo_row, clust, &node.update);
        node.undo_ext.fill(&clust.table, &node.undo_row)?;
    }
    node.pcur.store_position(&mtr, clust);
    node.pcur.commit(&mut mtr);
    Ok(true)
}

/// `row_undo`: undoes the change that `undo_rec` tells of.
pub fn row_undo(node: &mut undo_node_t, undo_rec: &[u8], roll_ptr: roll_ptr_t) -> DbResult<()> {
    let pars = trx_undo_rec_get_pars(undo_rec)?;
    (node.roll_ptr, node.undo_no) = (roll_ptr, pars.undo_no);
    (node.rec_type, node.cmpl_info) = (pars.typ, pars.cmpl_info);
    if node.table.as_ref().is_none_or(|t| t.id != pars.table_id) {
        node.table = dict_sys().open_on_id(pars.table_id)?;
    }
    // A table that is gone needs no undoing.
    let Some(table) = node.table.clone() else { return Ok(()) };
    let clust = table.first_index();
    let mut pos = pars.pos;
    let r = if pars.typ == TRX_UNDO_INSERT_REC {
        node.update.clear();
        trx_undo_rec_get_row_ref(undo_rec, &mut pos, clust)?
    } else {
        let old = trx_undo_rec_get_update(undo_rec, &pars, clust)?;
        node.new_trx_id = old.trx_id;
        node.update = old.update;
        pos = old.pos;
        old.row_ref
    };
    let mut v_row = dtuple_t::default();
    if table.has_indexed_v_cols() {
        v_row.init_v(table.v_cols.len());
        if pars.cmpl_info & UPD_NODE_NO_ORD_CHANGE == 0 {
            trx_undo_read_v_cols(undo_rec, pos, clust, &mut v_row)?;
        }
    }
    if !search_clust_to_pcur(node, clust, &r, &v_row)? {
        return Ok(());
    }
    if pars.typ == TRX_UNDO_INSERT_REC {
        row_undo_ins(node, &table)
    } else {
        row_undo_mod(node, &table)
    }
}

/// `row_convert_impl_to_expl_if_needed`: what is only rolled back to a savepoint keeps its locks, so that the gap stays
/// locked when the record goes.
pub fn row_convert_impl_to_expl_if_needed(
    mtr: &mtr_t,
    cursor: &btr_cur_t,
    index: &dict_index_t,
    node: &undo_node_t,
) -> DbResult<()> {
    if !node.partial || index.table.is_temporary() {
        return Ok(());
    }
    let mut offsets = Offsets::new();
    cursor.get_offsets(mtr, index, &mut offsets);
    lock_rec_convert_impl_to_expl(mtr, cursor.block, cursor.rec, index, &offsets)
}

/// Runs `f` with the leaf latched only, then, if it says `DB_FAIL`, with the tree. A tablespace that is full for the moment
/// is given time.
pub fn leaf_then_tree(f: &mut dyn FnMut(bool) -> DbResult<()>) -> DbResult<()> {
    log_sys().free_check();
    let mut r = f(false);
    let mut n_tries = 0;
    while matches!(r, Err(dberr_t::DB_FAIL)) || matches!(r, Err(dberr_t::DB_OUT_OF_FILE_SPACE)) && n_tries < 100 {
        n_tries += (r != Err(dberr_t::DB_FAIL)) as u32;
        if n_tries > 0 {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        log_sys().free_check();
        r = f(true);
        if r == Err(dberr_t::DB_FAIL) {
            return Err(dberr_t::DB_ERROR);
        }
    }
    r
}

/// The latch mode for deleting a record
pub fn delete_mode(tree: bool) -> u32 {
    if tree {
        BTR_MODIFY_TREE | BTR_LATCH_FOR_DELETE
    } else {
        BTR_MODIFY_LEAF
    }
}

/// Deletes the cursor's record of a secondary index.
pub fn delete_sec_rec(mtr: &mut mtr_t, index: &dict_index_t, pcur: &mut btr_pcur_t, tree: bool) -> DbResult<()> {
    if tree {
        return btr_cur_pessimistic_delete(mtr, false, index, &mut pcur.btr_cur, 0, false).map(|_| ());
    }
    if btr_cur_optimistic_delete(mtr, index, &mut pcur.btr_cur)? {
        Ok(())
    } else {
        Err(dberr_t::DB_FAIL)
    }
}
