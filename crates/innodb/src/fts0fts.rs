// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/fts/fts0fts.cc.
//! Documents on their way into FULLTEXT indexes: their words, the cache of a table, and what a transaction has added and deleted.
//!
//! A commit puts the words of new rows into the cache, and writes the numbers of the deleted ones into the table `deleted`. A sync writes the
//! cache into the tables of the index. What a crash leaves between the two is read again from the rows (`fts_init_index`).
//! `cache->deleted_doc_ids`, which C++ no longer fills, is left out.

use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};

use error_log::{ERROR_LEVEL, LogLevel, WARNING_LEVEL, log_message};
use errors::ER_LOG_PRINTF_MSG;
use parking_lot::MutexGuard;
use strings::CharsetInfo;

use crate::data0data::*;
use crate::data0type::*;
use crate::db0err::*;
use crate::dict0dict::*;
use crate::dict0mem::*;
use crate::fts0opt::*;
use crate::fts0plugin::*;
use crate::fts0sql::*;
use crate::fts0types::*;
use crate::row0sys::*;
use crate::trx0trx::*;
use crate::univ::*;

/// `innodb_ft_cache_size`, `innodb_ft_total_cache_size`, `innodb_ft_result_cache_limit`
pub static fts_max_cache_size: AtomicU64 = AtomicU64::new(8_000_000);
pub static fts_max_total_cache_size: AtomicU64 = AtomicU64::new(640_000_000);
pub static fts_result_cache_limit: AtomicU64 = AtomicU64::new(2_000_000_000);
/// `innodb_ft_min_token_size`, `innodb_ft_max_token_size`
pub static fts_min_token_size: AtomicU64 = AtomicU64::new(3);
pub static fts_max_token_size: AtomicU64 = AtomicU64::new(84);
/// The caches of all tables have become too large.
pub static fts_need_sync: AtomicBool = AtomicBool::new(false);

/// `fts_default_stopword`, in the order in which `INNODB_FT_DEFAULT_STOPWORD` shows them
pub const fts_default_stopword: [&str; 36] = [
    "a", "about", "an", "are", "as", "at", "be", "by", "com", "de", "en", "for", "from", "how", "i", "in", "is", "it",
    "la", "of", "on", "or", "that", "the", "this", "to", "was", "what", "when", "where", "who", "will", "with", "und",
    "the", "www",
];

pub(crate) fn fts_log_error(text: &str) {
    fts_log(ERROR_LEVEL, text);
}

fn fts_log(level: LogLevel, text: &str) {
    log_message(
        level,
        ER_LOG_PRINTF_MSG,
        "InnoDB",
        &[(&format!("InnoDB: {text}")).into()],
    );
}

/// The words of one document, each with its characters and where it stands
pub type fts_tokens_t = BTreeMap<fts_word_key, (u64, Vec<u64>)>;

/// `fts_check_token`: whether a word is indexed. One of n characters is not if a stopword is in it.
pub fn fts_check_token(
    token: &[u8],
    n_char: u64,
    stopwords: Option<&fts_stopword_t>,
    is_ngram: bool,
    cs: &CharsetInfo,
) -> bool {
    if !is_ngram {
        return (fts_min_token_size.load(Relaxed)..=fts_max_token_size.load(Relaxed)).contains(&n_char)
            && !stopwords.is_some_and(|s| s.contains(token));
    }
    let Some(stopwords) = stopwords else { return true };
    for size in 1..=n_char {
        let (mut start, mut next, mut n_chars) = (0, 0, 0);
        while next < token.len() {
            let char_len = mbcharlen_ptr(cs, &token[next..]);
            if char_len == 0 || next + char_len > token.len() {
                break;
            }
            if char_len == 1 && token[next] == b' ' {
                start = next + 1;
                next = start;
                n_chars = 0;
                continue;
            }
            next += char_len;
            n_chars += 1;
            if n_chars == size {
                if stopwords.contains(&token[start..next]) {
                    return false;
                }
                start += mbcharlen_ptr(cs, &token[start..]);
                n_chars = size - 1;
            }
        }
    }
    true
}

/// `fts_add_token`
fn fts_add_token(tokens: &mut fts_tokens_t, cs: &'static CharsetInfo, is_ngram: bool, word: &[u8], n: u64, pos: u64) {
    if fts_check_token(word, n, None, is_ngram, cs) {
        let text = innobase_fts_casedn(cs, word).into();
        let token = tokens.entry(fts_word_key { cs, text });
        token.or_insert_with(|| (n, Vec::new())).1.push(pos);
    }
}

/// `fts_tokenize_document`, `fts_tokenize_document_next`: the words of a column. `add_pos` is where it begins in the document.
pub fn fts_tokenize_document(tokens: &mut fts_tokens_t, index: &fts_index_t, text: &[u8], add_pos: u64) {
    let cs = index.charset;
    if let Some(parser) = index.parser {
        fts_parser_parse(parser, cs, text, ftparser_mode::SIMPLE, &mut |word, info| {
            let pos = info.position as u64 + add_pos;
            fts_add_token(tokens, cs, index.is_ngram(), word, fts_get_token_size(cs, word), pos);
            false
        });
        return;
    }
    let mut at = 0;
    while at < text.len() {
        let (read, t) = innobase_mysql_fts_get_token(cs, &text[at..]);
        let start = at + t.start;
        fts_add_token(
            tokens,
            cs,
            false,
            &text[start..start + t.len],
            t.n_char,
            start as u64 + add_pos,
        );
        at += read;
    }
}

/// `fts_fetch_doc_from_rec`: the words of the indexed columns of a row, which follow each other with one place between
pub fn fts_tokenize_columns<'a>(
    index: &fts_index_t,
    values: impl Iterator<Item = Option<&'a [u8]>>,
    tokens: &mut fts_tokens_t,
) {
    let mut doc_len = 0;
    for v in values.flatten().filter(|v| !v.is_empty()) {
        fts_tokenize_document(tokens, index, v, doc_len);
        doc_len += v.len() as u64 + 1;
    }
}

/// `fts_cache_add_doc`
fn fts_cache_add_doc(c: &mut fts_cache_data_t, i: usize, doc_id: doc_id_t, tokens: fts_tokens_t) {
    let index = c.indexes[i].index.clone();
    let n_words = tokens.len();
    let mut size = 0isize;
    for (key, (n_char, positions)) in tokens {
        if !fts_check_token(
            &key.text,
            n_char,
            Some(&c.stopword_info),
            index.is_ngram(),
            index.charset,
        ) {
            continue;
        }
        let len = key.text.len();
        let nodes = c.indexes[i].words.entry(key).or_insert_with(|| {
            size += (size_of::TOKENIZER_WORD + size_of::RBT_NODE + len + size_of::NODE * 4 + size_of::VECTOR) as isize;
            Vec::new()
        });
        let is_full = |n: &fts_node_t| n.synced || n.ilist.len() > FTS_ILIST_MAX_SIZE || doc_id < n.last_doc_id;
        if nodes.last().is_none_or(is_full) {
            nodes.push(fts_node_t::default());
            size += size_of::NODE as isize;
        }
        size += nodes.last_mut().map_or(0, |n| n.add_positions(doc_id, &positions));
    }
    c.indexes[i].doc_stats.push((doc_id, n_words));
    c.total_size = c.total_size.saturating_add_signed(size) + size_of::DOC_STATS;
    c.max_doc_id = c.max_doc_id.max(doc_id);
}

/// `fts_cache_clear`, `fts_cache_init`
fn fts_cache_clear(c: &mut fts_cache_data_t) {
    for i in &mut c.indexes {
        i.words.clear();
        i.doc_stats.clear();
    }
    fts_need_sync.store(false, Relaxed);
    (c.total_size, c.total_size_before_sync) = (0, 0);
}

/// `fts_add_index`, `fts_drop_index`: the cache has the indexes that the table has.
pub fn fts_set_indexes(fts: &fts_t, indexes: &[Arc<fts_index_t>]) {
    let mut c = fts.lock.lock();
    while c.in_progress {
        fts.sync_event.wait(&mut c);
    }
    if indexes.is_empty() && !c.indexes.is_empty() {
        fts_cache_clear(&mut c);
        c.stopword_info = fts_stopword_t::default();
    }
    let mut old = std::mem::take(&mut c.indexes);
    c.indexes = indexes
        .iter()
        .map(|index| match old.iter().position(|o| o.index.id == index.id) {
            Some(n) => fts_index_cache_t {
                index: index.clone(),
                ..old.swap_remove(n)
            },
            None => fts_index_cache_t {
                index: index.clone(),
                words: BTreeMap::new(),
                doc_stats: Vec::new(),
            },
        })
        .collect();
}

/// `fts_create`: for a table that has the column for numbers of documents
pub fn fts_create(table: &dict_table_def) {
    let fts = table.state.fts.get_or_init(Default::default);
    fts_set_indexes(fts, &table.fts_indexes);
}

/// `fts_load_user_stopword`: the first column of the table `name`, `database/table`
fn fts_load_user_stopword(name: &str, info: &mut fts_stopword_t) -> bool {
    let Some((table, cs)) = fts_valid_stopword_table(name) else {
        return false;
    };
    let mut words = std::collections::BTreeSet::new();
    let done = fts_in_own_trx(|trx| {
        fts_select(&table, 0, &[], fts_scan_t::FROM, &[0], trx, &mut |row| {
            words.extend(row[0].as_deref().map(|w| fts_word_key::new(cs, w)));
            Ok(true)
        })
    });
    if let Err(e) = done {
        fts_log_error(&format!("Error '{e}' while reading user stopword table."));
        return false;
    }
    info.words = Some((cs, words));
    info.status = fts_stopword_status::USER_TABLE;
    true
}

/// `fts_valid_stopword_table`: a table whose first column is `value` and has text
pub fn fts_valid_stopword_table(name: &str) -> Option<(Arc<dict_table_t>, &'static CharsetInfo)> {
    let Ok(Some(table)) = dict_sys().open_on_name(name) else {
        fts_log_error(&format!("User stopword table {name} does not exist."));
        return None;
    };
    let col = &table.cols[0];
    if &*col.name != "value" {
        fts_log_error(&format!(
            "Invalid column name for stopword table {name}. Its first column must be named as 'value'."
        ));
        return None;
    }
    if !matches!(col.typ.mtype, DATA_VARCHAR | DATA_VARMYSQL) {
        fts_log_error(&format!(
            "Invalid column type for stopword table {name}. Its first column must be of varchar type"
        ));
        return None;
    }
    let cs = strings::find_by_id(dtype_get_charset_coll(col.typ.prtype))?;
    Some((table, cs))
}

/// What the session says of stopwords when an index is made: the table of the server and its own, and whether there are any
pub struct fts_stopword_choice {
    pub server_table: Option<String>,
    pub user_table: Option<String>,
    pub is_on: bool,
}

/// `fts_load_stopword`. With `choice` that is written down for the table; otherwise it is read.
fn fts_load_stopword_low(
    table: &dict_table_def,
    info: &mut fts_stopword_t,
    choice: Option<&fts_stopword_choice>,
    trx: &mut trx_t,
) -> DbResult<()> {
    let (use_stopword, name) = match choice {
        Some(c) => {
            let on = if c.is_on { b"1" } else { b"0" };
            fts_config_set_value(trx, table, "use_stopword", on)?;
            (c.is_on, c.user_table.clone().or(c.server_table.clone()))
        }
        None => {
            let on = fts_config_get_ulint(trx, table, "use_stopword")?.unwrap_or(0) != 0;
            let name = match on {
                true => fts_config_get_value(trx, table, "stopword_table_name")?,
                false => None,
            };
            (on, name.map(|n| String::from_utf8_lossy(&n).into_owned()))
        }
    };
    if !use_stopword {
        info.status = fts_stopword_status::OFF;
        return Ok(());
    }
    let name = name.filter(|n| !n.is_empty());
    if let Some(name) = name.filter(|n| fts_load_user_stopword(n, info)) {
        return match choice {
            Some(_) => fts_config_set_value(trx, table, "stopword_table_name", name.as_bytes()),
            None => Ok(()),
        };
    }
    // `fts_load_default_stopword`
    let latin1 = strings::find_by_id(8).ok_or(dberr_t::DB_ERROR)?;
    let words = fts_default_stopword
        .iter()
        .map(|w| fts_word_key::new(latin1, w.as_bytes()));
    info.words = Some((latin1, words.collect()));
    info.status = fts_stopword_status::FROM_DEFAULT;
    Ok(())
}

fn load_stopword_if_not_init(table: &dict_table_def, c: &mut fts_cache_data_t) -> DbResult<()> {
    if c.stopword_info.status != fts_stopword_status::NOT_INIT {
        return Ok(());
    }
    fts_in_own_trx(|trx| fts_load_stopword_low(table, &mut c.stopword_info, None, trx))
}

/// `innobase_fts_load_stopword`: when an index is made, unless the table knows its stopwords already
pub fn fts_load_stopword(table: &dict_table_def, choice: &fts_stopword_choice) -> DbResult<()> {
    let mut c = table.fts()?.lock.lock();
    if c.stopword_info.status != fts_stopword_status::NOT_INIT {
        return Ok(());
    }
    fts_in_own_trx(|trx| fts_load_stopword_low(table, &mut c.stopword_info, Some(choice), trx))
}

/// `fts_cmp_set_sync_doc_id`: reads the number that the table `config` has, and raises it to `cmp`. Returns the next document's.
fn fts_cmp_set_sync_doc_id(
    table: &dict_table_def,
    cmp: doc_id_t,
    read_only: bool,
    trx: &mut trx_t,
) -> DbResult<doc_id_t> {
    let fts = table.fts()?;
    let stored = fts_config_get_ulint(trx, table, "synced_doc_id")?.unwrap_or(0);
    if read_only {
        return Ok(stored);
    }
    let synced = if cmp == 0 && stored != 0 {
        stored - 1
    } else {
        cmp.max(stored)
    };
    fts.synced_doc_id.store(synced, Relaxed);
    {
        let _next = fts.doc_id_lock.lock();
        fts.next_doc_id.fetch_max(synced + 1, Relaxed);
    }
    if cmp > stored {
        fts_update_sync_doc_id(table, synced, trx)?;
    }
    Ok(fts.next_doc_id.load(Relaxed))
}

/// `fts_update_sync_doc_id`
fn fts_update_sync_doc_id(table: &dict_table_def, doc_id: doc_id_t, trx: &mut trx_t) -> DbResult<()> {
    fts_config_set_value(trx, table, "synced_doc_id", (doc_id + 1).to_string().as_bytes())
}

/// `fts_update_next_doc_id`: after an index was built, or rows were copied
pub fn fts_update_next_doc_id(table: &dict_table_def, doc_id: doc_id_t) -> DbResult<()> {
    let fts = table.fts()?;
    fts.synced_doc_id.store(doc_id, Relaxed);
    fts.next_doc_id.store(doc_id + 1, Relaxed);
    fts.first_doc_id.store(doc_id + 1, Relaxed);
    fts_in_own_trx(|trx| fts_update_sync_doc_id(table, doc_id, trx))
}

/// `fts_init_doc_id`: once for each table, before the first document gets its number
pub fn fts_init_doc_id(table: &dict_table_t) -> DbResult<()> {
    let fts = table.fts()?;
    if fts.first_doc_id.load(Acquire) != FTS_NULL_DOC_ID {
        return Ok(());
    }
    let mut c = fts.lock.lock();
    if fts.first_doc_id.load(Acquire) != FTS_NULL_DOC_ID {
        return Ok(());
    }
    let max = fts_in_own_trx(|trx| fts_cmp_set_sync_doc_id(table, 0, false, trx))?;
    fts_init_index_low(table, fts, &mut c)?;
    fts.first_doc_id.store(max, Release);
    Ok(())
}

/// `fts_get_next_doc_id`: 0 if the numbers are the user's
pub fn fts_get_next_doc_id(table: &dict_table_t) -> DbResult<doc_id_t> {
    fts_init_doc_id(table)?;
    if !table.has_hidden_doc_id() {
        return Ok(FTS_NULL_DOC_ID);
    }
    let fts = table.fts()?;
    let _next = fts.doc_id_lock.lock();
    Ok(fts.next_doc_id.fetch_add(1, Relaxed) + 1)
}

/// `fts_create_doc_id`: gives a new row its number.
pub fn fts_create_doc_id(table: &dict_table_t, row: &mut dtuple_t) -> DbResult<()> {
    let fts = table.fts()?;
    if fts.is_rebuild.load(Relaxed) && fts.first_doc_id.load(Acquire) == FTS_NULL_DOC_ID {
        // `Gen_sequence` begins with a number, and the first row gets the one after it.
        fts_get_next_doc_id(table)?;
    }
    let doc_id = fts_get_next_doc_id(table)?;
    if let (Some(col), true) = (table.doc_col, doc_id != FTS_NULL_DOC_ID) {
        row.set_field(col, Some(&doc_id.to_be_bytes()));
    }
    Ok(())
}

/// The part of `row_insert_for_mysql` that looks at the number that the user gives a document
pub fn fts_check_user_doc_id(table: &dict_table_t, doc_id: doc_id_t, is_copy: bool) -> DbResult<()> {
    if doc_id == FTS_NULL_DOC_ID {
        fts_log_error("FTS Doc ID must be large than 0");
        return Err(dberr_t::DB_FTS_INVALID_DOCID);
    }
    if table.has_hidden_doc_id() || is_copy {
        return Ok(());
    }
    let next = table.next_doc_id();
    if doc_id < next {
        let text = format!(
            "FTS Doc ID must be large than {} for table {}",
            next - 1,
            ut_get_name(&table.name)
        );
        fts_log_error(&text);
        return Err(dberr_t::DB_FTS_INVALID_DOCID);
    }
    if doc_id - next >= FTS_DOC_ID_MAX_STEP {
        let text = format!(
            "Doc ID {doc_id} is too big. Its difference with largest used Doc ID {} cannot exceed or equal to \
             {FTS_DOC_ID_MAX_STEP}",
            next - 1
        );
        fts_log_error(&text);
        return Err(dberr_t::DB_FTS_INVALID_DOCID);
    }
    Ok(())
}

/// The end of `calc_row_difference`, `fts_update_doc_id`: the number that the document gets when its row changes. `given`: what the row has in
/// the user's own column.
pub fn fts_next_doc_id_of_update(
    table: &dict_table_t,
    given: Option<doc_id_t>,
    changes_fts_column: bool,
    changes_doc_col: bool,
) -> DbResult<Option<doc_id_t>> {
    if given == Some(FTS_NULL_DOC_ID) {
        return Err(dberr_t::DB_FTS_INVALID_DOCID);
    }
    if !changes_fts_column && !changes_doc_col {
        return Ok(None);
    }
    let Some(doc_id) = given else {
        return fts_get_next_doc_id(table).map(Some);
    };
    let warn = |text: &str| fts_log(WARNING_LEVEL, text);
    if !changes_doc_col {
        warn("A new Doc ID must be supplied while updating FTS indexed columns.");
        return Err(dberr_t::DB_FTS_INVALID_DOCID);
    }
    let next = table.next_doc_id();
    if doc_id < next {
        let name = ut_get_name(&table.name);
        warn(&format!("FTS Doc ID must be larger than {} for table {name}", next - 1));
        return Err(dberr_t::DB_FTS_INVALID_DOCID);
    }
    if doc_id - next >= FTS_DOC_ID_MAX_STEP {
        // C++ goes on all the same.
        warn(&format!(
            "Doc ID {doc_id} is too big. Its difference with largest Doc ID used {} cannot exceed or equal to {FTS_DOC_ID_MAX_STEP}",
            next - 1
        ));
    }
    Ok(Some(doc_id))
}

pub fn ut_get_name(name: &str) -> String {
    format!("`{}`", name.replacen('/', "`.`", 1))
}

/// `fts_row_state`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum fts_row_state {
    INSERT,
    MODIFY,
    DELETE,
    NOTHING,
}
use fts_row_state::*;

/// `fts_trx_row_get_new_state`, while the server does the work of foreign keys
fn fts_trx_row_get_new_state(old: fts_row_state, event: fts_row_state) -> fts_row_state {
    match (old, event) {
        (INSERT, MODIFY) => INSERT,
        (INSERT, DELETE) => NOTHING,
        (MODIFY, MODIFY) | (DELETE, INSERT) => MODIFY,
        (MODIFY | DELETE, DELETE) => DELETE,
        (_, event) => event,
    }
}

/// `fts_trx_table_t::rows`
type Rows = BTreeMap<doc_id_t, fts_row_state>;

/// `fts_savepoint_t`: what the transaction had done until there, by the number of the table
#[derive(Clone, Default)]
struct fts_savepoint_t {
    name: Option<String>,
    tables: BTreeMap<table_id_t, Rows>,
}

/// `fts_trx_t`: what a transaction has done to documents. The last savepoint has all of it.
pub struct fts_trx_t {
    savepoints: Vec<fts_savepoint_t>,
    last_stmt: BTreeMap<table_id_t, Rows>,
}

fn add_op(tables: &mut BTreeMap<table_id_t, Rows>, table: table_id_t, doc_id: doc_id_t, state: fts_row_state) {
    let rows = tables.entry(table).or_default();
    let new = rows
        .get(&doc_id)
        .map_or(state, |old| fts_trx_row_get_new_state(*old, state));
    if new == NOTHING {
        rows.remove(&doc_id);
    } else {
        rows.insert(doc_id, new);
    }
}

/// `fts_trx_add_op`
pub fn fts_trx_add_op(trx: &mut trx_t, table: table_id_t, doc_id: doc_id_t, state: fts_row_state) {
    if trx.fts_trx.is_none() {
        // `fts_trx_create`: with the savepoints that the transaction has already
        let names = trx.trx_savepoints.iter().map(|s| Some(s.name.clone()));
        let savepoints = std::iter::once(None).chain(names).map(|name| fts_savepoint_t {
            name,
            ..Default::default()
        });
        trx.fts_trx = Some(Box::new(fts_trx_t {
            savepoints: savepoints.collect(),
            last_stmt: BTreeMap::new(),
        }));
    }
    let Some(f) = &mut trx.fts_trx else { return };
    if let Some(s) = f.savepoints.last_mut() {
        add_op(&mut s.tables, table, doc_id, state);
    }
    add_op(&mut f.last_stmt, table, doc_id, state);
}

impl fts_trx_t {
    fn find(&self, name: &str) -> Option<usize> {
        self.savepoints.iter().position(|s| s.name.as_deref() == Some(name))
    }

    /// `fts_savepoint_take`
    pub fn take(&mut self, name: &str) {
        let tables = self.savepoints.last().map(|s| s.tables.clone()).unwrap_or_default();
        self.savepoints.push(fts_savepoint_t {
            name: Some(name.into()),
            tables,
        });
    }

    /// `fts_savepoint_release`
    pub fn release(&mut self, name: &str) {
        let Some(i) = self.find(name) else { return };
        let released = self.savepoints.remove(i);
        if i == self.savepoints.len() {
            self.savepoints[i - 1].tables = released.tables;
        }
    }

    /// `fts_savepoint_rollback`
    pub fn rollback(&mut self, name: &str) {
        if let Some(i) = self.find(name) {
            self.savepoints.truncate(i);
            self.take(name);
        }
    }

    /// `fts_savepoint_laststmt_refresh`
    pub fn laststmt_refresh(&mut self) {
        self.last_stmt.clear();
    }

    /// `fts_savepoint_rollback_last_stmt`, `fts_undo_last_stmt`
    pub fn rollback_last_stmt(&mut self) {
        let Some(s) = self.savepoints.last_mut() else { return };
        for (table, l_rows) in &self.last_stmt {
            let Some(s_rows) = s.tables.get_mut(table) else {
                continue;
            };
            for (doc_id, l_state) in l_rows {
                match (l_state, s_rows.get(doc_id)) {
                    (INSERT, Some(_)) | (DELETE, Some(DELETE)) => _ = s_rows.remove(doc_id),
                    _ => (),
                }
            }
        }
    }
}

/// `fts_delete`: the number goes into the table `deleted`.
fn fts_delete(table: &dict_table_t, doc_id: doc_id_t, trx: &mut trx_t) -> DbResult<()> {
    if doc_id == FTS_NULL_DOC_ID {
        return Ok(());
    }
    let fts = table.fts()?;
    if fts.added_table_synced.load(Relaxed)
        && doc_id > fts.synced_doc_id.load(Relaxed)
        && doc_id >= fts.first_doc_id.load(Relaxed)
    {
        let _ = fts.added.try_update(Relaxed, Relaxed, |n| n.checked_sub(1));
    }
    let deleted = fts_open_aux(table, FTS_SUFFIX_DELETED)?;
    sys_insert(&deleted, &[Some(&doc_id.to_be_bytes())], trx)?;
    fts.deleted.fetch_add(1, Relaxed);
    Ok(())
}

/// `fts_add`
fn fts_add(table: &dict_table_t, doc_id: doc_id_t) -> DbResult<()> {
    fts_add_doc_by_id(table, doc_id)?;
    let fts = table.fts()?;
    fts.added.fetch_add(1, Relaxed);
    if !table.has_hidden_doc_id() {
        fts.next_doc_id.fetch_max(doc_id + 1, Relaxed);
    }
    Ok(())
}

/// `fts_add_doc_by_id`: the words of a row go into the cache, as the row is now.
fn fts_add_doc_by_id(table: &dict_table_t, doc_id: doc_id_t) -> DbResult<()> {
    fts_init_index(table)?;
    let fts = table.fts()?;
    let mut need_sync = false;
    let cols = all_columns(table);
    fts_doc_fetch_by_doc_id(
        table,
        doc_id,
        fts_scan_t::EQUAL,
        &cols,
        READ_UNCOMMITTED,
        &mut |_, row| {
            let docs = tokenize_row(&table.fts_indexes, &cols, row);
            let mut c = fts.lock.lock();
            load_stopword_if_not_init(table, &mut c)?;
            for (index, tokens) in table.fts_indexes.iter().zip(docs) {
                if let (Some(i), Some(tokens)) = (c.find(index.id), tokens) {
                    fts_cache_add_doc(&mut c, i, doc_id, tokens);
                }
            }
            let grown = c.total_size - c.total_size_before_sync.min(c.total_size);
            let too_large = grown as u64 > fts_max_cache_size.load(Relaxed) / 10 || fts_need_sync.load(Relaxed);
            if too_large && !c.in_progress {
                need_sync = true;
                c.total_size_before_sync = c.total_size;
            }
            Ok(true)
        },
    )?;
    if need_sync {
        fts_optimize_request_sync_table(table.id);
    }
    Ok(())
}

/// The columns that the FULLTEXT indexes of a table have
fn all_columns(table: &dict_table_t) -> Vec<usize> {
    let mut cols: Vec<usize> = table.fts_indexes.iter().flat_map(|i| i.cols.iter().copied()).collect();
    cols.sort_unstable();
    cols.dedup();
    cols
}

/// For each index the words of a row, of which `row` has the columns `cols`
fn tokenize_row(indexes: &[Arc<fts_index_t>], cols: &[usize], row: &[Option<Vec<u8>>]) -> Vec<Option<fts_tokens_t>> {
    let of = |index: &Arc<fts_index_t>| {
        let value = |c: &usize| cols.iter().position(|x| x == c).and_then(|n| row[n].as_deref());
        let mut tokens = fts_tokens_t::new();
        fts_tokenize_columns(index, index.cols.iter().map(value), &mut tokens);
        Some(tokens)
    };
    indexes.iter().map(of).collect()
}

/// `fts_add_doc_from_tuple`: while rows are copied into a new table, without waiting for the commit
pub fn fts_add_doc_from_tuple(table: &dict_table_t, doc_id: doc_id_t, row: &dtuple_t) -> DbResult<()> {
    fts_init_index(table)?;
    let fts = table.fts()?;
    for index in &table.fts_indexes {
        let mut tokens = fts_tokens_t::new();
        fts_tokenize_columns(index, index.cols.iter().map(|&c| row.field(c)), &mut tokens);
        let mut c = fts.lock.lock();
        load_stopword_if_not_init(table, &mut c)?;
        if let Some(i) = c.find(index.id) {
            fts_cache_add_doc(&mut c, i, doc_id, tokens);
        }
        let too_large = c.total_size as u64 > fts_max_cache_size.load(Relaxed) / 5 || fts_need_sync.load(Relaxed);
        drop(c);
        if too_large {
            fts_sync(table, true, false)?;
        }
    }
    if !table.has_hidden_doc_id() {
        fts.next_doc_id.fetch_max(doc_id + 1, Relaxed);
    }
    Ok(())
}

/// `fts_commit`: what the transaction has done to documents, before others see its rows
pub fn fts_commit(trx: &mut trx_t) {
    let Some(f) = trx.fts_trx.take() else { return };
    let Some(all) = f.savepoints.into_iter().next_back() else {
        return;
    };
    // A prepared transaction can change nothing any more.
    let mut own = (trx.state() != TRX_STATE_ACTIVE).then(trx_t::new);
    for (id, rows) in all.tables {
        let Ok(Some(table)) = dict_sys().open_on_id(id) else {
            continue;
        };
        let done = fts_commit_table(&table, &rows, own.as_mut().unwrap_or(trx));
        // A crash between the commit of the numbers and that of the rows leaves numbers that are there already.
        if let Err(e) = done
            && e != dberr_t::DB_DUPLICATE_KEY
        {
            fts_log_error(&format!(
                "{e} while committing documents of {}",
                ut_get_name(&table.name)
            ));
        }
    }
    if let Some(mut own) = own {
        let _ = own.commit_low();
        own.flush_log();
    }
}

/// `fts_commit_table`
fn fts_commit_table(table: &dict_table_t, rows: &Rows, trx: &mut trx_t) -> DbResult<()> {
    for (&doc_id, state) in rows {
        if matches!(state, DELETE | MODIFY) {
            fts_delete(table, doc_id, trx)?;
        }
        if matches!(state, INSERT | MODIFY) {
            fts_add(table, doc_id)?;
        }
    }
    Ok(())
}

/// `fts_init_index`: documents that no sync had reached when the server ended go into the cache again.
pub fn fts_init_index(table: &dict_table_t) -> DbResult<()> {
    let fts = table.fts()?;
    if fts.added_table_synced.load(Acquire) {
        return Ok(());
    }
    fts_init_index_low(table, fts, &mut fts.lock.lock())
}

fn fts_init_index_low(table: &dict_table_t, fts: &fts_t, c: &mut fts_cache_data_t) -> DbResult<()> {
    if fts.added_table_synced.load(Acquire) {
        return Ok(());
    }
    let mut start = fts.synced_doc_id.load(Relaxed);
    if start == 0 {
        start = fts_in_own_trx(|trx| fts_cmp_set_sync_doc_id(table, 0, true, trx))?;
        fts.synced_doc_id.store(start, Relaxed);
    }
    let cols = all_columns(table);
    if !table.fts_indexes.is_empty() {
        load_stopword_if_not_init(table, c)?;
    }
    fts_doc_fetch_by_doc_id(
        table,
        start,
        fts_scan_t::GREATER,
        &cols,
        REPEATABLE_READ,
        &mut |doc_id, row| {
            for (index, tokens) in table
                .fts_indexes
                .iter()
                .zip(tokenize_row(&table.fts_indexes, &cols, row))
            {
                if let (Some(i), Some(tokens)) = (c.find(index.id), tokens) {
                    fts_cache_add_doc(c, i, doc_id, tokens);
                    fts.added.fetch_add(1, Relaxed);
                }
            }
            fts.next_doc_id.fetch_max(doc_id + 1, Relaxed);
            Ok(true)
        },
    )?;
    fts.added_table_synced.store(true, Release);
    fts_optimize_add_table(table.id);
    Ok(())
}

/// A word with a node that has to be written, behind the word `after`
fn next_to_write(
    c: &mut fts_cache_data_t,
    i: usize,
    after: &Option<fts_word_key>,
) -> Option<(fts_word_key, fts_node_t)> {
    let from = after.as_ref().map_or(Bound::Unbounded, Bound::Included);
    for (word, nodes) in c.indexes[i]
        .words
        .range_mut::<fts_word_key, _>((from, Bound::Unbounded))
    {
        if let Some(node) = nodes.iter_mut().find(|n| !n.synced) {
            node.synced = true;
            return Some((word.clone(), node.clone()));
        }
    }
    None
}

/// `fts_sync_write_words` of all indexes. With `unlock` others may add documents while a node is written.
fn fts_sync_write_words(
    c: &mut MutexGuard<'_, fts_cache_data_t>,
    table: &dict_table_t,
    unlock: bool,
    trx: &mut trx_t,
) -> DbResult<()> {
    loop {
        let unlock = unlock && c.total_size as u64 <= fts_max_cache_size.load(Relaxed);
        let mut any = false;
        for i in 0..c.indexes.len() {
            let index = c.indexes[i].index.clone();
            let mut aux: [Option<Arc<dict_table_t>>; FTS_NUM_AUX_INDEX] = Default::default();
            let mut after = None;
            while let Some((word, node)) = next_to_write(c, i, &after) {
                any = true;
                let selected = fts_select_index(index.charset, &word.text);
                let table = match &aux[selected] {
                    Some(t) => t.clone(),
                    None => aux[selected]
                        .insert(fts_open_aux(table, &fts_index_suffix(index.id, selected))?)
                        .clone(),
                };
                if unlock {
                    MutexGuard::unlocked(c, || fts_write_node(trx, &table, &word.text, &node))?;
                } else {
                    fts_write_node(trx, &table, &word.text, &node)?;
                }
                after = Some(word);
            }
        }
        if !any {
            return Ok(());
        }
    }
}

/// `fts_sync`: the cache goes into the tables of the indexes. Without `wait` nothing is done if somebody else is at it.
pub fn fts_sync(table: &dict_table_t, unlock_cache: bool, wait: bool) -> DbResult<()> {
    let fts = table.fts()?.clone();
    let mut c = fts.lock.lock();
    while c.in_progress {
        if !wait {
            return Ok(());
        }
        fts.sync_event.wait(&mut c);
    }
    c.in_progress = true;
    let mut trx = trx_t::new();
    let mut done = fts_sync_write_words(&mut c, table, unlock_cache, &mut trx);
    if done.is_ok() {
        // `fts_sync_commit`
        let max = c.max_doc_id;
        done = fts_cmp_set_sync_doc_id(table, max, false, &mut trx).map(|_| ());
    }
    done = match done {
        Ok(()) => {
            let committed = trx.commit_low();
            trx.flush_log();
            fts_cache_clear(&mut c);
            c.n_syncs += 1;
            committed
        }
        Err(e) => {
            // `fts_sync_rollback`
            let nodes = c.indexes.iter_mut().flat_map(|i| i.words.values_mut()).flatten();
            nodes.for_each(|n| n.synced = false);
            fts_log_error(&format!("({e}) during SYNC."));
            trx.rollback().and(Err(e))
        }
    };
    c.in_progress = false;
    fts.added.store(0, Relaxed);
    fts.deleted.store(0, Relaxed);
    fts.sync_event.notify_all();
    done
}

/// `fts_empty_common_tables`: all but the configuration
pub fn fts_empty_common_tables(table: &dict_table_def) -> DbResult<()> {
    fts_in_own_trx(|trx| {
        let mut all = fts_common_tables.iter().filter(|s| **s != FTS_SUFFIX_CONFIG);
        all.try_for_each(|suffix| sys_delete(&*fts_open_aux(table, suffix)?, &[], trx))
    })
}

/// `fts_get_rows_count`
pub fn fts_get_rows_count(table: &dict_table_def, suffix: &str) -> DbResult<usize> {
    fts_in_own_trx(|trx| fts_table_fetch_doc_ids(trx, table, suffix)).map(|ids| ids.len())
}

/// The nodes of a word in the cache: `fts_cache_find_word`
pub fn fts_cache_find_word<'a>(cache: &'a fts_index_cache_t, word: &[u8]) -> &'a [fts_node_t] {
    let key = fts_word_key::new(cache.index.charset, word);
    cache.words.get(&key).map_or(&[], |n| &n[..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_transaction_does_to_documents() {
        let mut trx = trx_t::new();
        trx.start_if_not_started(false).unwrap();
        fts_trx_add_op(&mut trx, 1, 10, INSERT);
        let f = trx.fts_trx.as_mut().unwrap();
        f.laststmt_refresh();
        f.take("s");
        fts_trx_add_op(&mut trx, 1, 10, DELETE);
        fts_trx_add_op(&mut trx, 1, 11, INSERT);
        let rows = |trx: &trx_t| trx.fts_trx.as_ref().unwrap().savepoints.last().unwrap().tables[&1].clone();
        assert_eq!(rows(&trx), BTreeMap::from([(11, INSERT)]));
        trx.fts_trx.as_mut().unwrap().rollback_last_stmt();
        assert_eq!(rows(&trx), BTreeMap::new());
        trx.fts_trx.as_mut().unwrap().rollback("s");
        assert_eq!(rows(&trx), BTreeMap::from([(10, INSERT)]));
        trx.fts_trx = None;
        trx.commit_low().unwrap();
    }

    #[test]
    fn words_of_a_document() {
        let cs = strings::find_by_name(b"utf8mb4_0900_ai_ci").unwrap();
        let index = fts_index_t {
            id: 1,
            name: "k".into(),
            cols: vec![0, 1],
            charset: cs,
            parser: None,
        };
        let mut tokens = fts_tokens_t::new();
        let row: [Option<&[u8]>; 3] = [Some(b"Hello world, hello"), None, Some(b"is WORLD")];
        fts_tokenize_columns(&index, row.into_iter(), &mut tokens);
        let found: Vec<(&[u8], &[u64])> = tokens.iter().map(|(k, v)| (&k.text[..], &v.1[..])).collect();
        assert_eq!(found, [(&b"hello"[..], &[0, 13][..]), (b"world", &[6, 22])]);
    }
}
