// Copyright (c) 2009, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/dict/dict0stats.cc, storage/innobase/dict/dict0stats_bg.cc.
//! Statistics for the optimizer: rows of a table, different keys and pages of its indexes; and where they are kept,
//! `mysql.innodb_table_stats` and `mysql.innodb_index_stats`.
//!
//! Who opens a table after a tenth of its rows has changed works them out at once, where C++ leaves that to a thread; the thread here
//! only writes them down.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::{Condvar, Mutex};

use crate::btr0btr::*;
use crate::btr0cur::*;
use crate::data0data::BTR_EXTERN_FIELD_REF_SIZE;
use crate::db0err::*;
use crate::dict0dict::*;
use crate::dict0mem::*;
use crate::fil0fil::PageSource;
use crate::mtr0mtr::*;
use crate::page0page::*;
use crate::rem0cmp::*;
use crate::rem0rec::*;
use crate::row0sys::*;
use crate::srv0srv::*;
use crate::trx0trx::*;
use crate::univ::*;

/// `innodb_stats_persistent_sample_pages`
pub static srv_stats_persistent_sample_pages: AtomicU64 = AtomicU64::new(20);
/// `innodb_stats_transient_sample_pages`
pub static srv_stats_transient_sample_pages: AtomicU64 = AtomicU64::new(8);

/// `innodb_stats_persistent`, `innodb_stats_auto_recalc`
pub static srv_stats_persistent: AtomicBool = AtomicBool::new(true);
pub static srv_stats_include_delete_marked: AtomicBool = AtomicBool::new(false);
pub static srv_stats_auto_recalc: AtomicBool = AtomicBool::new(true);

const TABLE_STATS_ID: table_id_t = 3;
const INDEX_STATS_ID: table_id_t = 4;

/// The record before the current one, in a buffer of its own
type Before = Option<(Vec<u8>, usize)>;

fn n_matching(p: &[u8], rec: usize, offsets: &Offsets, before: &Before, index: &dict_index_t) -> usize {
    let Some((v, o)) = before else { return 0 };
    let mut old = Offsets::new();
    rec_get_offsets(v, *o, index, &mut old, ULINT_UNDEFINED);
    cmp_rec_rec_with_match((p, rec, offsets), (v, *o, &old), index, false, false, false).1
}

fn page_id(index: &dict_index_t, page_no: page_no_t) -> page_id_t {
    page_id_t::new(index.space, page_no)
}

/// The leftmost page of a level
fn leftmost_page(index: &dict_index_t, level: usize) -> DbResult<page_no_t> {
    let pool = crate::buf0buf::buf_pool();
    let mut page_no = index.page;
    loop {
        let child = pool.with_page(page_id(index, page_no), |p| {
            if page_get_level(p) <= level {
                return None;
            }
            let rec = page_rec_get_next(p, page_get_infimum_offset(p));
            let mut offsets = Offsets::new();
            rec_get_offsets(p, rec, index, &mut offsets, ULINT_UNDEFINED);
            Some(btr_node_ptr_get_child_page_no(p, rec, &offsets))
        })?;
        match child {
            Some(c) => page_no = c,
            None => return Ok(page_no),
        }
    }
}

/// What one level of the tree has
#[derive(Default)]
struct Level {
    total_recs: u64,
    total_pages: u64,
    n_diff: Vec<u64>,
    /// For each number of columns, the last record of each group of equal ones
    boundaries: Vec<Vec<u64>>,
    /// Of a level above the leaves: the page below each record
    children: Vec<page_no_t>,
}

/// `dict_stats_analyze_index_level`
fn analyze_level(index: &dict_index_t, level: usize, n_uniq: usize) -> DbResult<Level> {
    let includes_deleted = srv_stats_include_delete_marked.load(Relaxed);
    let pool = crate::buf0buf::buf_pool();
    let comp = index.table.is_comp();
    let mut l = Level {
        n_diff: vec![0; n_uniq],
        boundaries: vec![Vec::new(); n_uniq],
        ..Default::default()
    };
    let mut before: Before = None;
    let mut offsets = Offsets::new();
    let mut page_no = leftmost_page(index, level)?;
    while page_no != FIL_NULL {
        page_no = pool.with_page(page_id(index, page_no), |p| {
            l.total_pages += 1;
            let mut rec = page_rec_get_next(p, page_get_infimum_offset(p));
            while !page_rec_is_supremum(rec) {
                if level > 0 || includes_deleted || !rec_get_deleted_flag(p, rec, comp) {
                    rec_get_offsets(p, rec, index, &mut offsets, ULINT_UNDEFINED);
                    l.total_recs += 1;
                    let matched = n_matching(p, rec, &offsets, &before, index);
                    for i in matched.min(n_uniq)..n_uniq {
                        if level > 0 && before.is_some() {
                            l.boundaries[i].push(l.total_recs - 2);
                        }
                        l.n_diff[i] += 1;
                    }
                    if level > 0 {
                        l.children.push(btr_node_ptr_get_child_page_no(p, rec, &offsets));
                    }
                    before = Some((rec_copy(p, rec, &offsets), offsets.extra_size()));
                }
                rec = page_rec_get_next(p, rec);
            }
            btr_page_get_next(p)
        })?;
    }
    if level > 0 && l.total_recs > 0 {
        l.boundaries.iter_mut().for_each(|b| b.push(l.total_recs - 1));
    }
    Ok(l)
}

/// `dict_stats_scan_page`: how many different keys the page has, its last record that was looked at, and the pages of external values.
/// With `quits` the second key ends it.
fn scan_page(p: &[u8], index: &dict_index_t, n_prefix: usize, quits: bool) -> (u64, usize, u64) {
    let includes_deleted = srv_stats_include_delete_marked.load(Relaxed);
    let comp = index.table.is_comp();
    let (mut offsets, mut before): (Offsets, Before) = (Offsets::new(), None);
    let (mut n_diff, mut last, mut external) = (0, 0, 0);
    let mut rec = page_rec_get_next(p, page_get_infimum_offset(p));
    while !page_rec_is_supremum(rec) {
        if quits || includes_deleted || !rec_get_deleted_flag(p, rec, comp) {
            rec_get_offsets(p, rec, index, &mut offsets, ULINT_UNDEFINED);
            if before.is_none() || n_matching(p, rec, &offsets, &before, index) < n_prefix {
                n_diff += 1;
                if quits && n_diff == 2 {
                    return (n_diff, last, external);
                }
            }
            for i in (0..offsets.n_fields()).filter(|&i| !quits && offsets.nth_extern(index, i)) {
                // `btr_rec_get_externally_stored_len`
                let v = rec_get_nth_field(p, rec, &offsets, index, i).unwrap_or_default();
                let r = crate::lob0lob::ref_t::parse(&v[v.len() - BTR_EXTERN_FIELD_REF_SIZE..]);
                external += (r.length as u64).div_ceil(srv_page_size() as u64);
            }
            last = rec;
            before = Some((rec_copy(p, rec, &offsets), offsets.extra_size()));
        }
        rec = page_rec_get_next(p, rec);
    }
    (n_diff, last, external)
}

/// `dict_stats_analyze_index_below_cur`: different keys on a leaf page below, and the external pages of its records
fn analyze_below(index: &dict_index_t, mut page_no: page_no_t, n_prefix: usize) -> DbResult<(u64, u64)> {
    let pool = crate::buf0buf::buf_pool();
    loop {
        let found = pool.with_page(page_id(index, page_no), |p| {
            if page_get_level(p) == 0 {
                let (n_diff, _, external) = scan_page(p, index, n_prefix, false);
                return Err((n_diff, external));
            }
            let (n_diff, rec, _) = scan_page(p, index, n_prefix, true);
            if n_diff < 2 {
                // All leaves below have one key.
                return Err((n_diff, 0));
            }
            let mut offsets = Offsets::new();
            rec_get_offsets(p, rec, index, &mut offsets, ULINT_UNDEFINED);
            Ok(btr_node_ptr_get_child_page_no(p, rec, &offsets))
        })?;
        match found {
            Ok(child) => page_no = child,
            Err(done) => return Ok(done),
        }
    }
}

/// `ut::random_from_interval`
fn random_from_interval(low: u64, high: u64) -> u64 {
    static SEED: AtomicU64 = AtomicU64::new(0x2545_F491_4F6C_DD1D);
    let x = SEED.fetch_add(0x9E37_79B9_7F4A_7C15, Relaxed);
    let x = (x ^ x >> 30).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    low + (x ^ x >> 27) % (high - low + 1)
}

/// `dict_stats_analyze_index`, `dict_stats_analyze_index_low`: small trees are read whole; of others the level is looked for that has ten
/// times as many different keys as leaves are to be read, and below its groups of equal keys a leaf of each part is read.
fn analyze_index(index: &dict_index_t, n_sample_pages: u64) -> DbResult<dict_index_stats_t> {
    let n_uniq = index.n_uniq;
    let index_size = btr_get_size(index, false)?;
    let n_leaf_pages = btr_get_size(index, true)?.max(1);
    let mut stats = dict_index_stats_t {
        index_size,
        n_leaf_pages,
        n_diff: vec![0; n_uniq],
        n_sample_sizes: vec![1; n_uniq],
    };
    let root = crate::buf0buf::buf_pool().with_page(page_id(index, index.page), page_get_level)?;
    if root == 0 || n_sample_pages * n_uniq as u64 > u64::from(n_leaf_pages).min(1_000_000) {
        let l = analyze_level(index, 0, n_uniq)?;
        stats.n_diff = l.n_diff;
        stats.n_sample_sizes = vec![l.total_pages.max(1); n_uniq];
        return Ok(stats);
    }
    // The tree above its leaves stays as it is meanwhile.
    let mut mtr = mtr_t::start();
    mtr.s_lock_index(index);
    let required = n_sample_pages * 10;
    let mut level = root;
    let mut l = analyze_level(index, level, n_uniq)?;
    for n_prefix in (1..=n_uniq).rev() {
        while level > 1 && l.n_diff[n_prefix - 1] < required && l.total_recs <= n_sample_pages {
            level -= 1;
            l = analyze_level(index, level, n_uniq)?;
        }
        let n_diff = l.n_diff[n_prefix - 1];
        let n_pick = n_sample_pages.min(n_diff);
        let (mut sum, mut external) = (0, 0);
        for i in 0..n_pick {
            let (left, right) = (n_diff * i / n_pick, n_diff * (i + 1) / n_pick - 1);
            let at = l.boundaries[n_prefix - 1][random_from_interval(left, right) as usize];
            let (n, e) = analyze_below(index, l.children[at as usize], n_prefix)?;
            // The last key of a page goes on in the next one.
            sum += n.saturating_sub(1);
            external += e;
        }
        // `dict_stats_index_set_n_diff`
        let leaves = if level == 1 {
            l.total_recs
        } else {
            u64::from(n_leaf_pages) * n_pick / (n_pick + external)
        };
        stats.n_diff[n_prefix - 1] = leaves * n_diff / l.total_recs * sum / n_pick;
        stats.n_sample_sizes[n_prefix - 1] = n_pick;
    }
    Ok(stats)
}

/// `dict_stats_is_persistent_enabled`
pub(crate) fn is_persistent_enabled(table: &dict_table_t) -> bool {
    !table.is_temporary() && table.stats_persistent.unwrap_or(srv_stats_persistent.load(Relaxed))
}

/// Whether there is, as well, a table that keeps them
fn is_persistent(table: &dict_table_t) -> bool {
    is_persistent_enabled(table) && dict_sys().get(TABLE_STATS_ID).is_some()
}

/// `dict_stats_auto_recalc_is_enabled`
fn is_auto_recalc(table: &dict_table_t) -> bool {
    table.stats_auto_recalc.unwrap_or(srv_stats_auto_recalc.load(Relaxed))
}

fn is_old(table: &dict_table_t) -> bool {
    table.state.n_modified.load(Relaxed) > table.state.n_rows() / 10
}

/// `dict_stats_update_persistent`, `dict_stats_update_transient`
fn recalc(table: &dict_table_t) -> DbResult<()> {
    if srv_force_recovery() >= SRV_FORCE_NO_IBUF_MERGE {
        // A damaged index could end the server.
        set_empty_stats(table);
        return Ok(());
    }
    let n_sample_pages = match table.stats_sample_pages {
        0 if is_persistent(table) => srv_stats_persistent_sample_pages.load(Relaxed),
        0 => srv_stats_transient_sample_pages.load(Relaxed),
        n => n.into(),
    };
    let n_modified = table.state.n_modified.load(Relaxed);
    let mut indexes = Vec::new();
    for i in &table.indexes {
        let level = srv_force_recovery();
        indexes.push(if i.is_spatial() {
            dict_index_stats_t::default()
        } else if level >= SRV_FORCE_NO_TRX_UNDO && !i.is_clustered() {
            empty_index_stats(i)
        } else {
            analyze_index(i, n_sample_pages)?
        });
    }
    if table.state.keeps_rows.swap(false, Relaxed) && !is_persistent_enabled(table) {
        set_stats(table, table.state.n_rows(), indexes);
        return Ok(());
    }
    let rows = indexes[0].n_diff.last().copied().unwrap_or(0);
    set_stats(table, rows, indexes);
    // What changes meanwhile counts for the next time.
    table.state.n_modified.fetch_sub(n_modified, Relaxed);
    Ok(())
}

fn set_stats(table: &dict_table_t, rows: u64, indexes: Vec<dict_index_stats_t>) {
    table.state.n_rows.store(rows as i64, Relaxed);
    *table.state.stats.write() = dict_stats_t {
        initialized: true,
        indexes,
    };
}

/// `dict_stats_empty_index`
fn empty_index_stats(i: &dict_index_t) -> dict_index_stats_t {
    dict_index_stats_t {
        index_size: 1,
        n_leaf_pages: 1,
        n_diff: vec![0; i.n_uniq],
        n_sample_sizes: vec![1; i.n_uniq],
    }
}

fn set_empty_stats(table: &dict_table_t) {
    set_stats(table, 0, table.indexes.iter().map(|i| empty_index_stats(i)).collect());
}

/// `dict_stats_update(DICT_STATS_RECALC_PERSISTENT)`, for ANALYZE TABLE
pub fn dict_stats_update(table: &Arc<dict_table_t>) -> DbResult<()> {
    recalc(table)?;
    if is_persistent(table) {
        dict_stats_save(table)
    } else {
        Ok(())
    }
}

/// `dict_stats_update(DICT_STATS_EMPTY_TABLE)`: of a table that was made just now
pub fn dict_stats_empty_table(table: &dict_table_t) -> DbResult<()> {
    set_empty_stats(table);
    if is_persistent(table) {
        dict_stats_save(table)
    } else {
        Ok(())
    }
}

/// `row_update_statistics_if_needed`, after a change of `n` rows. Persistent statistics are made by the thread, or by who asks before.
pub fn row_update_statistics_if_needed(table: &dict_table_t, n: i64) {
    let s = &table.state;
    s.changed(n);
    if is_persistent_enabled(table) {
        let is_wanted = is_old(table) && !s.stats_unsaved.load(Relaxed) && is_auto_recalc(table);
        if is_wanted && s.stats.read().initialized && !s.stats_unsaved.swap(true, Relaxed) {
            dict_stats_recalc_pool_add(table.id);
        }
        return;
    }
    if s.n_modified.load(Relaxed) > 17 + s.n_rows() / 16 && s.stats.read().initialized {
        // As in C++, a failure leaves the old ones.
        let _ = recalc(table);
    }
}

/// What an in-place rebuild leaves of a table without persistent statistics: they are made anew when it is opened.
pub fn dict_stats_forget_copied_rows(table: &dict_table_t) {
    if !is_persistent_enabled(table) {
        *table.state.stats.write() = dict_stats_t::default();
        table.state.n_modified.store(0, Relaxed);
    }
}

/// `dict_stats_init`
pub fn dict_stats_init(table: &Arc<dict_table_t>) -> DbResult<()> {
    let initialized = table.state.stats.read().initialized;
    if initialized {
        Ok(())
    } else {
        dict_stats_update_if_needed(table)
    }
}

/// `dict_stats_init`, and for persistent statistics `row_update_statistics_if_needed`: anew once more than a tenth of the rows has changed
pub fn dict_stats_update_if_needed(table: &Arc<dict_table_t>) -> DbResult<()> {
    let s = &table.state;
    let initialized = s.stats.read().initialized;
    let persistent = is_persistent(table);
    let is_old = persistent && is_old(table) && is_auto_recalc(table);
    if initialized && !is_old {
        return Ok(());
    }
    if !initialized && persistent && dict_stats_fetch_from_ps(table)? {
        return Ok(());
    }
    recalc(table)?;
    if persistent && is_auto_recalc(table) {
        s.stats_unsaved.store(true, Relaxed);
        dict_stats_recalc_pool_add(table.id);
    }
    Ok(())
}

/// `dict_fs2utf8`: the names of the schema and the table, of which a partition has its own
fn names(table: &dict_table_def) -> (&str, &str) {
    table.name.split_once('/').unwrap_or(("", &table.name))
}

fn in_own_trx(f: impl FnOnce(&mut trx_t) -> DbResult<()>) -> DbResult<()> {
    let mut trx = trx_t::new();
    let done = f(&mut trx);
    if done.is_err() {
        trx.rollback()?;
        return done;
    }
    trx.commit_low()
}

/// `dict_stats_save`
fn dict_stats_save(table: &dict_table_t) -> DbResult<()> {
    if high_level_read_only() {
        return Ok(());
    }
    let (Some(tables), Some(indexes)) = (dict_sys().get(TABLE_STATS_ID), dict_sys().get(INDEX_STATS_ID)) else {
        return Ok(());
    };
    table.state.stats_unsaved.store(false, Relaxed);
    let stats = table.state.stats.read().clone();
    if stats.indexes.len() != table.indexes.len() {
        return Ok(());
    }
    let (db, name) = names(table);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as u32);
    let now = now.to_be_bytes();
    let eight = |v: u64| v.to_be_bytes();
    let sizes: Vec<u64> = stats.indexes.iter().map(|i| i.index_size.into()).collect();
    in_own_trx(|trx| {
        let key = [db.as_bytes(), name.as_bytes()];
        sys_delete(&tables, &key, trx)?;
        let (rows, first, others) = (table.state.n_rows(), sizes[0], sizes[1..].iter().sum());
        let (rows, first, others) = (eight(rows), eight(first), eight(others));
        let row: [&[u8]; 6] = [key[0], key[1], &now, &rows, &first, &others];
        sys_insert(&tables, &row.map(Some), trx)?;
        sys_delete(&indexes, &key, trx)?;
        let mut all: Vec<_> = table
            .indexes
            .iter()
            .zip(&stats.indexes)
            .filter(|(i, _)| !i.is_spatial())
            .collect();
        all.sort_by(|a, b| a.0.name.cmp(&b.0.name));
        for (index, s) in all {
            let mut save = |stat: &str, value: u64, sample: Option<u64>, text: &str| {
                let (value, sample) = (eight(value), sample.map(eight));
                let row = [
                    Some(key[0]),
                    Some(key[1]),
                    Some(index.name.as_bytes()),
                    Some(&now[..]),
                    Some(stat.as_bytes()),
                    Some(&value[..]),
                    sample.as_ref().map(|s| &s[..]),
                    Some(text.as_bytes()),
                ];
                sys_insert(&indexes, &row, trx)
            };
            let columns: Vec<&str> = index.fields.iter().map(|f| &*f.col.name).collect();
            for (i, (n, sample)) in s.n_diff.iter().zip(&s.n_sample_sizes).enumerate() {
                save(
                    &format!("n_diff_pfx{:02}", i + 1),
                    *n,
                    Some(*sample),
                    &columns[..=i].join(","),
                )?;
            }
            let leaves = u64::from(s.n_leaf_pages);
            save("n_leaf_pages", leaves, None, "Number of leaf pages in the index")?;
            save("size", s.index_size.into(), None, "Number of pages in the index")?;
        }
        Ok(())
    })
}

/// `dict_stats_fetch_from_ps`. False: there are none.
fn dict_stats_fetch_from_ps(table: &dict_table_t) -> DbResult<bool> {
    let (Some(tables), Some(indexes)) = (dict_sys().get(TABLE_STATS_ID), dict_sys().get(INDEX_STATS_ID)) else {
        return Ok(false);
    };
    let (db, name) = names(table);
    let key = [db.as_bytes(), name.as_bytes()];
    let number = |v: &Option<Vec<u8>>| {
        let v = v.as_ref().and_then(|v| v[..].try_into().ok());
        v.map(u64::from_be_bytes)
    };
    let mut rows = None;
    sys_select(&tables, &key, |row| rows = number(&row[3]))?;
    let Some(rows) = rows else { return Ok(false) };
    let empty = |i: &Arc<dict_index_t>| dict_index_stats_t {
        n_diff: vec![0; i.n_uniq],
        n_sample_sizes: vec![0; i.n_uniq],
        ..Default::default()
    };
    let mut found: Vec<dict_index_stats_t> = table.indexes.iter().map(empty).collect();
    let mut any = false;
    sys_select(&indexes, &key, |row| {
        let text = |n: usize| row[n].as_deref().unwrap_or_default();
        let Some(i) = table.indexes.iter().position(|i| i.name.as_bytes() == text(2)) else {
            return;
        };
        let (stat, value) = (
            String::from_utf8_lossy(text(4)).to_lowercase(),
            number(&row[5]).unwrap_or(0),
        );
        let s = &mut found[i];
        match &*stat {
            "size" => s.index_size = value as page_no_t,
            "n_leaf_pages" => s.n_leaf_pages = value as page_no_t,
            stat => {
                let n = stat.strip_prefix("n_diff_pfx").and_then(|n| n.parse::<usize>().ok());
                let Some(n) = n.filter(|n| (1..=s.n_diff.len()).contains(n)) else {
                    return;
                };
                s.n_diff[n - 1] = value;
                s.n_sample_sizes[n - 1] = number(&row[6]).unwrap_or(0);
            }
        }
        any = true;
    })?;
    if any {
        set_stats(table, rows, found);
    }
    Ok(any)
}

/// What MySQL leaves to its thread: who opens the table after DDL reads no statistics that are out of date.
pub fn dict_stats_update_before_ddl(table: &Arc<dict_table_t>) -> DbResult<()> {
    let s = &table.state;
    if is_old(table) && is_persistent(table) && is_auto_recalc(table) {
        dict_stats_update(table)
    } else if s.stats_unsaved.load(Relaxed) {
        dict_stats_save(table)
    } else {
        Ok(())
    }
}

/// `dict_stats_drop_table`, `dict_stats_rename_table`: with `to` the rows get the new name.
pub fn dict_stats_rename_table(from: &str, to: Option<&str>) -> DbResult<()> {
    let (db, name) = from.split_once('/').unwrap_or(("", from));
    let key = [db.as_bytes(), name.as_bytes()];
    for id in [TABLE_STATS_ID, INDEX_STATS_ID] {
        let Some(table) = dict_sys().get(id) else { continue };
        let mut rows = Vec::new();
        sys_select(&table, &key, |row| rows.push(row.to_vec()))?;
        if rows.is_empty() {
            continue;
        }
        in_own_trx(|trx| {
            sys_delete(&table, &key, trx)?;
            let Some((db, name)) = to.and_then(|t| t.split_once('/')) else {
                return Ok(());
            };
            sys_delete(&table, &[db.as_bytes(), name.as_bytes()], trx)?;
            rows.iter_mut().try_for_each(|row| {
                (row[0], row[1]) = (Some(db.into()), Some(name.into()));
                let row: Vec<_> = row.iter().map(|v| v.as_deref()).collect();
                sys_insert(&table, &row, trx)
            })
        })?;
    }
    Ok(())
}

/// `recalc_pool`: tables whose statistics are to be made or written, and whether the thread is to end
#[derive(Default)]
struct Pool {
    tables: HashSet<table_id_t>,
    stop: bool,
}

static POOL: LazyLock<(Mutex<Pool>, Condvar)> = LazyLock::new(Default::default);

fn dict_stats_recalc_pool_add(id: table_id_t) {
    POOL.0.lock().tables.insert(id);
}

const MIN_RECALC_INTERVAL: Duration = Duration::from_secs(10);

/// `dict_stats_process_entry_from_recalc_pool` for all tables. `last`: when statistics were made here.
fn process_pool(last: &mut HashMap<table_id_t, Instant>, stop: bool) {
    last.retain(|_, t| t.elapsed() < MIN_RECALC_INTERVAL);
    let tables = std::mem::take(&mut POOL.0.lock().tables);
    for table in tables.into_iter().filter_map(|id| dict_sys().get(id)) {
        let _no_ddl = dict_sys().operation_lock.read();
        let s = &table.state;
        // A table that is gone or that DDL has saved, and a lock that is not to be had: the next time will do.
        if dict_sys().get(table.id).is_none() || !s.stats_unsaved.load(Relaxed) {
            continue;
        }
        let n_modified = is_old(&table).then(|| s.n_modified.load(Relaxed));
        if n_modified.is_some() && last.contains_key(&table.id) && !stop {
            dict_stats_recalc_pool_add(table.id);
            continue;
        }
        let _ = dict_stats_update_before_ddl(&table);
        if let Some(n) = n_modified {
            last.insert(table.id, Instant::now());
            // Who asks makes them anew all the same: what he gets does not depend on when this thread came by.
            s.n_modified.fetch_add(n, Relaxed);
        }
    }
}

/// `dict_stats_thread`. Stops when it is dropped.
pub struct dict_stats_thread(Option<std::thread::JoinHandle<()>>);

impl dict_stats_thread {
    pub fn start() -> std::io::Result<Self> {
        POOL.0.lock().stop = false;
        let run = || {
            let mut last = HashMap::new();
            loop {
                let mut pool = POOL.0.lock();
                if !pool.stop {
                    POOL.1.wait_for(&mut pool, Duration::from_secs(1));
                }
                let stop = pool.stop;
                drop(pool);
                process_pool(&mut last, stop);
                if stop {
                    return;
                }
            }
        };
        let thread = std::thread::Builder::new()
            .name("ib_dict_stats".into())
            .spawn(move || ib_thread(run))?;
        Ok(dict_stats_thread(Some(thread)))
    }
}

impl Drop for dict_stats_thread {
    fn drop(&mut self) {
        POOL.0.lock().stop = true;
        POOL.1.notify_all();
        if let Some(t) = self.0.take() {
            let _ = t.join();
        }
    }
}
