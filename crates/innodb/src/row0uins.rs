// Copyright (c) 1997, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/row/row0uins.cc.
//! Undoing an insert.

use crate::btr0cur::*;
use crate::btr0pcur::*;
use crate::data0data::*;
use crate::db0err::*;
use crate::dict0mem::*;
use crate::lob0purge::*;
use crate::mtr0mtr::*;
use crate::rem0rec::*;
use crate::row0row::*;
use crate::row0undo::*;

/// `row_undo_ins_remove_clust_rec`
fn remove_clust_rec(node: &mut undo_node_t, index: &dict_index_t, tree: bool) -> DbResult<()> {
    let mut mtr = mtr_t::start_for(index.table.is_temporary());
    let mut pcur = std::mem::take(&mut node.pcur);
    let r = (|| {
        if !pcur.restore_position(&mut mtr, index, delete_mode(tree))? {
            return Err(dberr_t::DB_CORRUPTION);
        }
        row_convert_impl_to_expl_if_needed(&mtr, &pcur.btr_cur, index, node)?;
        if !tree {
            return if btr_cur_optimistic_delete(&mut mtr, index, &mut pcur.btr_cur)? {
                Ok(())
            } else {
                Err(dberr_t::DB_FAIL)
            };
        }
        let mut offsets = Offsets::new();
        pcur.btr_cur.get_offsets(&mtr, index, &mut offsets);
        let why = lob_purge_t {
            trx_id: node.trx_id,
            undo_no: node.undo_no,
            rollback: true,
            rec_type: node.rec_type,
        };
        free_externally_stored_fields(&mut mtr, index, &pcur, &offsets, &why)?;
        btr_cur_pessimistic_delete(&mut mtr, false, index, &mut pcur.btr_cur, 0, true).map(|_| ())
    })();
    drop(mtr);
    node.pcur = pcur;
    r
}

/// `row_undo_ins_remove_sec_low`
fn remove_sec(node: &undo_node_t, index: &dict_index_t, entry: &dtuple_t, tree: bool) -> DbResult<()> {
    let mut mtr = mtr_t::start_for(index.table.is_temporary());
    let mut pcur = btr_pcur_t::default();
    if !row_search_index_entry(
        &mut mtr,
        &mut pcur,
        delete_mode(tree) | BTR_RTREE_DELETE_MARK,
        index,
        entry,
    )? {
        return Ok(());
    }
    if !rec_get_deleted_flag(mtr.page(pcur.block()), pcur.rec(), index.table.is_comp()) {
        row_convert_impl_to_expl_if_needed(&mtr, &pcur.btr_cur, index, node)?;
    }
    delete_sec_rec(&mut mtr, index, &mut pcur, tree)
}

/// `row_undo_ins`
pub(crate) fn row_undo_ins(node: &mut undo_node_t, table: &dict_table_t) -> DbResult<()> {
    let mut entry = dtuple_t::default();
    for index in &table.indexes[1..] {
        // A crash may have come before the external values were written, and so before this entry.
        if row_build_index_entry(&mut entry, &node.row, Some(&node.ext), index)? {
            leaf_then_tree(&mut |tree| remove_sec(node, index, &entry, tree))?;
        }
    }
    table.state.changed(-1);
    let clust = table.first_index();
    leaf_then_tree(&mut |tree| remove_clust_rec(node, clust, tree))
}
