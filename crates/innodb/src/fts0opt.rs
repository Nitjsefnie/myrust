// Copyright (c) 2007, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/fts/fts0opt.cc.
//! Takes the deleted documents out of the tables of FULLTEXT indexes, and the thread that writes the caches down.
//!
//! C++ keeps the words that are to be worked on compressed; here they are a list.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};

use crate::db0err::*;
use crate::dict0dict::*;
use crate::dict0mem::*;
use crate::fts0fts::*;
use crate::fts0sql::*;
use crate::fts0types::*;
use crate::row0sys::*;
use crate::trx0trx::*;
use crate::univ::*;

/// `innodb_ft_num_word_optimize`
pub static fts_num_word_optimize: AtomicU64 = AtomicU64::new(2000);

const FTS_LAST_OPTIMIZED_WORD: &str = "last_optimized_word";

/// `fts_bsearch`: where the number is, or less than 0: -1, or before which it would be
fn fts_bsearch(ids: &[doc_id_t], mut lower: i64, mut upper: i64, doc_id: doc_id_t) -> i64 {
    let orig_size = upper;
    if upper == 0 {
        return -1;
    }
    while lower < upper {
        let i = (lower + upper) >> 1;
        match doc_id.cmp(&ids[i as usize]) {
            std::cmp::Ordering::Greater => lower = i + 1,
            std::cmp::Ordering::Less => upper = i - 1,
            std::cmp::Ordering::Equal => return i,
        }
    }
    if lower == upper && lower < orig_size {
        if doc_id == ids[lower as usize] {
            return lower;
        } else if lower == 0 {
            return -1;
        }
    }
    if lower == 0 { -1 } else { -lower }
}

/// Whether a document is deleted, by `fts_bsearch`
pub fn is_deleted(ids: &[doc_id_t], doc_id: doc_id_t) -> bool {
    fts_bsearch(ids, 0, ids.len() as i64, doc_id) >= 0
}

/// `fts_optimize_lookup`
fn fts_optimize_lookup(ids: &[doc_id_t], first: doc_id_t, last: doc_id_t) -> i64 {
    let upper = ids.len() as i64;
    let pos = fts_bsearch(ids, 0, upper, first);
    let i = pos.abs();
    if pos >= 0 {
        pos
    } else if i == 1 && ids[0] <= last && first < ids[0] {
        0
    } else if i < upper && ids[i as usize] <= last {
        i
    } else {
        pos
    }
}

/// `fts_optimize_word`: the nodes of a word without the deleted documents, as long as they may be
fn fts_optimize_word(nodes: &[fts_node_t], deleted: &[doc_id_t]) -> Vec<fts_node_t> {
    let mut out: Vec<fts_node_t> = Vec::new();
    let mut del_pos = match (nodes.first(), nodes.last()) {
        (Some(a), Some(b)) if !deleted.is_empty() => fts_optimize_lookup(deleted, a.first_doc_id, b.last_doc_id),
        _ => -1,
    };
    let mut is_open = false;
    for src in nodes {
        let (mut at, mut doc_id) = (0, 0u64);
        while at < src.ilist.len() {
            let is_behind = |d: &fts_node_t| doc_id == 0 && d.last_doc_id > src.first_doc_id;
            if !is_open || out.last().is_some_and(is_behind) {
                out.push(fts_node_t::default());
            }
            let Some(dst) = out.last_mut() else { break };
            // `fts_optimize_node`
            while at < src.ilist.len() && dst.ilist.len() < FTS_ILIST_MAX_SIZE {
                doc_id = doc_id.wrapping_add(fts_decode_vlc(&src.ilist, &mut at));
                let positions = at;
                while src.ilist.get(at).is_some_and(|b| *b != 0) {
                    fts_decode_vlc(&src.ilist, &mut at);
                }
                at += 1;
                let next = |pos: i64| usize::try_from(pos).ok().and_then(|p| deleted.get(p)).copied();
                while next(del_pos).is_some_and(|d| doc_id > d) {
                    del_pos += 1;
                }
                if next(del_pos) == Some(doc_id) {
                    del_pos += 1;
                    continue;
                }
                // `fts_optimize_encode_node`
                if dst.first_doc_id == 0 {
                    dst.first_doc_id = doc_id;
                }
                fts_encode_int(doc_id.wrapping_sub(dst.last_doc_id), &mut dst.ilist);
                dst.ilist
                    .extend_from_slice(&src.ilist[positions..at.min(src.ilist.len())]);
                dst.last_doc_id = doc_id;
                dst.doc_count += 1;
            }
            is_open = dst.ilist.len() < FTS_ILIST_MAX_SIZE;
        }
    }
    out
}

/// `fts_optimize_t`
struct fts_optimize_t<'a> {
    table: &'a dict_table_t,
    trx: trx_t,
    to_delete: Vec<doc_id_t>,
    del_list_regenerated: bool,
    n_completed: usize,
}

impl fts_optimize_t<'_> {
    /// `fts_index_fetch_words`: up to `n_words` words behind `word`, and whether the last table of the index was reached
    fn fetch_words(&mut self, index: &fts_index_t, word: &[u8], n_words: usize) -> DbResult<(Vec<Vec<u8>>, bool)> {
        let mut words: Vec<Vec<u8>> = Vec::new();
        let mut selected = fts_select_index(index.charset, word);
        while selected < FTS_NUM_AUX_INDEX && words.len() < n_words {
            let aux = fts_open_aux(self.table, &fts_index_suffix(index.id, selected))?;
            let mut last: Option<Vec<u8>> = None;
            let key = [word];
            let (key, how) = match word {
                [] => (&[][..], fts_scan_t::FROM),
                _ => (&key[..], fts_scan_t::GREATER),
            };
            fts_select(&aux, 0, key, how, &[0], &mut self.trx, &mut |row| {
                let w = row[0].take().unwrap_or_default();
                let is_new = |l: &Vec<u8>| index.charset.strnncoll(&w, l, false) != 0;
                if last.as_ref().is_none_or(is_new) {
                    words.push(w.clone());
                    last = Some(w);
                }
                Ok(words.len() < n_words)
            })?;
            selected += 1;
        }
        Ok((words, selected == FTS_NUM_AUX_INDEX))
    }

    /// `fts_optimize_write_word`
    fn write_word(&mut self, index: &fts_index_t, word: &[u8], nodes: &[fts_node_t]) -> DbResult<()> {
        let selected = fts_select_index(index.charset, word);
        let aux = fts_open_aux(self.table, &fts_index_suffix(index.id, selected))?;
        sys_delete(&aux, &[word], &mut self.trx)?;
        let mut full = nodes.iter().filter(|n| !n.ilist.is_empty());
        full.try_for_each(|n| fts_write_node(&mut self.trx, &aux, word, n))
    }

    /// One turn of `fts_optimize_words`: every form of a word that the collation takes for the same
    fn optimize_one(&mut self, index: &fts_index_t, word: &[u8]) -> DbResult<()> {
        let limit = fts_result_cache_limit.load(Relaxed) as usize;
        let mut words: Vec<(Vec<u8>, Vec<fts_node_t>)> = Vec::new();
        let mut memory = 0;
        fts_index_fetch_nodes(&mut self.trx, self.table, index, word, &mut |w, node| {
            memory += node.ilist.len();
            match words.last_mut() {
                Some((last, nodes)) if last == w => nodes.push(node),
                _ => {
                    memory += size_of::WORD + size_of::ALLOC + size_of::VECTOR + w.len() + size_of::NODE * 64;
                    words.push((w.to_vec(), vec![node]));
                }
            }
            Ok(memory < limit)
        })?;
        let param = fts_config_index_param(FTS_LAST_OPTIMIZED_WORD, index.id);
        for (word, nodes) in words {
            let nodes = fts_optimize_word(&nodes, &self.to_delete);
            self.write_word(index, &word, &nodes)?;
            fts_config_set_value(&mut self.trx, self.table, &param, &word)?;
        }
        self.trx.commit_low()
    }

    /// `fts_optimize_index`
    fn optimize_index(&mut self, index: &fts_index_t) -> DbResult<()> {
        let param = fts_config_index_param(FTS_LAST_OPTIMIZED_WORD, index.id);
        let word = match self.del_list_regenerated {
            true => None,
            false => fts_config_get_value(&mut self.trx, self.table, &param)?,
        };
        let n_words = fts_num_word_optimize.load(Relaxed) as usize;
        let (words, is_complete) = self.fetch_words(index, &word.unwrap_or_default(), n_words)?;
        let limit = fts_config_get_ulint(&mut self.trx, self.table, "optimize_checkpoint_limit")?.unwrap_or(0);
        let start = Instant::now();
        for word in words {
            while let Err(e) = self.optimize_one(index, &word) {
                self.trx.rollback()?;
                if !matches!(e, dberr_t::DB_LOCK_WAIT_TIMEOUT | dberr_t::DB_DEADLOCK) {
                    return Err(e);
                }
            }
            if limit > 0 && start.elapsed() > Duration::from_secs(limit) {
                break;
            }
        }
        if is_complete {
            // `fts_optimize_index_completed`
            fts_config_set_value(&mut self.trx, self.table, &param, b"")?;
            self.n_completed += 1;
        }
        Ok(())
    }

    /// `fts_optimize_create_deleted_doc_id_snapshot`
    fn create_snapshot(&mut self) -> DbResult<()> {
        for (from, to) in [("deleted", "being_deleted"), ("deleted_cache", "being_deleted_cache")] {
            let ids = fts_table_fetch_doc_ids(&mut self.trx, self.table, from)?;
            let to = fts_open_aux(self.table, to)?;
            for id in ids {
                sys_insert(&to, &[Some(&id.to_be_bytes())], &mut self.trx)?;
            }
        }
        self.trx.commit_low()
    }

    /// `fts_optimize_purge_snapshot`
    fn purge_snapshot(&mut self) -> DbResult<()> {
        for suffix in ["deleted", "deleted_cache"] {
            let aux = fts_open_aux(self.table, suffix)?;
            for id in self.to_delete.iter().copied().collect::<BTreeSet<_>>() {
                sys_delete(&aux, &[&id.to_be_bytes()], &mut self.trx)?;
            }
        }
        for suffix in ["being_deleted", "being_deleted_cache"] {
            sys_delete(&*fts_open_aux(self.table, suffix)?, &[], &mut self.trx)?;
        }
        self.trx.commit_low()
    }

    fn run(&mut self) -> DbResult<()> {
        if fts_get_rows_count(self.table, "being_deleted")? == 0 {
            match self.create_snapshot() {
                Err(dberr_t::DB_DUPLICATE_KEY) => self.trx.rollback()?,
                done => done?,
            }
            self.del_list_regenerated = true;
        }
        // C++ reads this table twice, and the one of the cache never.
        let ids = fts_table_fetch_doc_ids(&mut self.trx, self.table, "being_deleted")?;
        self.to_delete = ids.iter().flat_map(|id| [*id; 2]).collect();
        self.trx.commit_low()?;
        if self.to_delete.is_empty() {
            return Ok(());
        }
        for index in &self.table.fts_indexes {
            self.optimize_index(index)?;
        }
        self.trx.commit_low()?;
        if self.n_completed == self.table.fts_indexes.len() {
            self.purge_snapshot()?;
        }
        Ok(())
    }
}

/// `fts_optimize_table`
pub fn fts_optimize_table(table: &dict_table_t) -> DbResult<()> {
    let mut o = fts_optimize_t {
        table,
        trx: trx_t::new(),
        to_delete: Vec::new(),
        del_list_regenerated: false,
        n_completed: 0,
    };
    let done = o.run();
    o.trx.rollback()?;
    done
}

/// `fts_optimize_wq`: the tables that the thread knows, with the time of their last optimization, and those that it is to sync
#[derive(Default)]
struct Queue {
    tables: BTreeMap<table_id_t, Option<Instant>>,
    sync: VecDeque<table_id_t>,
    runs: bool,
    stop: bool,
}

static QUEUE: LazyLock<(Mutex<Queue>, Condvar)> = LazyLock::new(Default::default);

const FTS_QUEUE_WAIT: Duration = Duration::from_secs(5);
const FTS_OPTIMIZE_INTERVAL: Duration = Duration::from_secs(300);

/// `fts_optimize_add_table`
pub fn fts_optimize_add_table(id: table_id_t) {
    let mut q = QUEUE.0.lock();
    if q.runs {
        q.tables.entry(id).or_default();
    }
}

/// `fts_optimize_remove_table`. Who calls has `operation_lock`, so the thread is at none of its tables.
pub fn fts_optimize_remove_table(id: table_id_t) {
    let mut q = QUEUE.0.lock();
    q.tables.remove(&id);
    q.sync.retain(|t| *t != id);
}

/// `fts_optimize_request_sync_table`
pub fn fts_optimize_request_sync_table(id: table_id_t) {
    let mut q = QUEUE.0.lock();
    if q.runs && !q.sync.contains(&id) {
        q.sync.push_back(id);
        QUEUE.1.notify_all();
    }
}

/// `fts_optimize_sync_table`. DDL waits until it is done.
fn fts_optimize_sync_table(id: table_id_t) {
    let _no_ddl = dict_sys().operation_lock.read();
    if let Ok(Some(table)) = dict_sys().open_on_id(id)
        && table.has_fts_index()
        && table.state.fts.get().is_some()
    {
        // The next start reads the documents again.
        let _ = fts_sync(&table, true, false);
    }
}

/// `fts_is_sync_needed`
fn fts_is_sync_needed(tables: &[table_id_t]) -> bool {
    let size = |id: &table_id_t| {
        let table = dict_sys().get(*id)?;
        Some(table.state.fts.get()?.lock.lock().total_size as u64)
    };
    tables.iter().filter_map(size).sum::<u64>() > fts_max_total_cache_size.load(Relaxed)
}

/// `fts_optimize_table_bk`
fn fts_optimize_table_bk(id: table_id_t) {
    let _no_ddl = dict_sys().operation_lock.read();
    if let Some(table) = dict_sys().get(id)
        && let Some(fts) = table.state.fts.get()
        && fts.deleted.load(Relaxed) >= FTS_OPTIMIZE_THRESHOLD
    {
        let _ = fts_optimize_table(&table);
    }
}

/// `fts_optimize_thread`. Stops when it is dropped, and writes all caches down before; not if the server is to look crashed.
pub struct fts_optimize_thread {
    thread: Option<std::thread::JoinHandle<()>>,
    pub syncs_at_end: bool,
}

impl fts_optimize_thread {
    pub fn start() -> std::io::Result<Self> {
        *QUEUE.0.lock() = Queue {
            runs: true,
            ..Default::default()
        };
        let thread = std::thread::Builder::new()
            .name("ib_fts_opt".into())
            .spawn(move || ib_thread(Self::run))?;
        Ok(fts_optimize_thread {
            thread: Some(thread),
            syncs_at_end: true,
        })
    }

    fn run() {
        loop {
            let mut q = QUEUE.0.lock();
            if !q.stop && q.sync.is_empty() {
                let waited = QUEUE.1.wait_for(&mut q, FTS_QUEUE_WAIT);
                if waited.timed_out() && !fts_need_sync.load(Relaxed) {
                    let tables: Vec<_> = q.tables.keys().copied().collect();
                    drop(q);
                    fts_need_sync.fetch_or(fts_is_sync_needed(&tables), Relaxed);
                    q = QUEUE.0.lock();
                }
            }
            if q.stop {
                return;
            }
            let sync = std::mem::take(&mut q.sync);
            let mut due = Vec::new();
            for (id, last) in &mut q.tables {
                if last.is_none_or(|t| t.elapsed() >= FTS_OPTIMIZE_INTERVAL) {
                    due.push(*id);
                    *last = Some(Instant::now());
                }
            }
            drop(q);
            sync.into_iter().for_each(fts_optimize_sync_table);
            due.into_iter().for_each(fts_optimize_table_bk);
        }
    }
}

impl Drop for fts_optimize_thread {
    fn drop(&mut self) {
        QUEUE.0.lock().stop = true;
        QUEUE.1.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let tables = std::mem::take(&mut *QUEUE.0.lock()).tables;
        if self.syncs_at_end {
            tables.into_keys().for_each(fts_optimize_sync_table);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleted_documents_go() {
        let (mut a, mut b) = (fts_node_t::default(), fts_node_t::default());
        for id in [3, 4, 7] {
            a.add_positions(id, &[0, 9]);
        }
        for id in [8, 12] {
            b.add_positions(id, &[5]);
        }
        let deleted: Vec<u64> = [1, 4, 8, 9, 20].iter().flat_map(|d| [*d; 2]).collect();
        let out = fts_optimize_word(&[a, b], &deleted);
        let mut want = fts_node_t::default();
        want.add_positions(3, &[0, 9]);
        want.add_positions(7, &[0, 9]);
        want.add_positions(12, &[5]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].ilist, want.ilist);
        assert_eq!((out[0].first_doc_id, out[0].last_doc_id, out[0].doc_count), (3, 12, 3));
        assert!(is_deleted(&deleted, 20) && !is_deleted(&deleted, 5));
    }
}
