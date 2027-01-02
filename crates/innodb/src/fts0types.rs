// Copyright (c) 2007, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/include/fts0types.h, fts0types.ic, fts0vlc.ic, fts0fts.h, fts0priv.h,
// storage/innobase/handler/ha_innodb.cc (innobase_mysql_fts_get_token and the comparisons).
//! Full text: words as their collation compares them, the lists of documents and positions, and what a table keeps in memory.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64};

use parking_lot::{Condvar, Mutex};
use strings::{CharsetInfo, MY_CHAR_L, MY_CHAR_NMR, MY_CHAR_U};

use crate::univ::*;

pub type doc_id_t = u64;
pub const FTS_NULL_DOC_ID: doc_id_t = 0;
pub const FTS_NUM_AUX_INDEX: usize = 6;
pub const FTS_DOC_ID_MAX_STEP: u64 = 65535;
/// `HA_FT_MAXBYTELEN`, `HA_FT_MAXCHARLEN`
pub const FTS_MAX_WORD_LEN: usize = 336;
pub const FTS_MAX_WORD_LEN_IN_CHAR: u64 = 84;
pub const FTS_ILIST_MAX_SIZE: usize = 64 * 1024;
/// Deleted documents from which on the thread optimizes a table by itself
pub const FTS_OPTIMIZE_THRESHOLD: u64 = 10_000_000;

pub const FTS_BOOL: u32 = 1;
pub const FTS_EXPAND: u32 = 4;
pub const FTS_NO_RANKING: u32 = 8;
pub const FTS_PROXIMITY: u32 = 16;
pub const FTS_PHRASE: u32 = 32;
pub const FTS_OPT_RANKING: u32 = 64;

/// `fts_common_tables`
pub const fts_common_tables: [&str; 5] = [
    "being_deleted",
    "being_deleted_cache",
    "config",
    "deleted",
    "deleted_cache",
];
pub const FTS_SUFFIX_CONFIG: &str = fts_common_tables[2];
pub const FTS_SUFFIX_DELETED: &str = fts_common_tables[3];

/// `fts_index_selector`: the first weight of the words in each of the tables of an index
const fts_index_selector: [(u64, &str); FTS_NUM_AUX_INDEX] = [
    (9, "index_1"),
    (65, "index_2"),
    (70, "index_3"),
    (75, "index_4"),
    (80, "index_5"),
    (85, "index_6"),
];

pub fn fts_get_suffix(selected: usize) -> &'static str {
    fts_index_selector[selected].1
}

/// What C++ counts for each thing in memory: the sizes decide when a cache is written down and when a query takes too much.
pub mod size_of {
    pub const RBT_NODE: usize = 40;
    /// `SIZEOF_RBT_CREATE`
    pub const RBT_CREATE: usize = 56 + 2 * RBT_NODE;
    pub const VECTOR: usize = 40;
    pub const NODE: usize = 56;
    pub const TOKENIZER_WORD: usize = 32;
    pub const DOC_STATS: usize = 16;
    pub const RANKING: usize = 32;
    pub const RESULT: usize = 24;
    pub const WORD_FREQ: usize = 48;
    pub const DOC_FREQ: usize = 16;
    pub const MATCH: usize = 24;
    pub const TOKEN: usize = 32;
    pub const WORD: usize = 40;
    pub const ALLOC: usize = 40;
}

/// A word as a key: words that the collation takes for the same are one.
#[derive(Clone)]
pub struct fts_word_key {
    pub cs: &'static CharsetInfo,
    pub text: Box<[u8]>,
}

impl fts_word_key {
    pub fn new(cs: &'static CharsetInfo, text: &[u8]) -> Self {
        fts_word_key { cs, text: text.into() }
    }
}

impl Ord for fts_word_key {
    fn cmp(&self, other: &Self) -> Ordering {
        innobase_fts_text_cmp(self.cs, &self.text, &other.text)
    }
}

impl PartialOrd for fts_word_key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for fts_word_key {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for fts_word_key {}

pub fn innobase_fts_text_cmp(cs: &CharsetInfo, a: &[u8], b: &[u8]) -> Ordering {
    cs.strnncollsp(a, b).cmp(&0)
}

/// `innobase_fts_text_cmp_prefix`: how a word stands to those that begin with `prefix`
pub fn innobase_fts_text_cmp_prefix(cs: &CharsetInfo, prefix: &[u8], word: &[u8]) -> Ordering {
    0.cmp(&cs.strnncoll(word, prefix, true))
}

/// `innobase_fts_nocase_compare`: whether a word of a text is the one that is looked for
pub fn innobase_fts_nocase_compare(cs: &CharsetInfo, wanted: &[u8], word: &[u8]) -> bool {
    let mut word = word.to_vec();
    cs.casedn_str(&mut word);
    innobase_fts_text_cmp(cs, wanted, &word).is_eq()
}

/// `my_binary_compare`
fn my_binary_compare(cs: &CharsetInfo) -> bool {
    cs.state & strings::MY_CS_BINSORT != 0
}

/// `innobase_fts_casedn_str`; a collation that compares bytes keeps the word as it is.
pub fn innobase_fts_casedn(cs: &CharsetInfo, src: &[u8]) -> Vec<u8> {
    let mut s = src.to_vec();
    match cs.casedn_multiply {
        _ if my_binary_compare(cs) => {}
        1 => cs.casedn_str(&mut s),
        _ => cs.casedn(&mut s),
    }
    s
}

pub fn true_word_char(ctype: u8, ch: u8) -> bool {
    ctype & (MY_CHAR_U | MY_CHAR_L | MY_CHAR_NMR) != 0 || ch == b'_'
}

/// `cset->ctype`: how far the next character is, and its kind
pub fn next_char(cs: &CharsetInfo, s: &[u8]) -> (usize, u8) {
    let (mbl, ctype) = cs.mb_ctype(s);
    ((mbl.unsigned_abs() as usize).max(1), ctype)
}

/// `fts_string_t` of a token: where it is in the text, and its characters
#[derive(Clone, Copy, Default, Debug)]
pub struct fts_token_pos {
    pub start: usize,
    pub len: usize,
    pub n_char: u64,
}

/// `innobase_mysql_fts_get_token`: the next word in `s`, and how far the text is read then
pub fn innobase_mysql_fts_get_token(cs: &CharsetInfo, s: &[u8]) -> (usize, fts_token_pos) {
    let mut doc = 0;
    while doc < s.len() {
        let (mbl, ctype) = next_char(cs, &s[doc..]);
        if true_word_char(ctype, s[doc]) {
            break;
        }
        doc += mbl;
    }
    if doc >= s.len() {
        return (doc, fts_token_pos::default());
    }
    let mut token = fts_token_pos {
        start: doc,
        ..Default::default()
    };
    while doc < s.len() {
        let (mbl, ctype) = next_char(cs, &s[doc..]);
        if !true_word_char(ctype, s[doc]) {
            break;
        }
        token.n_char += 1;
        doc += mbl;
    }
    let doc = doc.min(s.len());
    token.len = doc - token.start;
    (doc, token)
}

/// `fts_get_token_size`: the characters of a word
pub fn fts_get_token_size(cs: &CharsetInfo, token: &[u8]) -> u64 {
    let (mut at, mut size) = (0, 0);
    while at < token.len() {
        at += next_char(cs, &token[at..]).0;
        size += 1;
    }
    size
}

/// `my_mbcharlen_ptr`: the length of a character by its first byte, or its first two; 0 if it is none
pub fn mbcharlen_ptr(cs: &CharsetInfo, s: &[u8]) -> usize {
    match cs.mbcharlen(u32::from(s[0])) {
        0 => cs.ismbchar(s),
        n => n as usize,
    }
}

fn fts_is_charset_cjk(cs: &CharsetInfo) -> bool {
    matches!(
        cs.m_coll_name,
        "gb2312_chinese_ci"
            | "gbk_chinese_ci"
            | "big5_chinese_ci"
            | "gb18030_chinese_ci"
            | "ujis_japanese_ci"
            | "sjis_japanese_ci"
            | "cp932_japanese_ci"
            | "eucjpms_japanese_ci"
            | "euckr_korean_ci"
    )
}

/// `innobase_strnxfrm`
fn innobase_strnxfrm(cs: &CharsetInfo, s: &[u8]) -> u64 {
    if s.is_empty() {
        return 0;
    }
    let mut two = [0; 2];
    cs.strnxfrm(&mut two, 2, s, 0);
    match u64::from(u16::from_be_bytes(two)) {
        value if value > 255 => value / 256,
        value => value,
    }
}

/// `fts_select_index`: which of the tables of an index has the word
pub fn fts_select_index(cs: &CharsetInfo, s: &[u8]) -> usize {
    if fts_is_charset_cjk(cs) {
        if s.is_empty() {
            return 0;
        }
        let (mut nr1, mut nr2) = (1, 4);
        cs.hash_sort(&s[..mbcharlen_ptr(cs, s).min(s.len())], &mut nr1, &mut nr2);
        return (nr1 % FTS_NUM_AUX_INDEX as u64) as usize;
    }
    let value = innobase_strnxfrm(cs, s);
    fts_index_selector
        .iter()
        .rposition(|(first, _)| *first <= value)
        .unwrap_or(0)
}

/// `fts_get_encoded_len`
pub fn fts_get_encoded_len(val: u64) -> usize {
    (64 - val.leading_zeros() as usize).div_ceil(7).max(1)
}

/// `fts_encode_int`: seven bits in each byte, the last one marked
pub fn fts_encode_int(val: u64, out: &mut Vec<u8>) {
    for i in (1..fts_get_encoded_len(val)).rev() {
        out.push((val >> (7 * i)) as u8 & 0x7f);
    }
    out.push(val as u8 | 0x80);
}

/// `fts_decode_vlc`
pub fn fts_decode_vlc(s: &[u8], at: &mut usize) -> u64 {
    let mut val = 0;
    while let Some(&b) = s.get(*at) {
        *at += 1;
        val = val << 7 | u64::from(b & 0x7f);
        if b & 0x80 != 0 {
            break;
        }
    }
    val
}

/// `fts_node_t`: some of the documents with a word. For each the distance from the one before, the distances between the positions, 0.
#[derive(Clone, Default, Debug)]
pub struct fts_node_t {
    pub first_doc_id: doc_id_t,
    pub last_doc_id: doc_id_t,
    pub ilist: Vec<u8>,
    pub doc_count: u32,
    /// `ilist_size_alloc`, which counts for the size of the cache
    pub alloc: usize,
    /// It is in the tables of the index, or on its way there.
    pub synced: bool,
}

impl fts_node_t {
    /// `fts_cache_node_add_positions`. By how much the memory of the list has grown.
    pub fn add_positions(&mut self, doc_id: doc_id_t, positions: &[u64]) -> isize {
        let old = self.ilist.len();
        let delta = doc_id.wrapping_sub(self.last_doc_id);
        let mut enc = Vec::with_capacity(16);
        fts_encode_int(delta, &mut enc);
        let mut last = 0;
        for &pos in positions {
            fts_encode_int(pos.wrapping_sub(last), &mut enc);
            last = pos;
        }
        enc.push(0);
        let mut grown = 0;
        if self.alloc - old < enc.len() {
            let new = match old + enc.len() {
                ..16 => 16,
                16..32 => 32,
                32..48 => 48,
                n => (1.2 * n as f64) as usize,
            };
            self.alloc = new;
            grown = new as isize - old as isize;
        }
        self.ilist.extend_from_slice(&enc);
        if self.first_doc_id == FTS_NULL_DOC_ID {
            self.first_doc_id = doc_id;
        }
        self.last_doc_id = doc_id;
        self.doc_count += 1;
        grown
    }
}

/// `fts_index_cache_t`: the documents of one index that are not in its tables yet
pub struct fts_index_cache_t {
    pub index: std::sync::Arc<fts_index_t>,
    pub words: BTreeMap<fts_word_key, Vec<fts_node_t>>,
    /// `doc_stats`: how many words each document has
    pub doc_stats: Vec<(doc_id_t, usize)>,
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum fts_stopword_status {
    #[default]
    NOT_INIT,
    OFF,
    FROM_DEFAULT,
    USER_TABLE,
}

/// `fts_stopword_t`
#[derive(Clone, Default)]
pub struct fts_stopword_t {
    pub status: fts_stopword_status,
    pub words: Option<(&'static CharsetInfo, std::collections::BTreeSet<fts_word_key>)>,
}

impl fts_stopword_t {
    pub fn contains(&self, word: &[u8]) -> bool {
        let has = |(cs, words): &(&'static CharsetInfo, std::collections::BTreeSet<fts_word_key>)| {
            !words.is_empty() && words.contains(&fts_word_key::new(cs, word))
        };
        self.words.as_ref().is_some_and(has)
    }
}

/// What the lock of the cache guards
#[derive(Default)]
pub struct fts_cache_data_t {
    pub indexes: Vec<fts_index_cache_t>,
    pub total_size: usize,
    pub total_size_before_sync: usize,
    pub stopword_info: fts_stopword_t,
    /// `fts_sync_t`: somebody writes the cache down, and the greatest document in it
    pub in_progress: bool,
    pub max_doc_id: doc_id_t,
    /// The cache is empty again, and what was in it is not committed yet.
    pub data_missing: bool,
    /// How often that has happened
    pub n_syncs: u64,
}

impl fts_cache_data_t {
    pub fn find(&self, index_id: index_id_t) -> Option<usize> {
        self.indexes.iter().position(|i| i.index.id == index_id)
    }
}

/// `fts_t` and `fts_cache_t`: what a table with FULLTEXT indexes keeps in memory. Versions of the table made by DDL share it.
#[derive(Default)]
pub struct fts_t {
    pub lock: Mutex<fts_cache_data_t>,
    pub sync_event: Condvar,
    pub doc_id_lock: Mutex<()>,
    pub next_doc_id: AtomicU64,
    pub synced_doc_id: AtomicU64,
    pub first_doc_id: AtomicU64,
    pub added: AtomicU64,
    pub deleted: AtomicU64,
    /// `ADDED_TABLE_SYNCED`: the documents that no sync had reached when the server ended are in the cache again.
    pub added_table_synced: AtomicBool,
    /// An in-place rebuild fills the table: its indexes are built when all rows are there.
    pub is_rebuild: AtomicBool,
    /// The numbers of the auxiliary tables by what comes after the number of the table in their names
    pub aux: Mutex<HashMap<String, table_id_t>>,
}

impl std::fmt::Debug for fts_t {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("fts_t")
    }
}

/// `st_mysql_ftparser`: who takes the words from a text, if that is not InnoDB itself
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum fts_parser_t {
    Ngram,
}

/// A FULLTEXT index: a `dict_index_t` of the type `DICT_FTS`, which has no tree of its own
#[derive(Clone, Debug)]
pub struct fts_index_t {
    pub id: index_id_t,
    pub name: String,
    /// The columns of the table
    pub cols: Vec<usize>,
    /// `fts_index_get_charset`
    pub charset: &'static CharsetInfo,
    pub parser: Option<fts_parser_t>,
}

impl fts_index_t {
    pub fn is_ngram(&self) -> bool {
        self.parser == Some(fts_parser_t::Ngram)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_lists() {
        for v in [0, 1, 127, 128, 16383, 16384, u64::from(u32::MAX), u64::MAX] {
            let mut b = Vec::new();
            fts_encode_int(v, &mut b);
            assert_eq!(b.len(), fts_get_encoded_len(v));
            let mut at = 0;
            assert_eq!((fts_decode_vlc(&b, &mut at), at), (v, b.len()));
        }
        // As MySQL 9.7.4 has written it: documents 2 and 3, each with the word at 0 and at 6.
        let mut n = fts_node_t::default();
        assert_eq!(n.add_positions(2, &[0, 6]), 16);
        assert_eq!(n.add_positions(3, &[0, 6]), 0);
        assert_eq!(n.ilist, [0x82, 0x80, 0x86, 0, 0x81, 0x80, 0x86, 0]);
        assert_eq!((n.first_doc_id, n.last_doc_id, n.doc_count), (2, 3, 2));
    }

    #[test]
    fn words_and_their_tables() {
        let cs = strings::find_by_name(b"utf8mb4_0900_ai_ci").unwrap();
        let text = "  Héllo, wörld_1".as_bytes();
        let (read, t) = innobase_mysql_fts_get_token(cs, text);
        assert_eq!((&text[t.start..read], t.n_char), ("Héllo".as_bytes(), 5));
        let (_, t) = innobase_mysql_fts_get_token(cs, &text[read..]);
        assert_eq!(t.n_char, 7);
        let latin1 = strings::find_by_name(b"latin1_swedish_ci").unwrap();
        let of = |w: &[u8]| fts_select_index(latin1, w);
        assert_eq!([of(b"apple"), of(b"fish"), of(b"zoo"), of(b"1")], [1, 2, 5, 0]);
        let (a, b) = (fts_word_key::new(cs, b"Word"), fts_word_key::new(cs, b"word"));
        assert!(a == b);
        assert!(innobase_fts_text_cmp_prefix(cs, b"wo", b"word").is_eq());
    }
}
