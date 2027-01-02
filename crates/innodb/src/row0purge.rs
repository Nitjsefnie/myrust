// Copyright (c) 1997, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/row/row0purge.cc.
//! Purging one change: what it left behind for older read views goes.

use crate::btr0btr::*;
use crate::btr0cur::*;
use crate::btr0pcur::*;
use crate::data0data::*;
use crate::db0err::*;
use crate::dict0dict::*;
use crate::dict0mem::*;
use crate::lob0purge::*;
use crate::mtr0mtr::*;
use crate::rem0rec::*;
use crate::row0ins::check_trees_writable;
use crate::row0row::*;
use crate::row0undo::*;
use crate::row0upd::*;
use crate::row0vers::*;
use crate::sync0rw::*;
use crate::sync0types::*;
use crate::trx0rec::*;
use crate::trx0sys::*;
use crate::trx0undo::*;
use crate::univ::*;

/// An undo record to purge
pub struct purge_rec_t {
    pub undo_rec: Vec<u8>,
    pub roll_ptr: roll_ptr_t,
    /// The transaction that wrote it
    pub modifier_trx_id: trx_id_t,
}

/// `purge_node_t`
struct purge_node_t<'a> {
    rec: &'a purge_rec_t,
    pars: undo_pars_t,
    trx_id: trx_id_t,
    row_ref: dtuple_t,
    pcur: btr_pcur_t,
    found_clust: bool,
}

impl purge_node_t<'_> {
    /// `row_purge_reposition_pcur`
    fn reposition(&mut self, mtr: &mut mtr_t, clust: &dict_index_t, mode: u32) -> DbResult<bool> {
        self.found_clust = if self.found_clust {
            self.pcur.restore_position(mtr, clust, mode)?
        } else {
            let found = row_search_on_row_ref(mtr, &mut self.pcur, mode, clust, &self.row_ref)?;
            if found {
                self.pcur.store_position(mtr, clust);
            }
            found
        };
        Ok(self.found_clust)
    }

    /// `row_purge_remove_clust_if_poss_low`: unless the row has come back since
    fn remove_clust(&mut self, clust: &dict_index_t, tree: bool) -> DbResult<()> {
        let mut mtr = mtr_t::start();
        if !self.reposition(&mut mtr, clust, delete_mode(tree))? {
            return Ok(());
        }
        let mut offsets = Offsets::new();
        self.pcur.btr_cur.get_offsets(&mtr, clust, &mut offsets);
        let page = mtr.page(self.pcur.block());
        if row_get_rec_roll_ptr(page, self.pcur.rec(), clust, &offsets) != self.rec.roll_ptr {
            return Ok(());
        }
        if tree {
            let why = lob_purge_t {
                trx_id: self.trx_id,
                undo_no: self.pars.undo_no,
                rollback: false,
                rec_type: self.pars.typ,
            };
            free_externally_stored_fields(&mut mtr, clust, &self.pcur, &offsets, &why)?;
        }
        let r = delete_sec_rec(&mut mtr, clust, &mut self.pcur, tree);
        self.found_clust = r.is_err();
        r
    }

    /// `row_purge_remove_sec_if_poss_leaf`, `row_purge_remove_sec_if_poss_tree`: unless a version that somebody may see has
    /// the entry (`row_purge_poss_sec`)
    fn remove_sec(&mut self, index: &dict_index_t, entry: &dtuple_t, tree: bool) -> DbResult<()> {
        let mut mtr = mtr_t::start();
        let mut pcur = btr_pcur_t::default();
        if !row_search_index_entry(&mut mtr, &mut pcur, delete_mode(tree), index, entry)? {
            return Ok(());
        }
        let needed = {
            let mut mtr = mtr_t::start();
            self.reposition(&mut mtr, index.clust_index(), BTR_SEARCH_LEAF)? && {
                let (page, rec) = (mtr.page(self.pcur.block()), self.pcur.rec());
                row_vers_old_has_index_entry(true, page, rec, index, entry)?
            }
        };
        if needed || !rec_get_deleted_flag(mtr.page(pcur.block()), pcur.rec(), index.table.is_comp()) {
            return Ok(());
        }
        delete_sec_rec(&mut mtr, index, &mut pcur, tree)
    }

    /// The external values that an update replaced: their references are in the undo record.
    fn free_old_values(&self, clust: &dict_index_t, update: &upd_t) -> DbResult<()> {
        let undo_rec = &self.rec.undo_rec;
        for (i, _) in update
            .fields
            .iter()
            .enumerate()
            .filter(|(i, _)| update.vals.fields[*i].ext)
        {
            let v = update.vals.field(i).expect("an external value");
            let r = &v[v.len() - BTR_EXTERN_FIELD_REF_SIZE..];
            let at = undo_rec
                .windows(r.len())
                .position(|w| w == r)
                .ok_or(dberr_t::DB_CORRUPTION)?;
            let p = trx_undo_decode_roll_ptr(self.rec.roll_ptr);
            let mut mtr = mtr_t::start();
            mtr.sx_lock_index(clust);
            btr_root_block_get(&mut mtr, clust, RW_SX_LATCH)?;
            let space = trx_undo_num_to_space_id(p.undo_space_num, false)?;
            let b = mtr.page_get_level(page_id_t::new(space, p.page_no), RW_X_LATCH, SYNC_TRX_UNDO_PAGE)?;
            let why = lob_purge_t {
                trx_id: self.rec.modifier_trx_id,
                undo_no: self.pars.undo_no,
                rollback: false,
                rec_type: self.pars.typ,
            };
            let mut blocks = Vec::new();
            purge_field(&mut mtr, clust, ptr_t::new(b, p.offset + at), &why, &mut blocks)?;
            free_lob_blocks(&mut mtr, clust, blocks)?;
        }
        Ok(())
    }
}

/// `row_purge`
pub fn row_purge(rec: &purge_rec_t) -> DbResult<()> {
    let pars = trx_undo_rec_get_pars(&rec.undo_rec)?;
    let no_order_change = pars.cmpl_info & UPD_NODE_NO_ORD_CHANGE != 0;
    // `row_purge_parse_undo_rec`: what has nothing for purge
    if !pars.updated_extern
        && (pars.typ == TRX_UNDO_UPD_DEL_REC || pars.typ == TRX_UNDO_UPD_EXIST_REC && no_order_change)
    {
        return Ok(());
    }
    let dict = dict_sys();
    let _no_ddl = dict.operation_lock.read();
    let table = match dict.open_on_id(pars.table_id) {
        Err(dberr_t::DB_UNSUPPORTED) => None,
        found => found?,
    };
    let Some(table) = table else { return Ok(()) };
    // Of a table that only MySQL can change what is marked as deleted stays: nobody sees it, and its indexes agree.
    if table.is_temporary() || check_trees_writable(&table).is_err() {
        return Ok(());
    }
    let clust = table.first_index();
    let old = trx_undo_rec_get_update(&rec.undo_rec, &pars, clust)?;
    let mut node = purge_node_t {
        rec,
        pars,
        trx_id: old.trx_id,
        row_ref: old.row_ref,
        pcur: btr_pcur_t::default(),
        found_clust: false,
    };
    let del_mark = pars.typ == TRX_UNDO_DEL_MARK_REC;
    if (del_mark || pars.typ == TRX_UNDO_UPD_EXIST_REC) && !no_order_change {
        let (row, ext) = trx_undo_rec_get_partial_row(&rec.undo_rec, old.pos, clust)?;
        let mut entry = dtuple_t::default();
        for index in &table.indexes[1..] {
            if (del_mark || row_upd_changes_ord_field_binary(index, &old.update, None)?)
                && row_build_index_entry(&mut entry, &row, Some(&ext), index)?
            {
                leaf_then_tree(&mut |tree| node.remove_sec(index, &entry, tree))?;
            }
        }
    }
    if del_mark {
        return leaf_then_tree(&mut |tree| node.remove_clust(clust, tree));
    }
    node.free_old_values(clust, &old.update)
}
