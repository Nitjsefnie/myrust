// Copyright (c) 1997, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/row/row0umod.cc.
//! Undoing an update or a delete.

use crate::btr0cur::*;
use crate::btr0pcur::*;
use crate::data0data::*;
use crate::db0err::*;
use crate::dict0mem::*;
use crate::gis0rtree::*;
use crate::gis0sea::*;
use crate::lob0impl::*;
use crate::lob0purge::*;
use crate::mtr0mtr::*;
use crate::page0page::*;
use crate::rem0rec::*;
use crate::row0row::*;
use crate::row0undo::*;
use crate::row0upd::*;
use crate::row0vers::*;
use crate::trx0rec::*;
use crate::trx0undo::*;

/// `row_undo_mod_clust_low`: the record gets its old values.
fn clust_low(node: &mut undo_node_t, index: &dict_index_t, tree: bool) -> DbResult<()> {
    let mut mtr = mtr_t::start_for(index.table.is_temporary());
    let mut pcur = std::mem::take(&mut node.pcur);
    let mut offsets = Offsets::new();
    let r = (|| {
        let mode = if tree { BTR_MODIFY_TREE } else { BTR_MODIFY_LEAF };
        if !pcur.restore_position(&mut mtr, index, mode)? {
            return Err(dberr_t::DB_CORRUPTION);
        }
        row_convert_impl_to_expl_if_needed(&mtr, &pcur.btr_cur, index, node)?;
        let (cmpl_info, trx_id, undo_no) = (node.cmpl_info, node.trx_id, node.undo_no);
        let update = &mut node.update;
        if !tree {
            let c = &mut pcur.btr_cur;
            let r = btr_cur_optimistic_update(
                &mut mtr,
                ROLLBACK_FLAGS,
                index,
                c,
                &mut offsets,
                update,
                cmpl_info,
                None,
                trx_id,
            );
            return match r {
                Err(dberr_t::DB_OVERFLOW | dberr_t::DB_UNDERFLOW | dberr_t::DB_ZIP_OVERFLOW) => Err(dberr_t::DB_FAIL),
                r => r,
            };
        }
        let big_rec = btr_cur_pessimistic_update(
            &mut mtr,
            ROLLBACK_FLAGS,
            index,
            &mut pcur,
            &mut offsets,
            update,
            cmpl_info,
            None,
            trx_id,
            undo_no,
        )?;
        if let Some(b) = big_rec {
            let undo = (trx_id, undo_no.wrapping_sub(1));
            btr_store_big_rec_extern_fields(&mut mtr, index, &mut pcur, &mut offsets, &b, undo)?;
        }
        Ok(())
    })();
    drop(mtr);
    node.pcur = pcur;
    r
}

/// `row_undo_mod_remove_clust_low`: a record that was marked deleted and is so again goes if purge has been at that delete:
/// it left the record alone, because it had come back.
fn remove_clust_low(node: &mut undo_node_t, index: &dict_index_t, tree: bool) -> DbResult<()> {
    let mut mtr = mtr_t::start_for(index.table.is_temporary());
    if !node.pcur.restore_position(&mut mtr, index, delete_mode(tree))?
        || row_vers_must_preserve_del_marked(node.new_trx_id)
    {
        return Ok(());
    }
    let mut offsets = Offsets::new();
    node.pcur.btr_cur.get_offsets(&mtr, index, &mut offsets);
    let page = mtr.page(node.pcur.block());
    if row_get_rec_trx_id(page, node.pcur.rec(), index, &offsets) != node.new_trx_id {
        return Ok(());
    }
    if tree {
        let why = lob_purge_t {
            trx_id: node.trx_id,
            undo_no: node.undo_no,
            rollback: false,
            rec_type: node.rec_type,
        };
        free_externally_stored_fields(&mut mtr, index, &node.pcur, &offsets, &why)?;
    }
    delete_sec_rec(&mut mtr, index, &mut node.pcur, tree)
}

/// `row_undo_mod_del_mark_or_remove_sec_low`: the entry that the change brought: marked deleted if an older version of the
/// row has it, otherwise it goes.
fn del_mark_or_remove_sec(node: &mut undo_node_t, index: &dict_index_t, entry: &dtuple_t, tree: bool) -> DbResult<()> {
    let mut mtr = mtr_t::start_for(index.table.is_temporary());
    let mut pcur = btr_pcur_t::default();
    if !row_search_index_entry(
        &mut mtr,
        &mut pcur,
        delete_mode(tree) | BTR_RTREE_DELETE_MARK,
        index,
        entry,
    )? {
        // It was not made before a crash.
        return Ok(());
    }
    if !rec_get_deleted_flag(mtr.page(pcur.block()), pcur.rec(), index.table.is_comp()) {
        row_convert_impl_to_expl_if_needed(&mtr, &pcur.btr_cur, index, node)?;
    }
    let old_has = {
        let mut mtr_vers = mtr_t::start();
        if !node
            .pcur
            .restore_position(&mut mtr_vers, index.clust_index(), BTR_SEARCH_LEAF)?
        {
            return Err(dberr_t::DB_CORRUPTION);
        }
        let (page, rec) = (mtr_vers.page(node.pcur.block()), node.pcur.rec());
        row_vers_old_has_index_entry(false, page, rec, index, entry)?
    };
    if old_has {
        return btr_cur_del_mark_set_sec_rec(&mut mtr, BTR_NO_LOCKING_FLAG, index, &pcur.btr_cur, true, None);
    }
    delete_sec_rec(&mut mtr, index, &mut pcur, tree)
}

/// `row_undo_mod_del_unmark_sec_and_undo_update`: the entry that comes back is not marked deleted, and byte for byte what
/// it was: equal ones may be written differently.
fn del_unmark_sec(node: &undo_node_t, index: &dict_index_t, entry: &mut dtuple_t, tree: bool) -> DbResult<()> {
    let flags = BTR_KEEP_SYS_FLAG | BTR_NO_LOCKING_FLAG;
    let mut mtr = mtr_t::start_for(index.table.is_temporary());
    let mut pcur = btr_pcur_t::default();
    let mut offsets = Offsets::new();
    let mode = if tree { BTR_MODIFY_TREE } else { BTR_MODIFY_LEAF };
    // Of an R-tree the entry with the mark is taken only if there is none without: it may belong to another version of the row.
    if !row_search_index_entry(&mut mtr, &mut pcur, mode | BTR_RTREE_DELETE_MARK, index, entry)?
        && (!index.is_spatial() || !row_search_index_entry(&mut mtr, &mut pcur, mode, index, entry)?)
    {
        let c = &mut pcur.btr_cur;
        let grows = index.is_spatial() && rtr_cur_search_insert(&mut mtr, index, entry, tree, c)?;
        if (c.up_match >= index.n_uniq || c.low_match >= index.n_uniq) && !entry.contains_null(index.n_uniq) {
            return Err(dberr_t::DB_DUPLICATE_KEY);
        }
        let r = btr_cur_optimistic_insert(&mut mtr, flags, index, c, &mut offsets, entry, None);
        if tree && matches!(r, Err(dberr_t::DB_FAIL)) {
            btr_cur_pessimistic_insert(&mut mtr, flags, index, c, &mut offsets, entry, None)?;
        } else {
            r?;
        }
        let (page, log) = mtr.page_mut(c.block);
        page_update_max_trx_id(page, node.trx_id, log);
        if grows {
            rtr_ins_enlarge_mbr(&mut mtr, index, c.block, &rtr_get_mbr_from_tuple(entry))?;
        }
        return Ok(());
    }
    btr_cur_del_mark_set_sec_rec(&mut mtr, BTR_NO_LOCKING_FLAG, index, &pcur.btr_cur, false, None)?;
    pcur.btr_cur.get_offsets(&mtr, index, &mut offsets);
    let page = mtr.page(pcur.block());
    let mut update = row_upd_build_sec_rec_difference_binary(page, pcur.rec(), index, &offsets, entry);
    if update.is_empty() {
        return Ok(());
    }
    let (trx_id, undo_no) = (node.trx_id, node.undo_no);
    if tree {
        let u = &mut update;
        btr_cur_pessimistic_update(
            &mut mtr,
            flags,
            index,
            &mut pcur,
            &mut offsets,
            u,
            0,
            None,
            trx_id,
            undo_no,
        )?;
        return Ok(());
    }
    let c = &mut pcur.btr_cur;
    match btr_cur_optimistic_update(&mut mtr, flags, index, c, &mut offsets, &mut update, 0, None, trx_id) {
        Err(dberr_t::DB_OVERFLOW | dberr_t::DB_UNDERFLOW | dberr_t::DB_ZIP_OVERFLOW) => Err(dberr_t::DB_FAIL),
        r => r,
    }
}

/// `row_undo_mod`
pub(crate) fn row_undo_mod(node: &mut undo_node_t, table: &dict_table_t) -> DbResult<()> {
    let mut entry = dtuple_t::default();
    let clust = table.first_index();
    let undo_sec = node.rec_type != TRX_UNDO_UPD_EXIST_REC || node.cmpl_info & UPD_NODE_NO_ORD_CHANGE == 0;
    for index in table.indexes[1..].iter().filter(|_| undo_sec) {
        if node.rec_type != TRX_UNDO_DEL_MARK_REC {
            let row = Some((&node.row, Some(&node.ext)));
            if node.rec_type == TRX_UNDO_UPD_EXIST_REC && !row_upd_changes_ord_field_binary(index, &node.update, row)? {
                continue;
            }
            // After a crash the external values may never have been written.
            if row_build_index_entry(&mut entry, &node.row, Some(&node.ext), index)? {
                leaf_then_tree(&mut |tree| del_mark_or_remove_sec(node, index, &entry, tree))?;
            }
        }
        if node.rec_type != TRX_UNDO_UPD_DEL_REC {
            let (row, ext) = if node.rec_type == TRX_UNDO_DEL_MARK_REC {
                (&node.row, &node.ext)
            } else {
                (&node.undo_row, &node.undo_ext)
            };
            if !row_build_index_entry(&mut entry, row, Some(ext), index)? {
                return Err(dberr_t::DB_CORRUPTION);
            }
            leaf_then_tree(&mut |tree| del_unmark_sec(node, index, &mut entry, tree))?;
        }
    }
    leaf_then_tree(&mut |tree| clust_low(node, clust, tree))?;
    match node.rec_type {
        TRX_UNDO_DEL_MARK_REC => table.state.changed(1),
        TRX_UNDO_UPD_DEL_REC => table.state.changed(-1),
        _ => (),
    }
    if node.rec_type == TRX_UNDO_UPD_DEL_REC {
        leaf_then_tree(&mut |tree| remove_clust_low(node, clust, tree))?;
    }
    Ok(())
}
