// Copyright (c) 2009, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/dict/dict0stats.cc.
//! Statistics for the optimizer: rows of a table, different keys and pages of its indexes.
//!
//! shortcut: they are kept in memory only and worked out anew after a start, where C++ has them in `mysql.innodb_index_stats`; and a
//! large index is judged by its first leaf pages at even distances rather than by levels of its tree.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::btr0btr::*;
use crate::btr0cur::*;
use crate::btr0pcur::*;
use crate::db0err::*;
use crate::dict0mem::*;
use crate::mtr0mtr::*;
use crate::page0page::*;
use crate::rem0cmp::*;
use crate::rem0rec::*;
use crate::univ::*;

/// `innodb_stats_persistent_sample_pages`
pub static srv_stats_persistent_sample_pages: AtomicU64 = AtomicU64::new(20);

/// Counts, for the leaf page of the cursor, the records that are not marked deleted, and those of them that differ from the
/// one before in the first 1, 2, … fields.
fn count_page(p: &[u8], index: &dict_index_t, prev: &mut Option<(Vec<u8>, usize)>, n_diff: &mut [u64]) {
    let (mut offsets, mut prev_offsets) = (Offsets::new(), Offsets::new());
    let mut rec = page_rec_get_next(p, page_get_infimum_offset(p));
    while !page_rec_is_supremum(rec) {
        if !rec_get_deleted_flag(p, rec, index.table.is_comp()) {
            rec_get_offsets(p, rec, index, &mut offsets, ULINT_UNDEFINED);
            let matched = match prev {
                Some((v, o)) => {
                    rec_get_offsets(v, *o, index, &mut prev_offsets, ULINT_UNDEFINED);
                    cmp_rec_rec_with_match((p, rec, &offsets), (v, *o, &prev_offsets), index, false, false, false).1
                }
                None => 0,
            };
            n_diff.iter_mut().skip(matched).for_each(|n| *n += 1);
            *prev = Some((rec_copy(p, rec, &offsets), offsets.extra_size()));
        }
        rec = page_rec_get_next(p, rec);
    }
}

/// `dict_stats_analyze_index`
fn dict_stats_analyze_index(index: &dict_index_t) -> DbResult<dict_index_stats_t> {
    let (size, leaves) = (btr_get_size(index, false)?, btr_get_size(index, true)?);
    let n_key = index.n_unique_in_tree();
    let mut n_diff = vec![0; n_key];
    let sample = srv_stats_persistent_sample_pages.load(Relaxed) * n_key as u64;
    let every = (leaves as u64 / sample.max(1)).max(1);
    let (mut prev, mut n, mut n_sampled) = (None, 0u64, 0u64);
    let mut mtr = mtr_t::start();
    let mut pcur = btr_pcur_t::default();
    pcur.open_at_side(&mut mtr, true, index, BTR_SEARCH_LEAF)?;
    loop {
        let page = mtr.page(pcur.block());
        if n % every == 0 {
            count_page(page, index, &mut prev, &mut n_diff);
            n_sampled += 1;
        }
        n += 1;
        if btr_page_get_next(page) == FIL_NULL {
            break;
        }
        pcur.move_to_next_page(&mut mtr, index)?;
    }
    n_diff.iter_mut().for_each(|d| *d = *d * n / n_sampled);
    Ok(dict_index_stats_t {
        index_size: size,
        n_leaf_pages: leaves,
        n_diff,
    })
}

/// `dict_stats_update`
pub fn dict_stats_update(table: &dict_table_t) -> DbResult<()> {
    let mut stats = dict_stats_t {
        initialized: true,
        indexes: Vec::new(),
    };
    for i in &table.indexes {
        stats.indexes.push(if i.is_spatial() {
            dict_index_stats_t::default()
        } else {
            dict_stats_analyze_index(i)?
        });
    }
    let rows = stats.indexes[0].n_diff.last().copied().unwrap_or(0);
    table.state.n_rows.store(rows as i64, Relaxed);
    table.state.n_modified.store(0, Relaxed);
    *table.state.stats.write() = stats;
    Ok(())
}

/// `row_update_statistics_if_needed`: anew once more than a tenth of the rows has changed
pub fn dict_stats_update_if_needed(table: &dict_table_t) -> DbResult<()> {
    let s = &table.state;
    if s.stats.read().initialized && s.n_modified.load(Relaxed) <= s.n_rows() / 10 {
        return Ok(());
    }
    dict_stats_update(table)
}
