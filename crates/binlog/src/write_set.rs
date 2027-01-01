// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_write_set_handler.cc, sql/rpl_transaction_write_set_ctx.cc, sql/rpl_trx_tracking.cc.

//! Which transactions a replica may apply side by side: those that were prepared together, and those that have changed other rows.
//!
//! A row is known by the hash of each of its unique keys. What a transaction depends on is the last one that has changed one of its rows.

use handler::{HA_NOSAME, Record, Table, TableShare};
use session::{GLOBAL, Thd, query_options::OPTION_NO_FOREIGN_KEY_CHECKS};
use std::collections::{HashMap, hash_map};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::OnceLock;
use xxhash_rust::xxh64::xxh64;

/// `HASH_STRING_SEPARATOR`
const SEPARATOR: &[u8] = "½".as_bytes();

/// A foreign key of a table: the key of the parent that it refers to, the parent, and its own columns
pub struct ForeignKeyUse<'a> {
    pub unique_constraint_name: &'a str,
    pub referenced_db: &'a str,
    pub referenced_table: &'a str,
    pub columns: &'a [u16],
}

/// Gives each foreign key of a table to the function; `true`: others refer to the table. Brought at the start.
pub static FOREIGN_KEYS: OnceLock<fn(&TableShare, &mut dyn FnMut(ForeignKeyUse)) -> bool> = OnceLock::new();

/// `Rpl_transaction_write_set_ctx`
#[derive(Clone, Default)]
pub struct WriteSet {
    pub hashes: Vec<u64>,
    pub has_missing_keys: bool,
    has_related_foreign_keys: bool,
    limit_is_reached: bool,
    key: Vec<u8>,
    /// `key` begins with the names of this key of this table (`table_map_id`), which take so many bytes: they are the same for every row.
    names: Option<(u64, usize, usize)>,
    sort_key: Vec<u8>,
}

fn history_size() -> usize {
    GLOBAL.binlog_transaction_dependency_history_size.get() as usize
}

/// A part of the text that is hashed, with its length behind it
fn put_part(out: &mut Vec<u8>, part: &[u8]) {
    out.extend_from_slice(part);
    out.extend_from_slice(SEPARATOR);
    put_length(out, part.len());
}

fn put_length(out: &mut Vec<u8>, length: usize) {
    let mut digits = [0; 20];
    let (mut at, mut rest) = (digits.len(), length);
    while at == digits.len() || rest > 0 {
        at -= 1;
        digits[at] = b'0' + (rest % 10) as u8;
        rest /= 10;
    }
    out.extend_from_slice(&digits[at..]);
}

impl WriteSet {
    /// `reset_state`
    pub fn clear(&mut self) {
        self.hashes.clear();
        (self.has_missing_keys, self.has_related_foreign_keys) = (false, false);
        self.limit_is_reached = false;
    }

    /// `add_write_set`
    fn add(&mut self, hash: u64) {
        if self.limit_is_reached {
            return;
        }
        if self.hashes.len() >= history_size() {
            self.limit_is_reached = true;
            self.hashes.clear();
            return;
        }
        self.hashes.push(hash);
    }

    /// `make_sort_key` of a column behind what stands in `key`; of a text only `chars` characters count.
    fn put_sort_key(&mut self, thd: &Thd, table: &Table, row: &Record, place: u16, most: usize, chars: Option<u32>) {
        let field = &table.share.fields[usize::from(place)];
        self.sort_key.clear();
        self.sort_key.resize(most, 0);
        let length = field.make_sort_key(thd.variables.sql_mode, row, &mut self.sort_key, chars);
        put_part(&mut self.key, &self.sort_key[..length]);
    }

    /// `add_pke`: the keys of one row. `false` when the row has none that it can be known by.
    fn add_keys(&mut self, thd: &Thd, table: &Table, row: &Record) -> bool {
        let share = &*table.share;
        let mut added = false;
        for (k, key) in share.keys.iter().enumerate().filter(|(_, k)| k.flags & HA_NOSAME != 0) {
            // A key on a part of a text is known by the whole text, too, as older versions have it.
            let mut whole = false;
            loop {
                match self.names {
                    Some((table, number, length)) if (table, number) == (share.table_map_id, k) => {
                        self.key.truncate(length);
                    }
                    _ => {
                        self.key.clear();
                        self.key.extend_from_slice(key.name.as_bytes());
                        self.key.extend_from_slice(SEPARATOR);
                        put_part(&mut self.key, share.db.as_bytes());
                        put_part(&mut self.key, share.table_name.as_bytes());
                        self.names = Some((share.table_map_id, k, self.key.len()));
                    }
                }
                let (mut is_prefix, mut array, mut is_known) = (false, None, true);
                for part in key.user_parts() {
                    let field = &share.fields[usize::from(part.field_index)];
                    if field.is_null(row) {
                        is_known = false;
                        break;
                    }
                    if field.is_array() {
                        array = Some(field);
                        continue;
                    }
                    let cs = field.charset;
                    let length = cs.strnxfrmlen(part.length.into());
                    let pack_length = cs.strnxfrmlen(field.pack_length() as usize);
                    is_prefix |= length != pack_length;
                    let (most, chars) = match whole {
                        true => (pack_length, None),
                        false => (length, Some(u32::from(part.length) / cs.mbmaxlen)),
                    };
                    self.put_sort_key(thd, table, row, part.field_index, most, chars);
                }
                if is_known {
                    added = true;
                    match array {
                        // shortcut: a row is not known by the values of a multi-valued key, until they have sort keys of their own.
                        Some(_) => self.has_missing_keys = true,
                        None => self.add(xxh64(&self.key, 0)),
                    }
                }
                if whole || !is_prefix {
                    break;
                }
                whole = true;
            }
        }
        added
    }

    /// `add_pke`: what one row of a table, before or after its change, is known by
    pub fn add_row(&mut self, thd: &Thd, table: &Table, row: &Record) {
        // `get_dependency` then asks for nothing else.
        if self.limit_is_reached {
            return;
        }
        let share = &*table.share;
        let mut added = false;
        if share.has_primary_key() {
            added = self.add_keys(thd, table, row);
            let checks = thd.variables.option_bits & OPTION_NO_FOREIGN_KEY_CHECKS == 0;
            if let (Some(_), Some(foreign_keys)) = (&share.foreign_keys, FOREIGN_KEYS.get()) {
                let is_parent = foreign_keys(share, &mut |fk| {
                    if checks && !fk.unique_constraint_name.is_empty() {
                        self.names = None;
                        self.key.clear();
                        self.key.extend_from_slice(fk.unique_constraint_name.as_bytes());
                        self.key.extend_from_slice(SEPARATOR);
                        put_part(&mut self.key, fk.referenced_db.as_bytes());
                        put_part(&mut self.key, fk.referenced_table.as_bytes());
                        for &column in fk.columns {
                            let field = &share.fields[usize::from(column)];
                            if !field.is_null(row) {
                                let most = field.charset.strnxfrmlen(field.pack_length() as usize);
                                self.put_sort_key(thd, table, row, column, most, None);
                            }
                        }
                        self.add(xxh64(&self.key, 0));
                        added = true;
                    }
                });
                self.has_related_foreign_keys |= is_parent;
            }
        }
        self.has_missing_keys |= !added;
    }
}

/// What the log asks of a transaction to find what it depends on
pub struct Dependencies {
    /// `last_committed`: what was committed when its last statement ended
    pub last_committed: i64,
    pub write_set: WriteSet,
    /// `is_trx_unsafe_for_parallel_slave`: nothing behind it may come before it.
    pub blocks: bool,
    /// Its text, or a new table with its rows: no rows that it could be known by.
    pub has_statements: bool,
    /// It changes nothing.
    pub is_empty: bool,
}

/// A row is known by a hash already.
#[derive(Default)]
struct IsHash(u64);

impl Hasher for IsHash {
    fn write(&mut self, bytes: &[u8]) {
        self.0 = xxh64(bytes, self.0);
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = n;
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

/// `Transaction_dependency_tracker`, of one file of the log. Numbers count from the last transaction of the file before.
#[derive(Default)]
pub struct DependencyTracker {
    offset: i64,
    /// `m_last_blocking_transaction`, with the offset in it
    last_blocking: i64,
    history: HashMap<u64, i64, BuildHasherDefault<IsHash>>,
    history_start: i64,
}

impl DependencyTracker {
    /// `rotate`
    pub fn rotate(&mut self, last: i64) {
        self.offset = last;
        self.history.clear();
        self.history_start = 1;
    }

    /// `get_dependency`: both numbers of a transaction as they stand in its event; `number` is the one that it has over all files.
    pub fn get_dependency(&mut self, t: &Dependencies, number: i64) -> (i64, i64) {
        let sequence_number = number - self.offset;
        let mut commit_parent = match t.last_committed <= self.offset {
            true => 0,
            false => t.last_committed.max(self.last_blocking) - self.offset,
        };
        if t.blocks {
            self.last_blocking = number;
        }
        let set = &t.write_set;
        let knows_rows = (!set.hashes.is_empty() || set.has_missing_keys || t.is_empty)
            && !(t.has_statements || set.has_related_foreign_keys || set.limit_is_reached);
        let exceeds = knows_rows && self.history.len() + set.hashes.len() > history_size();
        if knows_rows {
            if self.history.capacity() == 0 {
                // What the default lets in, so that it does not grow step by step
                self.history.reserve(history_size().min(25_000));
            }
            let mut last_parent = self.history_start;
            for hash in &set.hashes {
                match self.history.entry(*hash) {
                    hash_map::Entry::Occupied(mut last) => {
                        let last = last.insert(sequence_number);
                        if last > last_parent && last < sequence_number {
                            last_parent = last;
                        }
                    }
                    hash_map::Entry::Vacant(place) if !exceeds => {
                        place.insert(sequence_number);
                    }
                    hash_map::Entry::Vacant(_) => {}
                }
            }
            if !set.has_missing_keys {
                commit_parent = commit_parent.min(last_parent);
            }
        }
        if exceeds || !knows_rows {
            self.history_start = sequence_number;
            self.history.clear();
        }
        (commit_parent, sequence_number)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(last_committed: i64, hashes: &[u64]) -> Dependencies {
        Dependencies {
            last_committed,
            write_set: WriteSet {
                hashes: hashes.to_vec(),
                ..WriteSet::default()
            },
            blocks: false,
            has_statements: false,
            is_empty: false,
        }
    }

    #[test]
    fn what_a_transaction_depends_on() {
        let mut t = DependencyTracker::default();
        // CREATE TABLE, then rows that are others, and one again
        assert_eq!(t.get_dependency(&of(0, &[]), 1), (0, 1));
        assert_eq!(t.get_dependency(&of(1, &[7, 8]), 2), (1, 2));
        assert_eq!(t.get_dependency(&of(2, &[9]), 3), (1, 3));
        assert_eq!(t.get_dependency(&of(3, &[8]), 4), (2, 4));
        let text = Dependencies {
            has_statements: true,
            ..of(4, &[9])
        };
        assert_eq!(t.get_dependency(&text, 5), (4, 5));
        assert_eq!(t.get_dependency(&of(5, &[9]), 6), (5, 6));
        // Another file begins; what was seen in the one before counts no more.
        t.rotate(6);
        assert_eq!(t.get_dependency(&of(5, &[9]), 7), (0, 1));
        assert_eq!(t.get_dependency(&of(7, &[10]), 8), (1, 2));
        let blocks = Dependencies {
            blocks: true,
            ..of(8, &[])
        };
        assert_eq!(t.get_dependency(&blocks, 9), (2, 3));
        assert_eq!(t.get_dependency(&of(8, &[11]), 10), (3, 4));
    }

    #[test]
    fn a_part_and_its_length() {
        let mut out = Vec::new();
        put_part(&mut out, b"db1");
        put_part(&mut out, &[b'x'; 120]);
        assert_eq!(&out[..6], "db1½3".as_bytes());
        assert!(out.ends_with("x½120".as_bytes()));
        put_part(&mut out, b"");
        assert!(out.ends_with("½0".as_bytes()));
    }
}
