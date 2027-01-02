// Copyright (c) 1997, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/row/row0vers.cc.
//! Older versions of rows, made of the undo records.

use std::sync::Arc;

use crate::btr0cur::*;
use crate::btr0pcur::*;
use crate::data0data::*;
use crate::data0type::*;
use crate::db0err::*;
use crate::dict0mem::*;
use crate::mtr0mtr::*;
use crate::rem0cmp::*;
use crate::rem0rec::*;
use crate::row0row::*;
use crate::trx0purge::*;
use crate::trx0rec::*;
use crate::trx0sys::*;
use crate::trx0trx::*;
use crate::univ::*;

/// A record in a buffer of its own, with its origin
pub type version_t = (Vec<u8>, usize);

/// The entry that index `sec` has for a version of a row. `None` if the version is marked deleted, or a value is missing. `vrow` are
/// the virtual columns of the version; they are computed if no undo record had them.
fn entry_of_version(
    p: &[u8],
    rec: usize,
    clust: &dict_index_t,
    offsets: &Offsets,
    sec: &dict_index_t,
    vrow: &mut Option<dtuple_t>,
) -> DbResult<Option<dtuple_t>> {
    if rec_get_deleted_flag(p, rec, offsets.comp()) {
        return Ok(None);
    }
    let (mut row, mut ext, mut entry) = (dtuple_t::default(), row_ext_t::default(), dtuple_t::default());
    row_build(&mut row, p, rec, clust, offsets);
    ext.fill(&clust.table, &row)?;
    if sec.has_virtual() {
        if vrow.is_none() {
            row_compute_v_cols(&mut row, &clust.table)?;
            vrow.insert(dtuple_t::default()).copy_v_fields(&row);
        } else if let Some(v) = vrow {
            row.copy_v_fields(v);
        }
    }
    Ok(row_build_index_entry(&mut entry, &row, Some(&ext), sec)?.then_some(entry))
}

/// `row_vers_impl_x_locked`: whether an active transaction has made this record of a secondary index, or marked it
/// deleted, and so has it locked. Its number then too: the transaction may end at any time.
pub fn row_vers_impl_x_locked(
    p: &[u8],
    rec: usize,
    index: &dict_index_t,
    offsets: &Offsets,
) -> DbResult<Option<(trx_id_t, Arc<trx_shared_t>)>> {
    let clust = index.clust_index();
    let mut mtr = mtr_t::start();
    let mut pcur = btr_pcur_t::default();
    let mut r = dtuple_t::default();
    // `row_get_clust_rec`
    row_build_row_ref(&mut r, p, rec, index, offsets);
    if !row_search_on_row_ref(&mut mtr, &mut pcur, BTR_SEARCH_LEAF, clust, &r)? {
        return Ok(None);
    }
    let (page, clust_rec) = (mtr.page(pcur.block()), pcur.rec());
    let trx_id = rec_get_trx_id(page, clust_rec, clust);
    let Some(trx) = trx_sys().rw_is_active(trx_id) else {
        return Ok(None);
    };
    let mut clust_offsets = Offsets::new();
    rec_get_offsets(page, clust_rec, clust, &mut clust_offsets, ULINT_UNDEFINED);
    // `row_vers_find_matching`: the transaction has changed the record if an earlier version of the row, up to the first
    // that is another's, has the entry and this record is marked deleted, or has it not and this record is not.
    let looking_for_match = rec_get_deleted_flag(p, rec, offsets.comp());
    let mut vrow = None;
    let mut version = trx_undo_prev_version_build(page, clust_rec, clust, &clust_offsets, false, Some(&mut vrow))?;
    loop {
        let mut version_trx_id = 0;
        let mut matches = false;
        let v = match version {
            PrevVersion::Version(v, o) => {
                rec_get_offsets(&v, o, clust, &mut clust_offsets, ULINT_UNDEFINED);
                version_trx_id = row_get_rec_trx_id(&v, o, clust, &clust_offsets);
                if let Some(mut e) = entry_of_version(&v, o, clust, &clust_offsets, index, &mut vrow)? {
                    // `dtuple_set_types_binary`
                    let binary = dtype_t::new(DATA_BINARY, 0, 0);
                    e.fields.iter_mut().for_each(|f| f.typ = binary);
                    e.n_fields_cmp = e.n_fields();
                    matches = cmp_dtuple_rec(&e, p, rec, index, offsets).is_eq();
                }
                Some((v, o))
            }
            _ => None,
        };
        if matches == looking_for_match {
            return Ok(Some((trx_id, trx)));
        }
        let Some((v, o)) = v.filter(|_| version_trx_id == trx_id) else {
            return Ok(None);
        };
        version = trx_undo_prev_version_build(&v, o, clust, &clust_offsets, false, Some(&mut vrow))?;
    }
}

/// `row_vers_must_preserve_del_marked`: whether purge has not come to that transaction yet
pub fn row_vers_must_preserve_del_marked(trx_id: trx_id_t) -> bool {
    !purge_sys().view.read().changes_visible(trx_id)
}

/// `dtuple_coll_eq`
fn dtuple_coll_eq(a: &dtuple_t, b: &dtuple_t) -> bool {
    a.n_fields() == b.n_fields()
        && (0..a.n_fields()).all(|i| {
            let t = &a.fields[i].typ;
            cmp_data(t.mtype, t.prtype, true, a.field(i), b.field(i)).is_eq()
        })
}

/// `row_vers_old_has_index_entry`: whether an earlier version of the row, or with `also_curr` the row itself, that somebody
/// may still see has the entry. `in_purge` comes with `also_curr`.
pub fn row_vers_old_has_index_entry(
    also_curr: bool,
    p: &[u8],
    rec: usize,
    index: &dict_index_t,
    ientry: &dtuple_t,
) -> DbResult<bool> {
    let clust = index.clust_index();
    let mut offsets = Offsets::new();
    rec_get_offsets(p, rec, clust, &mut offsets, ULINT_UNDEFINED);
    let mut vrow = None;
    let has = |p: &[u8], rec, offsets: &Offsets, vrow: &mut Option<dtuple_t>| -> DbResult<bool> {
        let e = entry_of_version(p, rec, clust, offsets, index, vrow)?;
        Ok(e.is_some_and(|e| dtuple_coll_eq(&e, ientry)))
    };
    if also_curr && has(p, rec, &offsets, &mut vrow)? {
        return Ok(true);
    }
    let mut version = trx_undo_prev_version_build(p, rec, clust, &offsets, false, Some(&mut vrow))?;
    while let PrevVersion::Version(v, o) = version {
        rec_get_offsets(&v, o, clust, &mut offsets, ULINT_UNDEFINED);
        if has(&v, o, &offsets, &mut vrow)? {
            return Ok(true);
        }
        version = trx_undo_prev_version_build(&v, o, clust, &offsets, false, Some(&mut vrow))?;
    }
    Ok(false)
}

/// `row_vers_build_for_consistent_read`: the newest version that `sees` accepts by the transaction that made it; `None` if
/// the row was not there. `offsets` are those of the version afterwards.
pub fn row_vers_build_for_consistent_read(
    p: &[u8],
    rec: usize,
    index: &dict_index_t,
    offsets: &mut Offsets,
    sees: impl Fn(trx_id_t) -> bool,
) -> DbResult<Option<version_t>> {
    let mut version = trx_undo_prev_version_build(p, rec, index, offsets, false, None)?;
    loop {
        let (v, o) = match version {
            PrevVersion::Version(v, o) => (v, o),
            PrevVersion::None => return Ok(None),
            PrevVersion::Missing => return Err(dberr_t::DB_MISSING_HISTORY),
        };
        rec_get_offsets(&v, o, index, offsets, ULINT_UNDEFINED);
        if sees(row_get_rec_trx_id(&v, o, index, offsets)) {
            return Ok(Some((v, o)));
        }
        version = trx_undo_prev_version_build(&v, o, index, offsets, false, None)?;
    }
}

/// What a semi-consistent read finds
pub enum SemiConsistent {
    /// The record as it is: its transaction has ended.
    Current,
    Older(version_t),
    None,
}

/// `row_vers_build_for_semi_consistent_read`: the newest version whose transaction has ended
pub fn row_vers_build_for_semi_consistent_read(
    p: &[u8],
    rec: usize,
    index: &dict_index_t,
    offsets: &mut Offsets,
) -> DbResult<SemiConsistent> {
    let rec_trx_id = row_get_rec_trx_id(p, rec, index, offsets);
    if trx_sys().rw_is_active(rec_trx_id).is_none() {
        return Ok(SemiConsistent::Current);
    }
    let mut version = trx_undo_prev_version_build(p, rec, index, offsets, false, None)?;
    let mut newer = None;
    loop {
        let (v, o) = match version {
            PrevVersion::Version(v, o) => (v, o),
            PrevVersion::None => return Ok(SemiConsistent::None),
            // The transaction has ended while we looked, and purge been here.
            PrevVersion::Missing => return Ok(newer.map_or(SemiConsistent::Current, SemiConsistent::Older)),
        };
        rec_get_offsets(&v, o, index, offsets, ULINT_UNDEFINED);
        let id = row_get_rec_trx_id(&v, o, index, offsets);
        if trx_sys().rw_is_active(id).is_none() {
            if id == rec_trx_id {
                // It has ended meanwhile: its last version counts.
                rec_get_offsets(p, rec, index, offsets, ULINT_UNDEFINED);
                return Ok(SemiConsistent::Current);
            }
            return Ok(SemiConsistent::Older((v, o)));
        }
        version = trx_undo_prev_version_build(&v, o, index, offsets, false, None)?;
        newer = Some((v, o));
    }
}
