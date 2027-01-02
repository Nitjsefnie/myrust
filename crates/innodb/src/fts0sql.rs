// Copyright (c) 2007, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/fts/fts0sql.cc, storage/innobase/fts/fts0config.cc.
//! The auxiliary tables of FULLTEXT indexes: their names, and their rows. C++ works on them with its own SQL; here each statement is a scan.

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use crate::btr0cur::*;
use crate::btr0pcur::*;
use crate::db0err::*;
use crate::dict0dict::*;
use crate::dict0mem::*;
use crate::fts0types::*;
use crate::lob0lob::*;
use crate::lock0lock::*;
use crate::mtr0mtr::*;
use crate::page0cur::*;
use crate::rem0rec::*;
use crate::row0mysql::*;
use crate::row0sel::*;
use crate::row0sys::*;
use crate::row0upd::*;
use crate::trx0trx::*;
use crate::univ::*;

/// `fts_get_table_name` without the database: the table that `suffix` names, of the table with that number
pub fn fts_get_table_name(table_id: table_id_t, suffix: &str) -> String {
    format!("fts_{table_id:016x}_{suffix}")
}

/// What the name of a table of an index has behind the number of the table
pub fn fts_index_suffix(index_id: index_id_t, selected: usize) -> String {
    format!("{index_id:016x}_{}", fts_get_suffix(selected))
}

/// The database of `database/table`, with the slash
fn db_of(name: &str) -> &str {
    &name[..name.find('/').map_or(0, |i| i + 1)]
}

/// Opens the auxiliary table `suffix` of a table.
pub fn fts_open_aux(table: &dict_table_def, suffix: &str) -> DbResult<Arc<dict_table_t>> {
    let fts = table.fts()?;
    let known = fts.aux.lock().get(suffix).copied();
    if let Some(aux) = known.map(|id| dict_sys().open_on_id(id)).transpose()?.flatten() {
        return Ok(aux);
    }
    let name = format!("{}{}", db_of(&table.name), fts_get_table_name(table.id, suffix));
    let aux = dict_sys().open_on_name(&name)?.ok_or(dberr_t::DB_TABLE_NOT_FOUND)?;
    fts.aux.lock().insert(suffix.into(), aux.id);
    Ok(aux)
}

/// A row that has been read: the columns that were asked for
struct Rows<'a> {
    cols: &'a [usize],
    row: Vec<Option<Vec<u8>>>,
}

impl RowSink for Rows<'_> {
    fn store(&mut self, index: &dict_index_t, p: &[u8], rec: usize, offsets: &Offsets) -> DbResult<()> {
        self.row.clear();
        for &col in self.cols {
            let pos = index.get_col_pos(col, false, false).ok_or(dberr_t::DB_CORRUPTION)?;
            let Some(v) = rec_get_nth_field(p, rec, offsets, index, pos) else {
                self.row.push(None);
                continue;
            };
            let mut out = Vec::with_capacity(v.len());
            if offsets.nth_extern(index, pos) {
                btr_copy_externally_stored_field(&crate::buf0buf::buf_pool(), v, &mut out)?;
            } else {
                out.extend_from_slice(v);
            }
            self.row.push(Some(out));
        }
        Ok(())
    }
}

/// Which rows a scan reads: those whose key begins with the values, those behind them, or all from there on
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum fts_scan_t {
    EQUAL,
    GREATER,
    FROM,
}

/// `SELECT cols FROM table WHERE key …` by index number `index`. `f` gets each row, and says whether it wants more.
pub fn fts_select(
    table: &dict_table_t,
    index: usize,
    key: &[&[u8]],
    how: fts_scan_t,
    cols: &[usize],
    trx: &mut trx_t,
    f: &mut dyn FnMut(&mut Vec<Option<Vec<u8>>>) -> DbResult<bool>,
) -> DbResult<()> {
    let ix = &table.indexes[index];
    let mut prebuilt = row_prebuilt_t::default();
    prebuilt.index = index;
    prebuilt.select_lock_type = LOCK_NONE;
    prebuilt.need_to_access_clustered = true;
    prebuilt.sql_stat_start = true;
    for (i, v) in key.iter().enumerate() {
        prebuilt.search_tuple.push(ix.get_col(i).typ, Some(v));
    }
    let (mode, matching) = match how {
        _ if key.is_empty() => (PAGE_CUR_G, ROW_SEL_ANY),
        fts_scan_t::EQUAL => (PAGE_CUR_GE, ROW_SEL_EXACT),
        fts_scan_t::GREATER => (PAGE_CUR_G, ROW_SEL_ANY),
        fts_scan_t::FROM => (PAGE_CUR_GE, ROW_SEL_ANY),
    };
    let mut rows = Rows { cols, row: Vec::new() };
    let mut direction = ROW_SEL_FIRST;
    let done = loop {
        match prebuilt.row_search_mvcc(table, trx, mode, matching, direction, &mut rows) {
            Ok(()) => match f(&mut rows.row) {
                Ok(true) => {}
                Ok(false) => break Ok(()),
                Err(e) => break Err(e),
            },
            Err(dberr_t::DB_RECORD_NOT_FOUND | dberr_t::DB_END_OF_INDEX) => break Ok(()),
            Err(e) => break Err(e),
        }
        direction = ROW_SEL_NEXT;
    };
    prebuilt.clear_scan();
    done
}

/// Runs `f` in a transaction of its own: `trx_allocate_for_background`, `fts_sql_commit`, `fts_sql_rollback`.
pub fn fts_in_own_trx<T>(f: impl FnOnce(&mut trx_t) -> DbResult<T>) -> DbResult<T> {
    let mut trx = trx_t::new();
    let done = f(&mut trx);
    if done.is_err() {
        trx.rollback()?;
    } else {
        trx.commit_low()?;
        trx.flush_log();
    }
    done
}

/// `fts_config_get_value`
pub fn fts_config_get_value(trx: &mut trx_t, table: &dict_table_def, name: &str) -> DbResult<Option<Vec<u8>>> {
    let config = fts_open_aux(table, FTS_SUFFIX_CONFIG)?;
    let mut value = None;
    let mut read = |row: &mut Vec<Option<Vec<u8>>>| {
        value = row[0].take();
        Ok(true)
    };
    fts_select(&config, 0, &[name.as_bytes()], fts_scan_t::EQUAL, &[1], trx, &mut read)?;
    Ok(value)
}

/// `strtoul(value, nullptr, 10)`
fn to_number(value: &[u8]) -> u64 {
    let digits = value.trim_ascii_start().iter().take_while(|c| c.is_ascii_digit());
    digits.fold(0, |n: u64, c| n.saturating_mul(10).saturating_add(u64::from(c - b'0')))
}

/// `fts_config_get_ulint`
pub fn fts_config_get_ulint(trx: &mut trx_t, table: &dict_table_def, name: &str) -> DbResult<Option<u64>> {
    Ok(fts_config_get_value(trx, table, name)?.map(|v| to_number(&v)))
}

/// `UPDATE config SET value = … WHERE key = …`. False: there is no such row.
fn update_value(config: &dict_table_t, name: &str, value: &[u8], trx: &mut trx_t) -> DbResult<bool> {
    let index = config.first_index();
    let mut prebuilt = row_prebuilt_t::default();
    prebuilt.select_lock_type = LOCK_X;
    prebuilt.need_to_access_clustered = true;
    prebuilt.sql_stat_start = true;
    prebuilt.search_tuple.push(index.get_col(0).typ, Some(name.as_bytes()));
    let mut old = Rows {
        cols: &[1],
        row: Vec::new(),
    };
    match prebuilt.row_search_mvcc(config, trx, PAGE_CUR_GE, ROW_SEL_EXACT, ROW_SEL_FIRST, &mut old) {
        Ok(()) => {}
        Err(dberr_t::DB_RECORD_NOT_FOUND | dberr_t::DB_END_OF_INDEX) => return Ok(false),
        Err(e) => return Err(e),
    }
    let mut node = upd_node_t::default();
    node.reset();
    let pos = index.get_col_pos(1, false, false).ok_or(dberr_t::DB_CORRUPTION)?;
    node.update.push(pos, config.cols[1].typ, Some(value));
    let done = row_update_for_mysql(config, &mut prebuilt, &mut node, trx);
    prebuilt.clear_scan();
    done.map(|()| true)
}

/// `fts_config_set_value`
pub fn fts_config_set_value(trx: &mut trx_t, table: &dict_table_def, name: &str, value: &[u8]) -> DbResult<()> {
    let config = fts_open_aux(table, FTS_SUFFIX_CONFIG)?;
    if update_value(&config, name, value, trx)? {
        return Ok(());
    }
    sys_insert(&config, &[Some(name.as_bytes()), Some(value)], trx)
}

/// `fts_config_table_insert_values_sql`
pub fn fts_init_config_table(table: &dict_table_def) -> DbResult<()> {
    let config = fts_open_aux(table, FTS_SUFFIX_CONFIG)?;
    let values = [
        ("cache_size_in_mb", "256"),
        ("optimize_checkpoint_limit", "180"),
        ("synced_doc_id", "0"),
        ("deleted_doc_count", "0"),
        ("table_state", "0"),
    ];
    fts_in_own_trx(|trx| {
        let mut insert = |(k, v): (&str, &str)| sys_insert(&config, &[Some(k.as_bytes()), Some(v.as_bytes())], trx);
        values.into_iter().try_for_each(&mut insert)
    })
}

/// `fts_config_create_index_param_name`
pub fn fts_config_index_param(param: &str, index_id: index_id_t) -> String {
    format!("{param}_{index_id:016x}")
}

/// `fts_table_fetch_doc_ids`: what a table of documents has, in order
pub fn fts_table_fetch_doc_ids(trx: &mut trx_t, table: &dict_table_def, suffix: &str) -> DbResult<Vec<doc_id_t>> {
    let aux = fts_open_aux(table, suffix)?;
    let mut ids = Vec::new();
    fts_select(&aux, 0, &[], fts_scan_t::FROM, &[0], trx, &mut |row| {
        ids.extend(row[0].as_deref().map(fts_read_doc_id));
        Ok(true)
    })?;
    Ok(ids)
}

pub fn fts_read_doc_id(v: &[u8]) -> doc_id_t {
    v.try_into().map_or(FTS_NULL_DOC_ID, u64::from_be_bytes)
}

/// `fts_write_node`
pub fn fts_write_node(trx: &mut trx_t, aux: &dict_table_t, word: &[u8], node: &fts_node_t) -> DbResult<()> {
    let row = [
        Some(word),
        Some(&node.first_doc_id.to_be_bytes()[..]),
        Some(&node.last_doc_id.to_be_bytes()[..]),
        Some(&node.doc_count.to_be_bytes()[..]),
        Some(&node.ilist[..]),
    ];
    sys_insert(aux, &row, trx)
}

/// `fts_index_fetch_nodes`: calls `f` with each node of the words that are `word`, or that begin with it if it ends with a percent sign,
/// until it says that it wants no more.
pub fn fts_index_fetch_nodes(
    trx: &mut trx_t,
    table: &dict_table_def,
    index: &fts_index_t,
    word: &[u8],
    f: &mut dyn FnMut(&[u8], fts_node_t) -> DbResult<bool>,
) -> DbResult<()> {
    let aux = fts_open_aux(
        table,
        &fts_index_suffix(index.id, fts_select_index(index.charset, word)),
    )?;
    let prefix = word.strip_suffix(b"%");
    let (key, how) = match prefix {
        Some(p) => (p, fts_scan_t::FROM),
        None => (word, fts_scan_t::EQUAL),
    };
    let done = fts_select(&aux, 0, &[key], how, &[0, 1, 2, 3, 4], trx, &mut |row| {
        let word = row[0].take().unwrap_or_default();
        if prefix.is_some_and(|p| innobase_fts_text_cmp_prefix(index.charset, p, &word).is_ne()) {
            return Ok(false);
        }
        f(&word, read_node(row))
    });
    // `fts_sql_commit`: what is committed from now on is seen by the next one.
    match done {
        Ok(()) => trx.commit_low(),
        Err(e) => trx.rollback().and(Err(e)),
    }
}

/// The columns behind the word
pub fn read_node(row: &mut [Option<Vec<u8>>]) -> fts_node_t {
    let id = |v: &Option<Vec<u8>>| v.as_deref().map_or(0, fts_read_doc_id);
    let count = row[3].as_deref().and_then(|v| v.try_into().ok());
    let ilist = row[4].take().unwrap_or_default();
    fts_node_t {
        first_doc_id: id(&row[1]),
        last_doc_id: id(&row[2]),
        doc_count: count.map_or(0, u32::from_be_bytes),
        alloc: ilist.len(),
        ilist,
        synced: false,
    }
}

/// `fts_doc_fetch_by_doc_id`: the document `doc_id`, or all behind it with `GREATER`: its number, and then the columns `cols`.
pub fn fts_doc_fetch_by_doc_id(
    table: &dict_table_t,
    doc_id: doc_id_t,
    how: fts_scan_t,
    cols: &[usize],
    level: isolation_level_t,
    f: &mut dyn FnMut(doc_id_t, &[Option<Vec<u8>>]) -> DbResult<bool>,
) -> DbResult<()> {
    let n = table.fts_doc_id_index().ok_or(dberr_t::DB_CORRUPTION)?;
    let doc_col = table.doc_col.ok_or(dberr_t::DB_CORRUPTION)?;
    let all: Vec<usize> = std::iter::once(doc_col).chain(cols.iter().copied()).collect();
    let mut trx = trx_t::new();
    trx.isolation_level = level;
    let done = fts_select(table, n, &[&doc_id.to_be_bytes()], how, &all, &mut trx, &mut |row| {
        f(row[0].as_deref().map_or(0, fts_read_doc_id), &row[1..])
    });
    trx.commit_low()?;
    done
}

/// `fts_get_max_doc_id`: the greatest number in the index, whoever has written it
pub fn fts_get_max_doc_id(table: &dict_table_t) -> DbResult<doc_id_t> {
    let Some(n) = table.fts_doc_id_index() else {
        return Ok(0);
    };
    let index = &table.indexes[n];
    let mut mtr = mtr_t::start();
    let mut pcur = btr_pcur_t::default();
    pcur.open_at_side(&mut mtr, false, index, BTR_SEARCH_LEAF)?;
    if !pcur.move_to_prev_user_rec(&mut mtr, index)? {
        return Ok(0);
    }
    let (p, rec) = (mtr.page(pcur.block()), pcur.rec());
    let mut offsets = Offsets::new();
    rec_get_offsets(p, rec, index, &mut offsets, ULINT_UNDEFINED);
    Ok(rec_get_nth_field(p, rec, &offsets, index, 0).map_or(0, fts_read_doc_id))
}

impl dict_table_def {
    /// `table->fts`
    pub fn fts(&self) -> DbResult<&Arc<fts_t>> {
        self.state.fts.get().ok_or(dberr_t::DB_TABLE_NOT_FOUND)
    }

    /// `table->fts != nullptr`
    pub fn has_fts(&self) -> bool {
        self.state.fts.get().is_some()
    }

    /// `dict_table_has_fts_index`
    pub fn has_fts_index(&self) -> bool {
        self.flags2 & DICT_TF2_FTS != 0
    }

    /// The engine gives the documents their numbers (`DICT_TF2_FTS_HAS_DOC_ID`).
    pub fn has_hidden_doc_id(&self) -> bool {
        self.flags2 & DICT_TF2_FTS_HAS_DOC_ID != 0
    }

    /// `fts->cache->next_doc_id`
    pub fn next_doc_id(&self) -> doc_id_t {
        self.state.fts.get().map_or(0, |f| f.next_doc_id.load(Relaxed))
    }
}

impl dict_table_t {
    /// `fts_doc_id_index`: its place among the indexes
    pub fn fts_doc_id_index(&self) -> Option<usize> {
        self.indexes.iter().position(|i| i.name == FTS_DOC_ID_INDEX)
    }
}
