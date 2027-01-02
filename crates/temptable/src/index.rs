// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/temptable/src/index.cc, storage/temptable/src/indexed_cells.cc, storage/temptable/include/temptable/cursor.h.

//! An index has the numbers of the rows; the values stand in the rows only. The hash index gives rows with the same key the last one first, as
//! `std::unordered_multiset` does, the tree the first one first.

use crate::allocator::{Allocator, BlockNumber};
use crate::row::{Cell, CellCalculator};
use errors::HaError;
use handler::tree::{Path, Tree};
use handler::*;
use std::cmp::Ordering;

/// What MySQL takes for an index and for an entry of it.
const SIZEOF_TREE: usize = 632;
const SIZEOF_HASH: usize = 648;
const SIZEOF_TREE_NODE: usize = 48;
const SIZEOF_HASH_NODE: usize = 32;

/// `INDEX_DEFAULT_HASH_TABLE_BUCKETS` and what `std::unordered_multiset` takes when more entries come than it has buckets.
const BUCKETS: [u32; 18] = [
    1031, 2179, 4703, 9497, 19183, 38873, 78779, 159871, 324503, 658753, 1337629, 2716249, 5515729, 11200489, 22743973,
    46184021, 93782953, 190437407,
];

const NO_ENTRY: u32 = u32::MAX;

#[derive(Debug)]
struct Entry {
    hash: u64,
    /// The next one in the same place of the table, or the next free one.
    next: u32,
    row: u32,
    block: BlockNumber,
}

#[derive(Debug)]
enum Kind {
    /// The key of a node is where its memory was counted.
    Tree(Tree<Option<BlockNumber>>),
    Hash {
        /// A power of two; `NO_ENTRY` where there is none.
        heads: Vec<u32>,
        entries: Vec<Entry>,
        free: u32,
        count: u32,
        /// Which of `BUCKETS` MySQL has, and where they were counted.
        buckets: (usize, BlockNumber),
    },
}

/// The columns of an index, which tell how two rows compare in it.
#[derive(Debug)]
pub struct IndexedColumns(pub Vec<(KeyPart, CellCalculator)>);

/// `Index`
#[derive(Debug)]
pub struct Index {
    pub columns: IndexedColumns,
    allow_duplicates: bool,
    kind: Kind,
}

/// `Cursor`: where a reader stands in an index.
#[derive(Debug, Default)]
pub struct Cursor {
    pub row: Option<u32>,
    path: Path,
    entry: u32,
    /// `m_index_read_number_of_cells`: so many parts the last search had.
    parts: usize,
}

impl Cursor {
    pub fn unposition(&mut self) {
        self.row = None;
        self.path.clear();
    }
}

/// The values of a key, wherever they stand.
pub trait Cells {
    fn cell(&self, part: &KeyPart, number: usize) -> Cell<'_>;
}

/// `MYSQL_BUF_INDEX_READ`: a search key as the server makes it.
pub struct SearchKey<'a> {
    pub key: &'a [u8],
    /// Where the parts begin that it has.
    starts: Vec<usize>,
}

impl<'a> SearchKey<'a> {
    pub fn new(index: &Index, key: &'a [u8]) -> SearchKey<'a> {
        let (mut starts, mut at) = (Vec::with_capacity(index.columns.0.len()), 0);
        for (part, _) in &index.columns.0 {
            if at + usize::from(part.store_length) > key.len() {
                break;
            }
            starts.push(at);
            at += usize::from(part.store_length);
        }
        SearchKey { key, starts }
    }
}

impl Cells for SearchKey<'_> {
    fn cell(&self, part: &KeyPart, number: usize) -> Cell<'_> {
        let mut p = &self.key[self.starts[number]..];
        if part.null_bit != 0 {
            if p[0] != 0 {
                return None;
            }
            p = &p[1..];
        }
        if part.store_length > part.length + u16::from(part.null_bit != 0) {
            let length = usize::from(u16::from_le_bytes([p[0], p[1]]));
            return Some(&p[2..2 + length]);
        }
        Some(&p[..part.length.into()])
    }
}

impl IndexedColumns {
    /// `Indexed_cells::compare`: by as many parts as `parts` says.
    pub fn compare(&self, a: &impl Cells, b: &impl Cells, parts: usize) -> Ordering {
        let parts = self.0[..parts].iter().enumerate();
        let mut orders = parts.map(|(i, (part, calculator))| calculator.compare(a.cell(part, i), b.cell(part, i)));
        orders.find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
    }

    fn hash(&self, cells: &impl Cells) -> u64 {
        let mut hash = 0;
        for (i, (part, calculator)) in self.0.iter().enumerate() {
            calculator.hash(cells.cell(part, i), &mut hash);
        }
        hash
    }
}

impl Index {
    pub fn new(key: &Key, fields: &[Field], allocator: &mut Allocator) -> HaResult<Index> {
        let parts = key.user_parts().iter().map(|part| {
            let field = part.field(fields);
            (part.clone(), CellCalculator::new(part, field))
        });
        let kind = if key.algorithm == KeyAlgorithm::Btree {
            allocator.allocate(SIZEOF_TREE)?;
            Kind::Tree(Tree::default())
        } else {
            allocator.allocate(SIZEOF_HASH)?;
            Kind::Hash {
                heads: vec![NO_ENTRY; 1024],
                entries: Vec::new(),
                free: NO_ENTRY,
                count: 0,
                buckets: (0, allocator.allocate(BUCKETS[0] as usize * 8)?),
            }
        };
        Ok(Index {
            columns: IndexedColumns(parts.collect()),
            allow_duplicates: key.flags & HA_NOSAME == 0,
            kind,
        })
    }

    /// `insert` of row number `row`, whose cells are `rows(row)`.
    pub fn insert<C: Cells>(&mut self, allocator: &mut Allocator, row: u32, rows: impl Fn(u32) -> C) -> HaResult<()> {
        let (columns, cells) = (&self.columns, rows(row));
        let all = columns.0.len();
        match &mut self.kind {
            Kind::Tree(tree) => {
                let mut path = Path::default();
                let order = |_: &Option<BlockNumber>, there: u32| columns.compare(&rows(there), &cells, all);
                if !self.allow_duplicates && tree.search_key(&mut path, RkeyFunction::ReadKeyExact, order).is_some() {
                    return Err(HaError::FOUND_DUPP_KEY);
                }
                let block = allocator.allocate(SIZEOF_TREE_NODE)?;
                // It goes behind equal ones that are there.
                tree.insert(|| Some(block), row, |key, there| order(key, there).then(Ordering::Less));
            }
            Kind::Hash {
                heads,
                entries,
                free,
                count,
                buckets,
            } => {
                let hash = columns.hash(&cells);
                let block = allocator.allocate(SIZEOF_HASH_NODE)?;
                let place = hash as usize & (heads.len() - 1);
                // An equal one comes right before those that are there.
                let (mut before, mut at) = (NO_ENTRY, heads[place]);
                while at != NO_ENTRY {
                    let entry = &entries[at as usize];
                    if entry.hash == hash && columns.compare(&rows(entry.row), &cells, all).is_eq() {
                        break;
                    }
                    (before, at) = (at, entry.next);
                }
                if at != NO_ENTRY && !self.allow_duplicates {
                    allocator.deallocate(block, SIZEOF_HASH_NODE);
                    return Err(HaError::FOUND_DUPP_KEY);
                }
                if at == NO_ENTRY {
                    (before, at) = (NO_ENTRY, heads[place]);
                }
                if *count >= BUCKETS[buckets.0] {
                    let more = BUCKETS.get(buckets.0 + 1).copied().ok_or(HaError::RECORD_FILE_FULL)?;
                    let new = match allocator.allocate(more as usize * 8) {
                        Ok(new) => new,
                        Err(e) => {
                            allocator.deallocate(block, SIZEOF_HASH_NODE);
                            return Err(e);
                        }
                    };
                    allocator.deallocate(buckets.1, BUCKETS[buckets.0] as usize * 8);
                    *buckets = (buckets.0 + 1, new);
                }
                let entry = Entry {
                    hash,
                    next: at,
                    row,
                    block,
                };
                let number = if *free == NO_ENTRY {
                    entries.push(entry);
                    entries.len() as u32 - 1
                } else {
                    let number = *free;
                    *free = entries[number as usize].next;
                    entries[number as usize] = entry;
                    number
                };
                if before == NO_ENTRY {
                    heads[place] = number;
                } else {
                    entries[before as usize].next = number;
                }
                *count += 1;
                if *count as usize > heads.len() {
                    grow(heads, entries);
                }
            }
        }
        Ok(())
    }

    /// `erase` of a row that is in the index; `false` if it is not there.
    pub fn erase<C: Cells>(&mut self, allocator: &mut Allocator, row: u32, rows: impl Fn(u32) -> C) -> bool {
        let (columns, cells) = (&self.columns, rows(row));
        let erased = match &mut self.kind {
            Kind::Tree(tree) => {
                let order = |_: &Option<BlockNumber>, there: u32| {
                    // Rows with the same key stand in the order of their numbers.
                    columns
                        .compare(&rows(there), &cells, columns.0.len())
                        .then(there.cmp(&row))
                };
                tree.delete(order).flatten().map(|block| (block, SIZEOF_TREE_NODE))
            }
            Kind::Hash {
                heads,
                entries,
                free,
                count,
                ..
            } => {
                let place = columns.hash(&cells) as usize & (heads.len() - 1);
                let (mut before, mut at) = (NO_ENTRY, heads[place]);
                while at != NO_ENTRY && entries[at as usize].row != row {
                    (before, at) = (at, entries[at as usize].next);
                }
                (at != NO_ENTRY).then(|| {
                    let (next, block) = (entries[at as usize].next, entries[at as usize].block);
                    if before == NO_ENTRY {
                        heads[place] = next;
                    } else {
                        entries[before as usize].next = next;
                    }
                    entries[at as usize].next = *free;
                    *free = at;
                    *count -= 1;
                    (block, SIZEOF_HASH_NODE)
                })
            }
        };
        if let Some((block, size)) = erased {
            allocator.deallocate(block, size);
        }
        erased.is_some()
    }

    /// `truncate`: the buckets stay.
    pub fn truncate(&mut self, allocator: &mut Allocator) {
        match &mut self.kind {
            Kind::Tree(tree) => {
                for block in tree.drain().flatten() {
                    allocator.deallocate(block, SIZEOF_TREE_NODE);
                }
            }
            Kind::Hash {
                heads,
                entries,
                free,
                count,
                ..
            } => {
                for &head in heads.iter() {
                    let mut at = head;
                    while at != NO_ENTRY {
                        allocator.deallocate(entries[at as usize].block, SIZEOF_HASH_NODE);
                        at = entries[at as usize].next;
                    }
                }
                heads.fill(NO_ENTRY);
                entries.clear();
                (*free, *count) = (NO_ENTRY, 0);
            }
        }
    }

    /// `index_read`: brings the cursor to a row; `None` if there is none that `flag` asks for.
    pub fn read<C: Cells>(
        &self,
        cursor: &mut Cursor,
        key: &SearchKey,
        flag: RkeyFunction,
        rows: impl Fn(u32) -> C,
    ) -> HaResult<Option<u32>> {
        let (columns, parts) = (&self.columns, key.starts.len());
        cursor.unposition();
        cursor.parts = parts;
        cursor.row = match (&self.kind, flag) {
            (
                Kind::Tree(tree),
                RkeyFunction::ReadKeyExact | RkeyFunction::ReadKeyOrNext | RkeyFunction::ReadPrefixLast,
            ) => tree.search_key(&mut cursor.path, flag, |_, row| columns.compare(&rows(row), key, parts)),
            (Kind::Hash { heads, entries, .. }, RkeyFunction::ReadKeyExact) if parts == columns.0.len() => {
                let hash = columns.hash(key);
                let mut at = heads[hash as usize & (heads.len() - 1)];
                while at != NO_ENTRY {
                    let entry = &entries[at as usize];
                    if entry.hash == hash && columns.compare(&rows(entry.row), key, parts).is_eq() {
                        break;
                    }
                    at = entry.next;
                }
                cursor.entry = at;
                (at != NO_ENTRY).then(|| entries[at as usize].row)
            }
            _ => return Err(HaError::UNSUPPORTED),
        };
        Ok(cursor.row)
    }

    /// `index_next_conditional`: the next row, with `only_if_same` only if it has the parts of the last search as the row before.
    pub fn next<C: Cells>(&self, cursor: &mut Cursor, only_if_same: bool, rows: impl Fn(u32) -> C) -> HaResult<u32> {
        let Some(row) = cursor.row else {
            return Err(HaError::END_OF_FILE);
        };
        let next = match &self.kind {
            Kind::Tree(tree) => tree.search_next(&mut cursor.path, false),
            // Another key comes in no order that means anything.
            Kind::Hash { .. } if !only_if_same => return Err(HaError::UNSUPPORTED),
            Kind::Hash { entries, .. } => {
                cursor.entry = entries[cursor.entry as usize].next;
                (cursor.entry != NO_ENTRY).then(|| entries[cursor.entry as usize].row)
            }
        };
        let columns = &self.columns;
        let is_same = |next: &u32| !only_if_same || columns.compare(&rows(row), &rows(*next), cursor.parts).is_eq();
        match next.filter(is_same) {
            Some(next) => {
                cursor.row = Some(next);
                Ok(next)
            }
            None => {
                cursor.unposition();
                Err(HaError::END_OF_FILE)
            }
        }
    }

    /// `index_prev`
    /// The first row in the order of the index, or the last
    pub fn edge(&self, cursor: &mut Cursor, last: bool) -> HaResult<u32> {
        let Kind::Tree(tree) = &self.kind else {
            return Err(HaError::UNSUPPORTED);
        };
        cursor.unposition();
        cursor.row = tree.search_edge(&mut cursor.path, last);
        cursor.row.ok_or(HaError::END_OF_FILE)
    }

    pub fn previous(&self, cursor: &mut Cursor) -> HaResult<u32> {
        let Kind::Tree(tree) = &self.kind else {
            return Err(HaError::UNSUPPORTED);
        };
        cursor.row = match cursor.row {
            Some(_) => tree.search_next(&mut cursor.path, true),
            None => tree.search_edge(&mut cursor.path, true),
        };
        cursor.row.ok_or(HaError::END_OF_FILE)
    }
}

/// Twice as many places, the entries of each in their order.
fn grow(heads: &mut Vec<u32>, entries: &mut [Entry]) {
    let old = std::mem::take(heads);
    *heads = vec![NO_ENTRY; old.len() * 2];
    let mut tails = vec![NO_ENTRY; heads.len()];
    for head in old {
        let mut at = head;
        while at != NO_ENTRY {
            let next = std::mem::replace(&mut entries[at as usize].next, NO_ENTRY);
            let place = entries[at as usize].hash as usize & (heads.len() - 1);
            match tails[place] {
                NO_ENTRY => heads[place] = at,
                tail => entries[tail as usize].next = at,
            }
            tails[place] = at;
            at = next;
        }
    }
}
