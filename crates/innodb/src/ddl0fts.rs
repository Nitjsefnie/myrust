// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/ddl/ddl0fts.cc.
//! A new FULLTEXT index of a table that has rows: the words of all documents, sorted, go into its tables.
//!
//! shortcut: one thread does it, and sorts batches of a bounded size in memory, where C++ has several threads and files; so a word can get a
//! node for each batch.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::btr0cur::*;
use crate::btr0pcur::*;
use crate::db0err::*;
use crate::dict0mem::*;
use crate::fts0fts::*;
use crate::fts0sql::*;
use crate::fts0types::*;
use crate::lob0lob::*;
use crate::log0log::log_sys;
use crate::mtr0mtr::*;
use crate::rem0rec::*;
use crate::univ::*;

/// Bytes of lists that are collected before they are written
const BATCH: usize = 64 << 20;

/// The documents with a word, each with its range in `positions`
#[derive(Default)]
struct Postings {
    docs: Vec<(doc_id_t, u32, u32)>,
    positions: Vec<u32>,
}

/// `FTS::Inserter`: words with their documents, which come in the order of the rows, not of their numbers
struct Inserter<'a> {
    index: &'a fts_index_t,
    aux: &'a [Arc<dict_table_t>],
    words: BTreeMap<fts_word_key, Postings>,
    size: usize,
}

impl Inserter<'_> {
    fn add_doc(&mut self, doc_id: doc_id_t, tokens: fts_tokens_t, stopwords: &fts_stopword_t) {
        let index = self.index;
        for (word, (n_char, positions)) in tokens {
            if !fts_check_token(&word.text, n_char, Some(stopwords), index.is_ngram(), index.charset) {
                continue;
            }
            let p = self.words.entry(word).or_insert_with(|| {
                self.size += size_of::NODE;
                Postings::default()
            });
            let from = p.positions.len() as u32;
            // As in the key that C++ sorts by, a position has four bytes.
            p.positions.extend(positions.iter().map(|&pos| pos as u32));
            p.docs.push((doc_id, from, p.positions.len() as u32));
            self.size += std::mem::size_of::<(doc_id_t, u32, u32)>() + 4 * positions.len();
        }
    }

    fn write(&mut self) -> DbResult<()> {
        self.size = 0;
        let words = std::mem::take(&mut self.words);
        fts_in_own_trx(|trx| {
            for (word, mut p) in words {
                let aux = &self.aux[fts_select_index(self.index.charset, &word.text)];
                p.docs.sort_unstable();
                let mut node = fts_node_t::default();
                for &(doc_id, from, to) in &p.docs {
                    if node.ilist.len() > FTS_ILIST_MAX_SIZE {
                        fts_write_node(trx, aux, &word.text, &node)?;
                        node = fts_node_t::default();
                    }
                    let positions: Vec<u64> = p.positions[from as usize..to as usize]
                        .iter()
                        .map(|&n| n.into())
                        .collect();
                    node.add_positions(doc_id, &positions);
                }
                fts_write_node(trx, aux, &word.text, &node)?;
            }
            Ok(())
        })
    }
}

/// `ddl::Context::build` for a FULLTEXT index, whose tables `aux` are empty. `stopwords`: those of the table. Returns the greatest document.
pub fn ddl_build_fts_index(
    table: &dict_table_t,
    index: &fts_index_t,
    aux: &[Arc<dict_table_t>],
    stopwords: &fts_stopword_t,
    is_interrupted: &dyn Fn() -> bool,
) -> DbResult<doc_id_t> {
    let clust = table.first_index();
    let doc_col = table.doc_col.ok_or(dberr_t::DB_ERROR)?;
    let pool = crate::buf0buf::buf_pool();
    let mut out = Inserter {
        index,
        aux,
        words: BTreeMap::new(),
        size: 0,
    };
    let mut max_doc_id = 0;
    let mut offsets = Offsets::new();
    let mut mtr = mtr_t::start();
    let mut pcur = btr_pcur_t::default();
    pcur.open_at_side(&mut mtr, true, clust, BTR_SEARCH_LEAF)?;
    while pcur.move_to_next_user_rec(&mut mtr, clust)? {
        let (p, rec) = (mtr.page(pcur.block()), pcur.rec());
        if rec_get_deleted_flag(p, rec, clust.table.is_comp()) {
            continue;
        }
        rec_get_offsets(p, rec, clust, &mut offsets, ULINT_UNDEFINED);
        let value = |col: usize| -> DbResult<Option<Vec<u8>>> {
            let pos = clust.get_col_pos(col, false, false).ok_or(dberr_t::DB_CORRUPTION)?;
            let Some(v) = rec_get_nth_field(p, rec, &offsets, clust, pos) else {
                return Ok(None);
            };
            let mut out = Vec::new();
            if offsets.nth_extern(clust, pos) {
                btr_copy_externally_stored_field(&pool, v, &mut out)?;
            } else {
                out.extend_from_slice(v);
            }
            Ok(Some(out))
        };
        let doc_id = value(doc_col)?.as_deref().map_or(0, fts_read_doc_id);
        let texts = index.cols.iter().map(|&c| value(c)).collect::<DbResult<Vec<_>>>()?;
        if doc_id == FTS_NULL_DOC_ID {
            fts_log_error("FTS Doc ID is zero. Record skipped");
            continue;
        }
        max_doc_id = max_doc_id.max(doc_id);
        let mut tokens = fts_tokens_t::new();
        fts_tokenize_columns(index, texts.iter().map(Option::as_deref), &mut tokens);
        out.add_doc(doc_id, tokens, stopwords);
        if is_interrupted() {
            return Err(dberr_t::DB_INTERRUPTED);
        }
        if out.size > BATCH {
            pcur.store_position(&mtr, clust);
            pcur.commit(&mut mtr);
            out.write()?;
            mtr.restart();
            pcur.restore_position(&mut mtr, clust, BTR_SEARCH_LEAF)?;
        }
    }
    pcur.commit(&mut mtr);
    log_sys().free_check();
    out.write()?;
    Ok(max_doc_id)
}
