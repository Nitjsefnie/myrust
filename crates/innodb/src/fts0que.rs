// Copyright (c) 2007, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/fts/fts0que.cc.
//! Searches: the documents that a query finds, and their ranks.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use strings::CharsetInfo;

use crate::db0err::*;
use crate::dict0mem::*;
use crate::fts0ast::*;
use crate::fts0fts::*;
use crate::fts0opt::*;
use crate::fts0plugin::*;
use crate::fts0sql::*;
use crate::fts0types::*;
use crate::trx0trx::*;
use fts_ast_kind::*;
use fts_ast_oper_t::*;

/// `MAX_PROXIMITY_ITEM`, `FTS_MAX_NESTED_EXP`, `RANKING_WORDS_INIT_LEN`
const MAX_PROXIMITY_ITEM: usize = 128;
const FTS_MAX_NESTED_EXP: usize = 31;
const RANKING_WORDS_INIT_LEN: usize = 4;
/// What ends the positions of a match
const END: u64 = u64::MAX;

/// `fts_ranking_t`
struct fts_ranking_t {
    rank: f32,
    /// The words of the query that are in the document, a bit for each. `None`: they have gone to the intersection.
    words: Option<Vec<u8>>,
}

type Rankings = BTreeMap<doc_id_t, fts_ranking_t>;

/// `fts_word_freq_t`
#[derive(Default)]
struct fts_word_freq_t {
    /// How often the word is in each document
    doc_freqs: BTreeMap<doc_id_t, u64>,
    doc_count: u64,
    idf: f64,
}

/// `fts_match_t`
struct fts_match_t {
    doc_id: doc_id_t,
    positions: Vec<u64>,
}

/// `fts_result_t`
#[derive(Default)]
pub struct fts_result_t {
    pub rankings_by_id: Option<BTreeMap<doc_id_t, f32>>,
    /// In the order of `fts_query_compare_rank`: the best first, and of the same rank the oldest
    pub rankings_by_rank: Vec<(doc_id_t, f32)>,
    /// The one that was read last
    pub current: Option<usize>,
    /// The query is not one of the grammar (`ftserror`): the text of `ER_PARSE_ERROR`.
    pub parse_error: Option<String>,
}

impl fts_result_t {
    /// `fts_query_sort_result_on_rank`
    pub fn sort_on_rank(&mut self) {
        let all = self.rankings_by_id.iter().flatten();
        self.rankings_by_rank = all.map(|(id, rank)| (*id, *rank)).collect();
        self.rankings_by_rank.sort_by(|a, b| b.1.total_cmp(&a.1));
        self.current = None;
    }

    /// `fts_retrieve_ranking`
    pub fn retrieve_ranking(&self, doc_id: doc_id_t) -> f32 {
        let all = self.rankings_by_id.as_ref();
        all.and_then(|r| r.get(&doc_id)).copied().unwrap_or(0.0)
    }
}

/// `fts_query_t`
struct fts_query_t<'a> {
    trx: trx_t,
    table: &'a dict_table_t,
    fts: Arc<fts_t>,
    index: &'a fts_index_t,
    is_interrupted: &'a dyn Fn() -> bool,
    ast: fts_ast_t,
    total_size: usize,
    deleted: Vec<doc_id_t>,
    cur_node: node_id,
    word_map: BTreeMap<fts_word_key, usize>,
    word_vector: Vec<Box<[u8]>>,
    doc_ids: Rankings,
    intersection: Option<Rankings>,
    oper: fts_ast_oper_t,
    collect_positions: bool,
    flags: u32,
    distance: Option<u64>,
    /// `lower_doc_id`, `upper_doc_id`; 0: no limit
    doc_range: (doc_id_t, doc_id_t),
    matched: Vec<fts_match_t>,
    word_freqs: BTreeMap<fts_word_key, fts_word_freq_t>,
    wildcard_words: Option<BTreeSet<fts_word_key>>,
    multi_exist: bool,
    limit: Option<u64>,
    n_docs: u64,
    nested_exp_count: usize,
}

impl fts_query_t<'_> {
    fn cs(&self) -> &'static CharsetInfo {
        self.index.charset
    }

    fn key(&self, word: &[u8]) -> fts_word_key {
        fts_word_key::new(self.cs(), word)
    }

    fn is_deleted(&self, doc_id: doc_id_t) -> bool {
        is_deleted(&self.deleted, doc_id)
    }

    fn check_size(&self) -> DbResult<()> {
        match self.total_size as u64 > fts_result_cache_limit.load(Relaxed) {
            true => Err(dberr_t::DB_FTS_EXCEED_RESULT_CACHE_LIMIT),
            false => Ok(()),
        }
    }

    /// `fts_query_add_word_freq`
    fn add_word_freq(&mut self, word: &[u8]) {
        let key = self.key(word);
        let size = &mut self.total_size;
        self.word_freqs.entry(key).or_insert_with(|| {
            *size += word.len() + size_of::RBT_CREATE + size_of::RBT_NODE + size_of::WORD_FREQ;
            fts_word_freq_t::default()
        });
    }

    /// `fts_query_union_doc_id`
    fn union_doc_id(&mut self, doc_id: doc_id_t, rank: f32) {
        if !self.is_deleted(doc_id) && !self.doc_ids.contains_key(&doc_id) {
            let words = Some(vec![0; RANKING_WORDS_INIT_LEN]);
            self.doc_ids.insert(doc_id, fts_ranking_t { rank, words });
            self.total_size += size_of::RBT_NODE + size_of::RANKING + RANKING_WORDS_INIT_LEN;
        }
    }

    /// `fts_query_remove_doc_id`
    fn remove_doc_id(&mut self, doc_id: doc_id_t) {
        if !self.is_deleted(doc_id) && self.doc_ids.remove(&doc_id).is_some() {
            self.total_size -= size_of::RBT_NODE + size_of::RANKING;
        }
    }

    /// `fts_query_change_ranking`
    fn change_ranking(&mut self, doc_id: doc_id_t, downgrade: bool) {
        if !self.is_deleted(doc_id)
            && let Some(r) = self.doc_ids.get_mut(&doc_id)
        {
            r.rank = (r.rank + if downgrade { -1.0 } else { 1.0 }).clamp(-1.0, 1.0);
        }
    }

    /// `fts_query_intersect_doc_id`
    fn intersect_doc_id(&mut self, doc_id: doc_id_t, mut rank: f32) {
        if self.is_deleted(doc_id) {
            return;
        }
        let Some(intersection) = &mut self.intersection else {
            return;
        };
        let words = match self.doc_ids.get_mut(&doc_id) {
            None if self.multi_exist => return,
            None => None,
            Some(r) => {
                if r.words.is_none() {
                    return;
                }
                rank = (rank + r.rank).clamp(-1.0, 1.0);
                Some(&mut r.words)
            }
        };
        if let std::collections::btree_map::Entry::Vacant(e) = intersection.entry(doc_id) {
            let words = match words {
                Some(words) => words.take(),
                None => {
                    self.total_size += RANKING_WORDS_INIT_LEN;
                    Some(vec![0; RANKING_WORDS_INIT_LEN])
                }
            };
            e.insert(fts_ranking_t { rank, words });
            self.total_size += size_of::RBT_NODE + size_of::RANKING;
        }
    }

    /// `fts_query_free_doc_ids`, of which only the size matters
    fn free_doc_ids(&mut self, doc_ids: Rankings) {
        self.total_size -= doc_ids.len() * (size_of::RBT_NODE + size_of::RANKING) + size_of::RBT_CREATE;
    }

    fn new_intersection(&mut self) {
        self.intersection = Some(Rankings::new());
        self.total_size += size_of::RBT_CREATE;
    }

    fn take_intersection(&mut self) {
        if let Some(i) = self.intersection.take() {
            let old = std::mem::replace(&mut self.doc_ids, i);
            self.free_doc_ids(old);
        }
    }

    /// `fts_query_add_word_to_document`, `fts_ranking_words_add`
    fn add_word_to_document(&mut self, doc_id: doc_id_t, word: &[u8]) {
        if self.flags == FTS_OPT_RANKING {
            return;
        }
        let key = self.key(word);
        let in_intersection = self.intersection.as_mut().and_then(|i| i.get_mut(&doc_id));
        let ranking = match in_intersection {
            Some(r) => Some(r),
            None => self.doc_ids.get_mut(&doc_id),
        };
        let Some(ranking) = ranking else { return };
        let (map, vector) = (&mut self.word_map, &mut self.word_vector);
        let pos = *map.entry(key).or_insert_with(|| {
            vector.push(word.into());
            vector.len() - 1
        });
        if let Some(words) = &mut ranking.words {
            if words.len() <= pos / 8 {
                words.resize((pos / 8 + 1).next_power_of_two(), 0);
            }
            words[pos / 8] |= 1 << (pos % 8);
        }
    }

    /// `fts_query_process_doc_id`
    fn process_doc_id(&mut self, doc_id: doc_id_t, rank: f32) -> DbResult<()> {
        if self.flags == FTS_OPT_RANKING {
            return Ok(());
        }
        match self.oper {
            FTS_NONE => self.union_doc_id(doc_id, rank),
            FTS_EXIST => self.intersect_doc_id(doc_id, rank),
            FTS_IGNORE => self.remove_doc_id(doc_id),
            FTS_NEGATE => self.change_ranking(doc_id, true),
            FTS_DECR_RATING | FTS_INCR_RATING => {
                self.union_doc_id(doc_id, rank);
                self.change_ranking(doc_id, self.oper == FTS_DECR_RATING);
            }
            FTS_IGNORE_SKIP | FTS_EXIST_SKIP => {}
        }
        self.check_size()
    }

    /// `fts_query_filter_doc_ids`: the documents of a node, which has the word `word` of the query
    fn filter_doc_ids(&mut self, word: &[u8], node: &fts_node_t, calc_doc_count: bool) -> DbResult<()> {
        if self.limit.is_some_and(|l| self.n_docs >= l) {
            return Ok(());
        }
        let key = self.key(word);
        let (mut at, mut doc_id) = (0, 0u64);
        while at < node.ilist.len() {
            doc_id = doc_id.wrapping_add(fts_decode_vlc(&node.ilist, &mut at));
            let (mut freq, mut last_pos) = (0, 0u64);
            let mut positions = Vec::new();
            while node.ilist.get(at).is_some_and(|b| *b != 0) {
                last_pos = last_pos.wrapping_add(fts_decode_vlc(&node.ilist, &mut at));
                if self.collect_positions {
                    positions.push(last_pos);
                }
                freq += 1;
            }
            at += 1;
            if self.collect_positions {
                positions.push(END);
                self.matched.push(fts_match_t { doc_id, positions });
                self.total_size += size_of::MATCH + size_of::VECTOR + 8 * 64;
            }
            let word_freq = self.word_freqs.get_mut(&key).ok_or(dberr_t::DB_ERROR)?;
            word_freq.doc_count += u64::from(calc_doc_count);
            let size = &mut self.total_size;
            let doc_freq = word_freq.doc_freqs.entry(doc_id).or_insert_with(|| {
                *size += size_of::RBT_NODE + size_of::DOC_FREQ;
                0
            });
            if *doc_freq == 0 {
                *doc_freq = freq;
            }
            if !self.collect_positions {
                // Whether it has become too much is asked below.
                let _ = self.process_doc_id(doc_id, 0.0);
                self.add_word_to_document(doc_id, word);
            }
            if let Some(limit) = self.limit {
                self.n_docs += 1;
                if limit <= self.n_docs {
                    break;
                }
            }
        }
        self.check_size()?;
        self.n_docs = 0;
        Ok(())
    }

    fn is_out_of_range(&self, node: &fts_node_t) -> bool {
        let (lower, upper) = self.doc_range;
        self.oper == FTS_EXIST && (upper > 0 && node.first_doc_id > upper || lower > 0 && node.last_doc_id < lower)
    }

    fn cur_wildcard(&self) -> Option<&[u8]> {
        match &self.ast.nodes[self.cur_node].kind {
            TERM(t, true) => Some(t),
            _ => None,
        }
    }

    /// `fts_query_cache`, `fts_cache_find_wildcard`: what the cache has of a word. `any_flags`: also in a phrase
    fn query_cache(&mut self, token: &[u8]) -> DbResult<()> {
        let fts = self.fts.clone();
        let c = fts.lock.lock();
        let cache = &c.indexes[c.find(self.index.id).ok_or(dberr_t::DB_ERROR)?];
        let in_phrase = self.flags == FTS_PROXIMITY || self.flags == FTS_PHRASE;
        if self.cur_wildcard().is_none() || in_phrase && self.oper != FTS_EXIST {
            for node in fts_cache_find_word(cache, token) {
                if !self.is_out_of_range(node) {
                    self.filter_doc_ids(token, node, true)?;
                }
            }
            return Ok(());
        }
        let prefix = token.strip_suffix(b"%").unwrap_or(token);
        let has_prefix = |w: &fts_word_key| innobase_fts_text_cmp_prefix(w.cs, prefix, &w.text).is_eq();
        for (_, nodes) in cache.words.range(self.key(prefix)..).take_while(|(w, _)| has_prefix(w)) {
            for node in nodes {
                self.filter_doc_ids(prefix, node, true)?;
            }
        }
        Ok(())
    }

    /// `fts_index_fetch_nodes` with `fts_query_index_fetch_nodes` and `fts_query_read_node`
    fn query_tables(&mut self, token: &[u8]) -> DbResult<()> {
        let mut trx = std::mem::take(&mut self.trx);
        let (table, index) = (self.table, self.index);
        let mut error = Ok(());
        let done = fts_index_fetch_nodes(&mut trx, table, index, token, &mut |word, node| {
            let term = self.cur_wildcard().unwrap_or(word).to_vec();
            let freq = self.word_freqs.get_mut(&fts_word_key::new(index.charset, &term));
            freq.ok_or(dberr_t::DB_ERROR)?.doc_count += u64::from(node.doc_count);
            if !self.is_out_of_range(&node) {
                error = self.filter_doc_ids(&term, &node, false);
            }
            Ok(error.is_ok())
        });
        self.trx = trx;
        done.and(error)
    }

    /// `fts_query_execute`: `fts_query_union`, `fts_query_intersect`, `fts_query_difference`
    fn execute(&mut self, token: &[u8]) -> DbResult<()> {
        match self.oper {
            FTS_EXIST => {
                if self.doc_ids.is_empty() && self.multi_exist {
                    return Ok(());
                }
                self.new_intersection();
                let ends = (self.doc_ids.first_key_value(), self.doc_ids.last_key_value());
                self.doc_range = match ends {
                    (Some((a, _)), Some((b, _))) if self.multi_exist => (*a, *b),
                    _ => (0, 0),
                };
                self.query_cache(token)?;
                self.query_tables(token)?;
                self.take_intersection();
                Ok(())
            }
            FTS_IGNORE if self.doc_ids.is_empty() => Ok(()),
            _ if token.is_empty() => Ok(()),
            _ => {
                self.query_cache(token)?;
                self.query_tables(token)
            }
        }
    }

    /// `fts_query_phrase_split`: the words of a phrase that are looked for, and all from the first of them on
    fn phrase_split(&mut self, node: node_id) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
        let cs = self.cs();
        let words: Vec<(Vec<u8>, u64)> = match &self.ast.nodes[node].kind {
            TEXT(text, _) => {
                let mut at = 0;
                let mut words = Vec::new();
                while at < text.len() {
                    let (read, t) = innobase_mysql_fts_get_token(cs, &text[at..]);
                    words.push((text[at + t.start..at + t.start + t.len].to_vec(), t.n_char));
                    at += read.max(1);
                }
                words
            }
            PARSER_PHRASE_LIST(l) => l
                .iter()
                .filter_map(|&n| match &self.ast.nodes[n].kind {
                    TERM(t, _) => Some((t.clone(), fts_get_token_size(cs, t))),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        let (mut tokens, mut orig_tokens) = (Vec::new(), Vec::new());
        for (word, n_char) in words.into_iter().filter(|w| w.1 != 0) {
            let fts = self.fts.clone();
            let c = fts.lock.lock();
            if fts_check_token(&word, n_char, Some(&c.stopword_info), self.index.is_ngram(), cs) {
                self.add_word_freq(&word);
                tokens.push(word.clone());
            }
            if !tokens.is_empty() {
                orig_tokens.push(word);
            }
        }
        (tokens, orig_tokens)
    }

    /// `fts_query_multi_word_search`: a phrase, or words near each other
    fn multi_word_search(&mut self, node: node_id) -> DbResult<()> {
        self.flags = match self.distance {
            Some(d) if d > 0 => FTS_PROXIMITY,
            _ => FTS_PHRASE,
        };
        let (tokens, orig_tokens) = self.phrase_split(node);
        if tokens.len() > MAX_PROXIMITY_ITEM {
            return Err(dberr_t::DB_FTS_TOO_MANY_WORDS_IN_PHRASE);
        }
        let mut match_array = Vec::new();
        for token in &tokens {
            self.matched = Vec::new();
            self.query_tables(token)?;
            self.query_cache(token)?;
            let matched = std::mem::take(&mut self.matched);
            if matched.is_empty() {
                return Ok(());
            }
            match_array.push(matched);
        }
        let Some(first) = match_array.first() else {
            return Ok(());
        };
        if orig_tokens.len() == 1 {
            let ids: Vec<_> = first.iter().map(|m| m.doc_id).collect();
            for id in ids {
                self.process_doc_id(id, 0.0)?;
                self.add_word_to_document(id, &tokens[0]);
            }
            return Ok(());
        }
        // `fts_search_docs_containing_all_tokens`
        let mut at = vec![0; match_array.len()];
        'docs: for (n, m0) in match_array[0].iter().enumerate() {
            at[0] = n;
            for j in 1..match_array.len() {
                let list = &match_array[j];
                while at[j] < list.len() && m0.doc_id > list[at[j]].doc_id {
                    at[j] += 1;
                }
                if at[j] == list.len() {
                    return Ok(());
                }
                if m0.doc_id < list[at[j]].doc_id {
                    continue 'docs;
                }
            }
            let found = if self.flags & FTS_PHRASE != 0 {
                self.match_document(m0, &orig_tokens)?
            } else {
                let positions: Vec<&[u64]> = at.iter().zip(&match_array).map(|(&a, l)| &l[a].positions[..]).collect();
                let ranges = fts_proximity_get_positions(&positions);
                !ranges.is_empty() && self.is_in_proximity_range(m0.doc_id, &ranges)?
            };
            if found {
                self.process_doc_id(m0.doc_id, 0.0)?;
                for token in &tokens {
                    self.add_word_to_document(m0.doc_id, token);
                }
            }
        }
        Ok(())
    }

    fn fetch_doc(&self, doc_id: doc_id_t, f: &mut dyn FnMut(&[Option<Vec<u8>>])) -> DbResult<()> {
        let (how, level) = (fts_scan_t::EQUAL, REPEATABLE_READ);
        fts_doc_fetch_by_doc_id(self.table, doc_id, how, &self.index.cols, level, &mut |_, row| {
            f(row);
            Ok(true)
        })
    }

    /// `fts_query_match_document`, `fts_query_fetch_document`: whether the words of the phrase follow each other in the text
    fn match_document(&self, m: &fts_match_t, tokens: &[Vec<u8>]) -> DbResult<bool> {
        let mut found = false;
        self.fetch_doc(m.doc_id, &mut |row| {
            let mut prev_len = 0;
            for text in row.iter().flatten().filter(|t| !t.is_empty()) {
                found = self.match_phrase(text, prev_len, &m.positions, tokens);
                if found {
                    break;
                }
                prev_len += text.len() as u64 + 1;
            }
        })?;
        Ok(found)
    }

    /// `fts_query_match_phrase`
    fn match_phrase(&self, text: &[u8], prev_len: u64, positions: &[u64], tokens: &[Vec<u8>]) -> bool {
        let cs = self.cs();
        for &pos in positions.iter().take_while(|p| **p != END).filter(|p| **p >= prev_len) {
            let ptr = (pos - prev_len) as usize;
            if ptr >= text.len() {
                return false;
            }
            if let Some(parser) = self.index.parser {
                // `fts_query_match_phrase_add_word_for_parser`
                let mut i = 0;
                fts_parser_parse(
                    parser,
                    cs,
                    &text[ptr..],
                    ftparser_mode::WITH_STOPWORDS,
                    &mut |word, _| {
                        let same = i < tokens.len() && innobase_fts_nocase_compare(cs, &tokens[i], word);
                        i += usize::from(same);
                        !same || i == tokens.len()
                    },
                );
                if i == tokens.len() {
                    return true;
                }
                continue;
            }
            let (read, t) = innobase_mysql_fts_get_token(cs, &text[ptr..]);
            if t.len == 0 {
                return false;
            }
            if innobase_fts_nocase_compare(cs, &tokens[0], &text[ptr + t.start..ptr + t.start + t.len])
                && (tokens.len() == 1 || self.match_phrase_terms(&text[ptr + read..], tokens))
            {
                return true;
            }
        }
        false
    }

    /// `fts_query_match_phrase_terms`: the words behind the first
    fn match_phrase_terms(&self, text: &[u8], tokens: &[Vec<u8>]) -> bool {
        let (mut at, mut i) = (0, 1);
        while at < text.len() && i < tokens.len() {
            let (read, t) = innobase_mysql_fts_get_token(self.cs(), &text[at..]);
            if t.len > 0 {
                let word = &text[at + t.start..at + t.start + t.len];
                if !innobase_fts_nocase_compare(self.cs(), &tokens[i], word) {
                    return false;
                }
                i += 1;
            }
            at += read;
        }
        i == tokens.len()
    }

    /// `fts_query_is_in_proximity_range`, `fts_proximity_is_word_in_range`
    fn is_in_proximity_range(&self, doc_id: doc_id_t, ranges: &[(u64, u64)]) -> DbResult<bool> {
        let distance = self.distance.unwrap_or(0);
        let mut found = false;
        self.fetch_doc(doc_id, &mut |row| {
            let mut doc = Vec::new();
            for text in row.iter().flatten() {
                if !text.is_empty() {
                    doc.extend_from_slice(text);
                    doc.push(0);
                }
            }
            found = ranges.iter().any(|&(min, max)| {
                let (mut cur, mut n_word) = (min, 0);
                while cur <= max && n_word <= distance {
                    let rest = doc.get(cur as usize..).unwrap_or_default();
                    let (len, t) = innobase_mysql_fts_get_token(self.cs(), rest);
                    if len == 0 {
                        break;
                    }
                    cur += len as u64;
                    n_word += u64::from(t.n_char > 0);
                }
                n_word > 0 && n_word <= distance
            });
        })?;
        Ok(found)
    }

    /// `fts_ast_visit_sub_exp`, `fts_merge_doc_ids`
    fn visit_sub_exp(&mut self, node: node_id) -> DbResult<()> {
        if self.nested_exp_count > FTS_MAX_NESTED_EXP {
            return Err(dberr_t::DB_FTS_TOO_MANY_NESTED_EXP);
        }
        self.nested_exp_count += 1;
        let (cur_oper, multi_exist) = (self.oper, std::mem::take(&mut self.multi_exist));
        let parent = std::mem::take(&mut self.doc_ids);
        self.total_size += size_of::RBT_CREATE;
        let mut will_be_ignored = false;
        let done = fts_ast_visit(FTS_NONE, node, self, &mut will_be_ignored);
        (self.multi_exist, self.oper) = (multi_exist, cur_oper);
        let sub = std::mem::replace(&mut self.doc_ids, parent);
        done?;
        if self.oper == FTS_EXIST {
            self.new_intersection();
        }
        for (&doc_id, ranking) in &sub {
            self.process_doc_id(doc_id, ranking.rank)?;
            let words = ranking.words.iter().flatten().enumerate();
            let bits = words.flat_map(|(i, b)| (0..8).filter(move |n| b >> n & 1 != 0).map(move |n| 8 * i + n));
            for pos in bits {
                let word = self.word_vector[pos].clone();
                self.add_word_to_document(doc_id, &word);
            }
        }
        if self.oper == FTS_EXIST {
            self.take_intersection();
        }
        self.free_doc_ids(sub);
        Ok(())
    }

    /// `fts_expand_query`: looks for the words of the documents that were found, too.
    fn expand(&mut self) -> DbResult<()> {
        if self.doc_ids.is_empty() {
            return Ok(());
        }
        self.total_size += size_of::RBT_CREATE;
        let index = self.index;
        let mut tokens = fts_tokens_t::new();
        for doc_id in self.doc_ids.keys().copied().collect::<Vec<_>>() {
            let before = tokens.len();
            self.fetch_doc(doc_id, &mut |row| {
                fts_tokenize_columns(index, row.iter().map(Option::as_deref), &mut tokens);
            })?;
            let size = size_of::RBT_NODE + size_of::TOKEN + size_of::VECTOR + 8 * 32;
            self.total_size += (tokens.len() - before) * size;
            self.check_size()?;
        }
        for word in &self.word_vector {
            let key = fts_word_key::new(index.charset, word);
            if self.wildcard_words.as_ref().is_some_and(|w| w.contains(&key)) {
                tokens.retain(|t, _| innobase_fts_text_cmp_prefix(t.cs, word, &t.text).is_ne());
            } else {
                tokens.remove(&key);
            }
        }
        for token in tokens.keys().filter(|t| !t.text.ends_with(b"%")) {
            self.add_word_freq(&token.text);
            self.query_cache(&token.text)?;
            self.query_tables(&token.text)?;
        }
        Ok(())
    }

    /// `fts_query_calculate_idf`
    fn calculate_idf(&mut self, total_docs: u64) {
        for f in self.word_freqs.values_mut().filter(|f| f.doc_count > 0) {
            f.idf = match total_docs == f.doc_count {
                true => 1.0001f64.log10(),
                false => (total_docs as f64 / f.doc_count as f64).log10(),
            };
        }
    }

    /// `fts_query_prepare_result`
    fn get_result(&mut self, total_docs: u64) -> DbResult<fts_result_t> {
        let mut out = BTreeMap::new();
        if self.flags == FTS_OPT_RANKING {
            self.total_size += size_of::RESULT + size_of::RBT_CREATE;
            let Some((key, mut f)) = self.word_freqs.pop_first() else {
                return Ok(fts_result_t::default());
            };
            for (&doc_id, &freq) in &f.doc_freqs {
                if self.is_deleted(doc_id) {
                    f.doc_count = f.doc_count.wrapping_sub(1);
                    continue;
                }
                out.insert(doc_id, freq as f32);
                self.total_size += size_of::RBT_NODE + size_of::RANKING;
                self.check_size()?;
            }
            self.word_freqs.insert(key, f);
            self.calculate_idf(total_docs);
            let idf = self.word_freqs.values().next().map_or(0.0, |f| f.idf);
            out.values_mut()
                .for_each(|r: &mut f32| *r = (f64::from(*r) * idf * idf) as f32);
        } else if self.doc_ids.is_empty() {
            return Ok(fts_result_t::default());
        }
        for (doc_id, ranking) in std::mem::take(&mut self.doc_ids) {
            // `fts_query_calculate_ranking`
            let mut rank = ranking.rank;
            for (i, b) in ranking.words.iter().flatten().enumerate() {
                for n in (0..8).filter(|n| b >> n & 1 != 0) {
                    let word = &self.word_vector[8 * i + n];
                    if let Some(f) = self.word_freqs.get(&fts_word_key::new(self.cs(), word)) {
                        let freq = f.doc_freqs.get(&doc_id).copied().unwrap_or(0);
                        rank += (freq as f64 * f.idf * f.idf) as f32;
                    }
                }
            }
            out.insert(doc_id, rank);
        }
        Ok(fts_result_t {
            rankings_by_id: Some(out),
            ..Default::default()
        })
    }
}

impl fts_ast_visitor for fts_query_t<'_> {
    type Error = dberr_t;

    fn ast(&mut self) -> &mut fts_ast_t {
        &mut self.ast
    }

    fn check_interrupted(&mut self) -> DbResult<()> {
        match (self.is_interrupted)() {
            true => Err(dberr_t::DB_INTERRUPTED),
            false => Ok(()),
        }
    }

    /// `fts_query_visitor`
    fn visit(&mut self, oper: fts_ast_oper_t, node: node_id) -> DbResult<()> {
        (self.oper, self.cur_node) = (oper, node);
        match self.ast.nodes[node].kind.clone() {
            TEXT(..) | PARSER_PHRASE_LIST(_) => {
                if oper == FTS_EXIST {
                    self.new_intersection();
                }
                self.distance = match &self.ast.nodes[node].kind {
                    TEXT(_, d) => *d,
                    _ => None,
                };
                self.collect_positions = true;
                let done = self.multi_word_search(node);
                self.collect_positions = false;
                if oper == FTS_EXIST {
                    self.take_intersection();
                }
                done?;
            }
            TERM(mut word, wildcard) => {
                let key = self.key(&word);
                if let (true, Some(words)) = (wildcard, &mut self.wildcard_words) {
                    words.insert(key);
                }
                self.add_word_freq(&word);
                if wildcard {
                    word.push(b'%');
                }
                self.execute(&word)?;
            }
            SUBEXP_LIST(_) => self.visit_sub_exp(node)?,
            OPER | LIST(_) => {}
        }
        if self.oper == FTS_EXIST {
            self.multi_exist = true;
        }
        Ok(())
    }
}

/// `fts_proximity_get_positions`: from where to where every word is there once
fn fts_proximity_get_positions(positions: &[&[u64]]) -> Vec<(u64, u64)> {
    let mut idx = vec![0; positions.len()];
    let mut out = Vec::new();
    let mut min_idx = 0;
    while idx[min_idx] < positions[min_idx].len() {
        let (mut min_pos, mut max_pos, mut is_all) = (u64::MAX, 0, true);
        for (i, p) in positions.iter().enumerate() {
            let pos = p[idx[i]];
            if pos == END {
                is_all = false;
                break;
            }
            if pos < min_pos {
                (min_pos, min_idx) = (pos, i);
            }
            max_pos = max_pos.max(pos);
        }
        if is_all {
            out.push((min_pos, max_pos));
        }
        idx[min_idx] += 1;
    }
    out
}

/// `fts_query`: what `query`, in the character set of the index, finds. `flags`: `FTS_BOOL`, `FTS_EXPAND`; `limit`: so many documents will do.
pub fn fts_query(
    table: &dict_table_t,
    index: &fts_index_t,
    flags: u32,
    query: &[u8],
    limit: Option<u64>,
    is_interrupted: &dyn Fn() -> bool,
) -> DbResult<fts_result_t> {
    fts_init_index(table)?;
    let (cs, boolean) = (index.charset, flags & FTS_BOOL != 0);
    let mut deleted = Vec::new();
    for suffix in ["deleted", "deleted_cache"] {
        deleted.extend(fts_in_own_trx(|trx| fts_table_fetch_doc_ids(trx, table, suffix))?);
    }
    deleted.sort_unstable();
    let query = innobase_fts_casedn(cs, query);
    let parsed = match index.parser {
        Some(parser) => fts_parse_by_parser(parser, cs, &query, boolean),
        None => match fts_parse(cs, &query, boolean) {
            Ok(parsed) => parsed,
            Err(text) => {
                return Ok(fts_result_t {
                    parse_error: Some(text),
                    ..Default::default()
                });
            }
        },
    };
    let Some((ast, root)) = parsed else {
        return Ok(fts_result_t::default());
    };
    let total_docs = table.state.n_rows();
    let mut q = fts_query_t {
        trx: trx_t::new(),
        table,
        fts: table.fts()?.clone(),
        index,
        is_interrupted,
        total_size: 2 * size_of::RBT_CREATE,
        deleted,
        cur_node: root,
        word_map: BTreeMap::new(),
        word_vector: Vec::new(),
        doc_ids: Rankings::new(),
        intersection: None,
        oper: FTS_NONE,
        collect_positions: false,
        flags: 0,
        distance: None,
        doc_range: (0, 0),
        matched: Vec::new(),
        word_freqs: BTreeMap::new(),
        wildcard_words: (flags & FTS_EXPAND != 0).then(BTreeSet::new),
        multi_exist: false,
        limit: limit.filter(|_| ast.check_union(root)),
        n_docs: 0,
        nested_exp_count: 0,
        ast,
    };
    // `fts_query_can_optimize`
    if flags & FTS_EXPAND == 0
        && let LIST(l) = &q.ast.nodes[root].kind
        && let [only] = l[..]
        && matches!(q.ast.nodes[only].kind, TERM(..))
    {
        q.flags = FTS_OPT_RANKING;
    }
    let mut will_be_ignored = false;
    fts_ast_visit(FTS_NONE, root, &mut q, &mut will_be_ignored)?;
    if flags & FTS_EXPAND != 0 {
        q.expand()?;
    }
    if q.flags != FTS_OPT_RANKING {
        q.calculate_idf(total_docs);
    }
    let result = q.get_result(total_docs)?;
    q.check_interrupted()?;
    Ok(result)
}
