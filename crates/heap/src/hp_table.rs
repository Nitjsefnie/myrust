// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/heap/ (hp_clear.cc, hp_create.cc, hp_delete.cc, hp_open.cc, hp_r*.cc, hp_scan.cc, hp_update.cc, hp_write.cc).

//! The rows and indexes of a table (`HP_SHARE`), and where one who has it open stands in it (`HP_INFO`).

use crate::hp_block::HpBlock;
use crate::hp_hash::*;
use errors::HaError;
use handler::tree::{Path, SIZEOF_TREE_ELEMENT, Tree};
use handler::*;

/// `HASH_INFO`: an entry of a hash index. Those with the same place in the table are linked.
#[derive(Clone, Copy, Debug, Default)]
struct HashInfo {
    /// `NO_ENTRY` ends the list.
    next_key: u32,
    rec: u32,
    hash: u64,
}

const NO_ENTRY: u32 = u32::MAX;
/// `sizeof(HASH_INFO)` of MySQL
const SIZEOF_HASH_INFO: usize = 24;
/// `del_link` where no record is deleted.
const NO_RECORD: u64 = u64::MAX;

/// The key of a node, as `hp_rb_make_key` makes it.
type TreeKey = Box<[u8]>;

#[derive(Debug)]
enum Index {
    Hash {
        block: HpBlock<HashInfo>,
        /// Different places in the table that have an entry.
        hash_buckets: u64,
    },
    Tree(Tree<TreeKey>),
}

/// What MySQL takes for a key in a tree, with the pointer to the record behind it.
fn node_bytes(key: &[u8]) -> u64 {
    (SIZEOF_TREE_ELEMENT + key.len() + 8) as u64
}

/// `HP_KEYDEF`
#[derive(Debug)]
struct KeyDef {
    /// `HA_NOSAME`, `HA_NULL_ARE_EQUAL`, `HA_NULL_PART_KEY`
    flag: u32,
    segs: Vec<KeySeg>,
    /// Bytes of a search key.
    length: usize,
    index: Index,
}

/// `HP_SHARE`
#[derive(Debug)]
pub struct HpShare {
    block: HpBlock<u8>,
    keydef: Vec<KeyDef>,
    /// `heap_disable_indexes`
    keys_disabled: bool,
    max_records: u64,
    max_table_size: u64,
    pub data_length: u64,
    pub index_length: u64,
    pub key_stat_version: u32,
    pub records: u32,
    pub deleted: u32,
    /// The size of the hash tables: a power of two, `records` is less.
    blength: u64,
    /// At least room for a link; the byte behind a record is 0 if it is deleted.
    pub reclength: usize,
    del_link: u64,
    /// The key with the AUTO_INCREMENT column.
    auto_key: Option<(usize, KeyType)>,
    pub auto_increment: u64,
    pub create_time: i64,
}

// Bits of `HpInfo::update`.
pub const HA_STATE_AKTIV: u32 = 2;
const HA_STATE_DELETED: u32 = 8;
const HA_STATE_NEXT_FOUND: u32 = 16;
const HA_STATE_PREV_FOUND: u32 = 32;

/// `HP_INFO`
#[derive(Debug)]
pub struct HpInfo {
    pub current_ptr: Option<u32>,
    current_hash_ptr: Option<u32>,
    pub current_record: u32,
    lastinx: Option<usize>,
    pub errkey: Option<u32>,
    pub update: u32,
    /// The key of the last search, in the form of its index.
    lastkey: Vec<u8>,
    recbuf: Vec<u8>,
    last_find_flag: RkeyFunction,
    path: Path,
    /// `my_errno()`: the last error of a call. MySQL gives it again where a tree has lost the key of a record that is to be deleted.
    pub last_error: HaError,
}

impl HpInfo {
    pub fn new() -> HpInfo {
        HpInfo {
            current_ptr: None,
            current_hash_ptr: None,
            current_record: u32::MAX,
            lastinx: None,
            errkey: None,
            update: 0,
            lastkey: Vec::new(),
            recbuf: Vec::new(),
            last_find_flag: RkeyFunction::ReadKeyExact,
            path: Path::default(),
            last_error: HaError::KEY_NOT_FOUND,
        }
    }

    /// `heap_reset`, `heap_scan_init`
    pub fn reset(&mut self) {
        self.lastinx = None;
        self.current_record = u32::MAX;
        self.current_hash_ptr = None;
        self.update = 0;
    }
}

/// `HP_CREATE_INFO`
pub struct HpCreateInfo {
    pub max_table_size: u64,
    pub auto_increment: u64,
    pub record_cache_size: u64,
    pub create_time: i64,
}

const LOWFIND: u32 = 1;
const LOWUSED: u32 = 2;
const HIGHFIND: u32 = 4;
const HIGHUSED: u32 = 8;

impl HpShare {
    /// `heap_create`, `heap_prepare_hp_create_info`
    pub fn new(table: &TableShare, info: &HpCreateInfo) -> HpShare {
        // `sizeof(HASH_INFO)`, `sizeof(TREE_ELEMENT)` and pointers of MySQL.
        let key_bytes = |key: &Key| match key.algorithm {
            KeyAlgorithm::Btree => 24 + u64::from(key.key_length) + 8,
            _ => SIZEOF_HASH_INFO as u64,
        };
        let mem_per_row: u64 = u64::from(table.reclength + 1).next_multiple_of(8);
        let mem_per_row = mem_per_row + table.keys.iter().map(key_bytes).sum::<u64>();
        let mut max_records = info.max_table_size / mem_per_row;
        if table.max_rows > 0 {
            max_records = max_records.min(table.max_rows);
        }
        let (min_records, cache) = (table.min_rows, info.record_cache_size);
        let reclength = table.reclength.max(8) as usize;
        let make_key = |key: &Key| {
            let is_tree = key.algorithm == KeyAlgorithm::Btree;
            let segs: Vec<_> = (key.user_parts().iter())
                .map(|part| KeySeg::new(part, &table.fields[part.field_index as usize], is_tree))
                .collect();
            let mut flag = key.flags & (HA_NOSAME | HA_NULL_ARE_EQUAL);
            if flag & HA_NULL_ARE_EQUAL == 0 && segs.iter().any(KeySeg::is_nullable) {
                flag |= HA_NULL_PART_KEY;
            }
            KeyDef {
                flag,
                length: segs.iter().map(KeySeg::store_length).sum(),
                segs,
                index: if is_tree {
                    Index::Tree(Tree::default())
                } else {
                    Index::Hash {
                        block: HpBlock::new(SIZEOF_HASH_INFO, 1, min_records, max_records, cache),
                        hash_buckets: 0,
                    }
                },
            }
        };
        let auto_key = table.found_next_number_field.and_then(|number| {
            let index = &table.keys[table.next_number_index as usize];
            let has_it = index.user_parts().iter().any(|p| p.field_index == number);
            has_it.then(|| {
                (
                    table.next_number_index as usize,
                    table.fields[number as usize].key_type(),
                )
            })
        });
        HpShare {
            block: HpBlock::new(
                reclength + 1,
                (reclength + 1).next_multiple_of(8),
                min_records,
                max_records,
                cache,
            ),
            keydef: table.keys.iter().map(make_key).collect(),
            keys_disabled: false,
            max_records,
            max_table_size: info.max_table_size,
            data_length: 0,
            index_length: 0,
            key_stat_version: 1,
            records: 0,
            deleted: 0,
            blength: 1,
            reclength,
            del_link: NO_RECORD,
            auto_key,
            auto_increment: info.auto_increment,
            create_time: info.create_time,
        }
    }

    pub fn max_records(&self) -> u64 {
        self.max_records
    }

    /// Of a hash index.
    pub fn hash_buckets(&self, idx: usize) -> Option<u64> {
        match self.keydef.get(idx)?.index {
            Index::Hash { hash_buckets, .. } => Some(hash_buckets),
            Index::Tree(_) => None,
        }
    }

    /// `hp_clear`
    pub fn clear(&mut self) {
        self.block.clear();
        self.clear_keys();
        (self.records, self.deleted, self.data_length) = (0, 0, 0);
        self.blength = 1;
        self.del_link = NO_RECORD;
    }

    /// `hp_clear_keys`
    fn clear_keys(&mut self) {
        for key in &mut self.keydef {
            match &mut key.index {
                Index::Tree(tree) => tree.clear(),
                Index::Hash { block, hash_buckets } => {
                    block.clear();
                    *hash_buckets = 0;
                }
            }
        }
        self.index_length = 0;
    }

    /// `heap_disable_indexes`
    pub fn disable_indexes(&mut self) {
        if !self.keydef.is_empty() && !self.keys_disabled {
            self.clear_keys();
            self.keys_disabled = true;
        }
    }

    /// `heap_enable_indexes`: only while the table is empty.
    pub fn enable_indexes(&mut self) -> HaResult<()> {
        if self.data_length > 0 || self.index_length > 0 {
            return Err(HaError::CRASHED);
        }
        self.keys_disabled = false;
        Ok(())
    }

    pub fn indexes_are_disabled(&self) -> bool {
        self.keys_disabled
    }

    /// `heap_extra_keyflag`
    pub fn change_keys(&mut self, unique: bool) {
        for key in &mut self.keydef {
            key.flag = key.flag & !HA_NOSAME | if unique { HA_NOSAME } else { 0 };
        }
    }

    /// `share->keys`
    fn keys(&self) -> usize {
        if self.keys_disabled { 0 } else { self.keydef.len() }
    }

    #[inline]
    fn rec(&self, rec: u32) -> &[u8] {
        &self.block.find(rec)[..self.reclength]
    }

    fn is_deleted(&self, rec: u32) -> bool {
        self.block.find(rec)[self.reclength] == 0
    }

    /// Gives a record to the reader.
    #[inline]
    fn copy_to(&self, rec: u32, to: &mut Record) {
        let n = to.buf.len();
        to.buf.copy_from_slice(&self.block.find(rec)[..n]);
    }

    fn grow_blength(&mut self) {
        if u64::from(self.records) == self.blength {
            self.blength += self.blength;
        }
    }

    fn shrink_blength(&mut self) {
        if u64::from(self.records) < self.blength >> 1 {
            self.blength >>= 1;
        }
    }

    /// `next_free_record_pos`
    fn next_free_record_pos(&mut self) -> HaResult<u32> {
        if self.del_link != NO_RECORD {
            let pos = self.del_link as u32;
            let link = self.block.find(pos)[..8].try_into().expect("eight bytes");
            self.del_link = u64::from_le_bytes(link);
            self.deleted -= 1;
            return Ok(pos);
        }
        if self.block.is_full(self.records) {
            let too_many = u64::from(self.records) > self.max_records && self.max_records > 0;
            if too_many || self.data_length + self.index_length >= self.max_table_size {
                return Err(HaError::RECORD_FILE_FULL);
            }
            self.data_length += self.block.get_new_block();
        }
        Ok(self.records)
    }

    fn free_record(&mut self, pos: u32) {
        let link = self.del_link;
        let rec = self.block.find_mut(pos);
        rec[..8].copy_from_slice(&link.to_le_bytes());
        rec[self.reclength] = 0;
        self.del_link = pos.into();
        self.deleted += 1;
    }

    /// The record as wide as the table has it: MySQL reads some bytes behind a very short one.
    fn put_record(&mut self, pos: u32, record: &[u8]) {
        let rec = self.block.find_mut(pos);
        rec[..record.len()].copy_from_slice(record);
        rec[self.reclength] = 1;
    }

    /// `heap_write`
    pub fn write(&mut self, info: &mut HpInfo, record: &[u8]) -> HaResult<()> {
        let pos = self.next_free_record_pos()?;
        for i in 0..self.keys() {
            let Err(e) = self.write_key(info, i, record, pos) else {
                continue;
            };
            if e == HaError::FOUND_DUPP_KEY {
                info.errkey = Some(i as u32);
            }
            // A tree has not taken the key, a hash index has.
            let taken = matches!(self.keydef[i].index, Index::Hash { .. });
            for j in (0..i + usize::from(taken)).rev() {
                if self.delete_key(info, j, record, pos, false).is_err() {
                    break;
                }
            }
            self.free_record(pos);
            return Err(e);
        }
        self.put_record(pos, record);
        self.records += 1;
        self.grow_blength();
        info.current_ptr = Some(pos);
        info.current_hash_ptr = None;
        info.update |= HA_STATE_AKTIV;
        self.update_auto_increment(record);
        Ok(())
    }

    /// `heap_update_auto_increment`
    fn update_auto_increment(&mut self, record: &[u8]) {
        if let Some((key, key_type)) = self.auto_key {
            let value = auto_increment_of(key_type, &record[self.keydef[key].segs[0].start..]);
            self.auto_increment = self.auto_increment.max(value);
        }
    }

    /// `heap_update`: the current record.
    pub fn update(&mut self, info: &mut HpInfo, old: &[u8], new: &[u8]) -> HaResult<()> {
        let pos = active(info)?;
        self.records -= 1;
        self.shrink_blength();
        let mut auto_key_changed = false;
        let mut result = Ok(());
        for i in 0..self.keys() {
            if hp_rec_key_equal(&self.keydef[i].segs, old, new) {
                continue;
            }
            let last = info.lastinx == Some(i);
            let changed = self.delete_key(info, i, old, pos, last);
            if let Err(e) = changed.and_then(|()| self.write_key(info, i, new, pos)) {
                self.undo_update(info, i, old, new, pos, e);
                result = Err(e);
                break;
            }
            auto_key_changed |= self.auto_key.is_some_and(|(key, _)| key == i);
        }
        if result.is_ok() {
            self.put_record(pos, new);
        }
        self.records += 1;
        self.grow_blength();
        if auto_key_changed && result.is_ok() {
            self.update_auto_increment(new);
        }
        result
    }

    /// The end of `heap_update` where key `i` could not be changed.
    fn undo_update(&mut self, info: &mut HpInfo, i: usize, old: &[u8], new: &[u8], pos: u32, error: HaError) {
        if error != HaError::FOUND_DUPP_KEY {
            return;
        }
        info.errkey = Some(i as u32);
        let mut changed = i + 1;
        if let Index::Tree(_) = self.keydef[i].index {
            if self.write_key(info, i, old, pos).is_err() {
                return;
            }
            changed = i;
        }
        for j in (0..changed).rev() {
            if hp_rec_key_equal(&self.keydef[j].segs, old, new) {
                continue;
            }
            let deleted = self.delete_key(info, j, new, pos, false);
            if deleted.and_then(|()| self.write_key(info, j, old, pos)).is_err() {
                break;
            }
        }
    }

    /// `heap_delete`: the current record.
    pub fn delete(&mut self, info: &mut HpInfo, record: &[u8]) -> HaResult<()> {
        let pos = active(info)?;
        self.records -= 1;
        self.shrink_blength();
        for i in 0..self.keys() {
            let last = info.lastinx == Some(i);
            if let Err(e) = self.delete_key(info, i, record, pos, last) {
                self.records += 1;
                self.grow_blength();
                return Err(e);
            }
        }
        info.update = HA_STATE_DELETED;
        self.free_record(pos);
        info.current_hash_ptr = None;
        Ok(())
    }

    /// `keydef->write_key`
    fn write_key(&mut self, info: &mut HpInfo, i: usize, record: &[u8], recpos: u32) -> HaResult<()> {
        let key = &mut self.keydef[i];
        let Index::Tree(tree) = &mut key.index else {
            return self.hp_write_key(i, record, recpos);
        };
        hp_rb_make_key(&key.segs, &mut info.recbuf, record);
        let search = if key.flag & HA_NOSAME != 0 {
            Search::Update
        } else {
            Search::Same
        };
        let (block, segs, own) = (&self.block, &key.segs, &info.recbuf[..]);
        let order = block.address_order(recpos);
        let compare = |a: &TreeKey, rec| ha_key_cmp(segs, a, own, search, || block.address_order(rec), order);
        if !tree.insert(|| own.into(), recpos, compare) {
            return Err(HaError::FOUND_DUPP_KEY);
        }
        self.index_length += node_bytes(own);
        Ok(())
    }

    /// `keydef->delete_key`; `flag`: it is the index that `info` reads.
    fn delete_key(&mut self, info: &mut HpInfo, i: usize, record: &[u8], recpos: u32, flag: bool) -> HaResult<()> {
        let key = &mut self.keydef[i];
        let Index::Tree(tree) = &mut key.index else {
            return self.hp_delete_key(info, i, record, recpos, flag);
        };
        if flag {
            info.path.clear();
        }
        hp_rb_make_key(&key.segs, &mut info.recbuf, record);
        let (block, segs, own) = (&self.block, &key.segs, &info.recbuf[..]);
        let order = block.address_order(recpos);
        let compare = |a: &TreeKey, rec| ha_key_cmp(segs, a, own, Search::Same, || block.address_order(rec), order);
        let key = tree.delete(compare).ok_or(info.last_error)?;
        self.index_length -= node_bytes(&key);
        Ok(())
    }

    fn entries(&mut self, i: usize) -> &mut HpBlock<HashInfo> {
        match &mut self.keydef[i].index {
            Index::Hash { block, .. } => block,
            Index::Tree(_) => unreachable!("asked for by the caller"),
        }
    }

    fn entry(&self, i: usize, at: u32) -> HashInfo {
        match &self.keydef[i].index {
            Index::Hash { block, .. } => block.find(at)[0],
            Index::Tree(_) => unreachable!("asked for by the caller"),
        }
    }

    fn set_entry(&mut self, i: usize, at: u32, next_key: u32, rec: u32, hash: u64) {
        self.entries(i).find_mut(at)[0] = HashInfo { next_key, rec, hash };
    }

    fn count_bucket(&mut self, i: usize, more: bool) {
        if let Index::Hash { hash_buckets, .. } = &mut self.keydef[i].index {
            *hash_buckets = if more { *hash_buckets + 1 } else { *hash_buckets - 1 };
        }
    }

    /// `hp_find_free_hash`: the entry behind the last one.
    fn find_free_hash(&mut self, i: usize) -> u32 {
        let records = self.records;
        let block = self.entries(i);
        if records >= block.last_allocated {
            let length = if block.is_full(records) {
                block.get_new_block()
            } else {
                0
            };
            block.last_allocated = records + 1;
            self.index_length += length;
        }
        records
    }

    /// `hp_movelink`: what points at `pos`, in the list that begins at `next_link`, points at `newlink` then.
    fn move_link(&mut self, i: usize, pos: u32, mut next_link: u32, newlink: u32) {
        loop {
            let next = self.entry(i, next_link).next_key;
            if next == pos {
                break;
            }
            next_link = next;
        }
        self.entries(i).find_mut(next_link)[0].next_key = newlink;
    }

    /// `hp_write_key`: the table grows by one place, whose entries are those of another; that list is split in two first.
    fn hp_write_key(&mut self, i: usize, record: &[u8], recpos: u32) -> HaResult<()> {
        let mut empty = self.find_free_hash(i);
        let (records, blength) = (u64::from(self.records), self.blength);
        let halfbuff = blength >> 1;
        let first_index = (records - halfbuff) as u32;
        let mut pos = first_index;
        if pos != empty {
            let mut flag = 0;
            // The last entry of the lower and of the higher list, with its record and hash number; it is written when the next is known.
            let (mut low, mut high) = ((0, 0, 0), (0, 0, 0));
            loop {
                let entry = self.entry(i, pos);
                if flag == 0 && hp_mask(entry.hash, blength, records) != first_index {
                    break;
                }
                if entry.hash & halfbuff == 0 {
                    if flag & LOWFIND == 0 {
                        if flag & HIGHFIND != 0 {
                            flag = LOWFIND | HIGHFIND;
                            low = (empty, entry.rec, 0);
                            empty = pos;
                        } else {
                            flag = LOWFIND | LOWUSED;
                            low = (pos, entry.rec, 0);
                        }
                    } else {
                        if flag & LOWUSED == 0 {
                            self.set_entry(i, low.0, pos, low.1, low.2);
                            flag = flag & HIGHFIND | LOWFIND | LOWUSED;
                        }
                        low = (pos, entry.rec, 0);
                    }
                    low.2 = entry.hash;
                } else {
                    if flag & HIGHFIND == 0 {
                        flag = flag & LOWFIND | HIGHFIND;
                        high = (empty, entry.rec, 0);
                        empty = pos;
                    } else {
                        if flag & HIGHUSED == 0 {
                            self.set_entry(i, high.0, pos, high.1, high.2);
                            flag = flag & LOWFIND | HIGHFIND | HIGHUSED;
                        }
                        high = (pos, entry.rec, 0);
                    }
                    high.2 = entry.hash;
                }
                if entry.next_key == NO_ENTRY {
                    break;
                }
                pos = entry.next_key;
            }
            if flag & (LOWFIND | HIGHFIND) == LOWFIND | HIGHFIND {
                self.count_bucket(i, true);
            }
            if flag & (LOWFIND | LOWUSED) == LOWFIND {
                self.set_entry(i, low.0, NO_ENTRY, low.1, low.2);
            }
            if flag & (HIGHFIND | HIGHUSED) == HIGHFIND {
                self.set_entry(i, high.0, NO_ENTRY, high.1, high.2);
            }
        }
        let hash = hp_rec_hashnr(&self.keydef[i].segs, record);
        let pos = hp_mask(hash, blength, records + 1);
        if pos == empty {
            self.set_entry(i, pos, NO_ENTRY, recpos, hash);
            self.count_bucket(i, true);
            return Ok(());
        }
        let there = self.entry(i, pos);
        self.set_entry(i, empty, there.next_key, there.rec, there.hash);
        let home = hp_mask(there.hash, blength, records + 1);
        if pos != home {
            // The entry that is there belongs to another list: it makes room.
            self.set_entry(i, pos, NO_ENTRY, recpos, hash);
            self.count_bucket(i, true);
            self.move_link(i, pos, home, empty);
            return Ok(());
        }
        self.set_entry(i, pos, empty, recpos, hash);
        let key = &self.keydef[i];
        if key.flag & HA_NOSAME != 0 && (key.flag & HA_NULL_PART_KEY == 0 || !hp_if_null_in_key(&key.segs, record)) {
            let mut at = empty;
            while at != NO_ENTRY {
                let entry = self.entry(i, at);
                if entry.hash == hash && hp_rec_key_equal(&key.segs, record, self.rec(entry.rec)) {
                    return Err(HaError::FOUND_DUPP_KEY);
                }
                at = entry.next_key;
            }
        }
        Ok(())
    }

    /// `hp_delete_key`: takes the entry out and puts the last one of the table in its place. `self.records` does not count the record.
    fn hp_delete_key(&mut self, info: &mut HpInfo, i: usize, record: &[u8], recpos: u32, flag: bool) -> HaResult<()> {
        let records = u64::from(self.records);
        let mut blength = self.blength;
        if records + 1 == blength {
            blength += blength;
        }
        let lastpos = self.records;
        let key_pos = hp_mask(hp_rec_hashnr(&self.keydef[i].segs, record), blength, records + 1);
        let (mut pos, mut before, mut last_ptr) = (key_pos, None, None);
        let mut entry = self.entry(i, pos);
        while entry.rec != recpos {
            if flag && hp_rec_key_equal(&self.keydef[i].segs, record, self.rec(entry.rec)) {
                last_ptr = Some((pos, entry.rec));
            }
            before = Some(pos);
            pos = entry.next_key;
            if pos == NO_ENTRY {
                return Err(HaError::CRASHED);
            }
            entry = self.entry(i, pos);
        }
        if flag {
            // The reader goes back to the entry before, so that the next one comes next.
            info.current_hash_ptr = last_ptr.map(|(at, _)| at);
            info.current_ptr = last_ptr.map(|(_, rec)| rec);
        }
        let mut empty = pos;
        if let Some(before) = before {
            self.entries(i).find_mut(before)[0].next_key = entry.next_key;
        } else if entry.next_key != NO_ENTRY {
            empty = entry.next_key;
            let next = self.entry(i, empty);
            self.set_entry(i, pos, next.next_key, next.rec, next.hash);
        } else {
            self.count_bucket(i, false);
        }
        if empty == lastpos {
            return Ok(());
        }
        let last = self.entry(i, lastpos);
        let pos = hp_mask(last.hash, self.blength, records);
        if pos == empty {
            self.set_entry(i, empty, last.next_key, last.rec, last.hash);
            return Ok(());
        }
        let there = self.entry(i, pos);
        let home = hp_mask(there.hash, self.blength, records);
        if pos != home {
            self.set_entry(i, empty, there.next_key, there.rec, there.hash);
            self.set_entry(i, pos, last.next_key, last.rec, last.hash);
            self.move_link(i, pos, home, empty);
            return Ok(());
        }
        // Two lists that become one, or one list already.
        let pos2 = hp_mask(last.hash, blength, records + 1);
        if pos2 == hp_mask(there.hash, blength, records + 1) {
            if pos2 != lastpos {
                self.set_entry(i, empty, last.next_key, last.rec, last.hash);
                self.move_link(i, lastpos, pos, empty);
                return Ok(());
            }
            if flag && pos2 == key_pos {
                info.current_ptr = None;
                info.current_hash_ptr = None;
            }
            self.set_entry(i, empty, last.next_key, last.rec, last.hash);
            self.move_link(i, pos, empty, there.next_key);
        } else {
            self.count_bucket(i, false);
            self.set_entry(i, empty, last.next_key, last.rec, last.hash);
            self.move_link(i, NO_ENTRY, empty, there.next_key);
        }
        self.entries(i).find_mut(pos)[0].next_key = empty;
        Ok(())
    }

    /// `hp_search`: 0 is the first record with the key, 1 the next after the current one, 2 the one before it, 3 the current one. Without one
    /// `info` has no current record.
    fn hp_search(&self, info: &mut HpInfo, i: usize, key: &[u8], mut nextflag: u32) -> HaResult<u32> {
        let segs = &self.keydef[i].segs;
        let old_nextflag = nextflag;
        let mut previous: Option<(u32, u32)> = None;
        if self.records > 0 {
            let records = u64::from(self.records);
            let mut pos = hp_mask(hp_hashnr(segs, key), self.blength, records);
            let mut first = true;
            while pos != NO_ENTRY {
                let entry = self.entry(i, pos);
                if hp_key_equal(segs, self.rec(entry.rec), key) {
                    let is_current = info.current_ptr == Some(entry.rec);
                    match nextflag {
                        0 => {
                            info.current_hash_ptr = Some(pos);
                            info.current_ptr = Some(entry.rec);
                            return Ok(entry.rec);
                        }
                        1 if is_current => nextflag = 0,
                        2 if is_current => {
                            info.current_hash_ptr = previous.map(|(at, _)| at);
                            info.current_ptr = previous.map(|(_, rec)| rec);
                            return info.current_ptr.ok_or(HaError::KEY_NOT_FOUND);
                        }
                        2 => previous = Some((pos, entry.rec)),
                        3 if is_current => {
                            info.current_hash_ptr = Some(pos);
                            return Ok(entry.rec);
                        }
                        _ => {}
                    }
                }
                // The place may have an entry of another list.
                if first && hp_mask(entry.hash, self.blength, records) != pos {
                    break;
                }
                first = false;
                pos = entry.next_key;
            }
        }
        if nextflag == 2 && info.current_ptr.is_none() {
            info.current_hash_ptr = previous.map(|(at, _)| at);
            info.current_ptr = previous.map(|(_, rec)| rec);
            return info.current_ptr.ok_or(HaError::KEY_NOT_FOUND);
        }
        info.current_hash_ptr = None;
        info.current_ptr = None;
        Err(if old_nextflag != 0 && nextflag != 0 {
            HaError::RECORD_CHANGED
        } else {
            HaError::KEY_NOT_FOUND
        })
    }

    /// `hp_search_next`: the next record in the list of the current one.
    fn hp_search_next(&self, info: &mut HpInfo, i: usize, key: &[u8], pos: u32) -> HaResult<u32> {
        let mut pos = self.entry(i, pos).next_key;
        while pos != NO_ENTRY {
            let entry = self.entry(i, pos);
            if hp_key_equal(&self.keydef[i].segs, self.rec(entry.rec), key) {
                info.current_hash_ptr = Some(pos);
                info.current_ptr = Some(entry.rec);
                return Ok(entry.rec);
            }
            pos = entry.next_key;
        }
        info.current_hash_ptr = None;
        info.current_ptr = None;
        Err(HaError::KEY_NOT_FOUND)
    }

    /// Searches the tree for `info.lastkey`.
    fn tree_search_last_key(&self, info: &mut HpInfo, i: usize, flag: RkeyFunction, search: Search) -> Option<u32> {
        let key = &self.keydef[i];
        let Index::Tree(tree) = &key.index else {
            unreachable!("asked for by the caller")
        };
        let (block, segs, own) = (&self.block, &key.segs, &info.lastkey[..]);
        let compare = |a: &TreeKey, rec| ha_key_cmp(segs, a, own, search, || block.address_order(rec), 0);
        tree.search_key(&mut info.path, flag, compare)
    }

    fn tree(&self, i: usize) -> Option<&Tree<TreeKey>> {
        match &self.keydef[i].index {
            Index::Tree(tree) => Some(tree),
            Index::Hash { .. } => None,
        }
    }

    /// `heap_rkey`
    pub fn rkey(&self, info: &mut HpInfo, record: &mut Record, i: usize, key: KeyRange) -> HaResult<()> {
        if i >= self.keys() {
            return Err(HaError::WRONG_INDEX);
        }
        info.lastinx = Some(i);
        info.current_record = u32::MAX;
        let keydef = &self.keydef[i];
        let found = if self.tree(i).is_some() {
            hp_rb_pack_key(&keydef.segs, &mut info.lastkey, key.key, key.keypart_map);
            info.last_find_flag = match key.flag {
                RkeyFunction::ReadAfterKey => RkeyFunction::ReadKeyOrNext,
                RkeyFunction::ReadBeforeKey => RkeyFunction::ReadKeyOrPrev,
                flag => flag,
            };
            let pos = self.tree_search_last_key(info, i, key.flag, Search::Find);
            pos.ok_or(HaError::KEY_NOT_FOUND)
        } else {
            self.hp_search(info, i, key.key, 0)
        };
        let Ok(pos) = found else {
            info.update = 0;
            return found.map(|_| ());
        };
        if self.tree(i).is_some() {
            info.current_ptr = Some(pos);
        } else {
            // MySQL leaves an older key there where only one row can have this one; the next read ends either way.
            info.lastkey.clear();
            info.lastkey.extend(&key.key[..keydef.length]);
        }
        self.copy_to(pos, record);
        info.update = HA_STATE_AKTIV;
        Ok(())
    }

    /// `heap_rfirst`
    pub fn rfirst(&self, info: &mut HpInfo, record: &mut Record, i: usize) -> HaResult<()> {
        info.lastinx = Some(i);
        if let Some(tree) = self.tree(i) {
            let pos = tree.search_edge(&mut info.path, false).ok_or(HaError::END_OF_FILE)?;
            info.current_ptr = Some(pos);
            self.copy_to(pos, record);
            info.lastkey.clear();
            info.update = HA_STATE_AKTIV;
            return Ok(());
        }
        if self.records == 0 {
            return Err(HaError::END_OF_FILE);
        }
        info.current_record = 0;
        info.current_hash_ptr = None;
        info.update = HA_STATE_PREV_FOUND;
        self.rnext(info, record)
    }

    /// `heap_rlast`
    pub fn rlast(&self, info: &mut HpInfo, record: &mut Record, i: usize) -> HaResult<()> {
        info.lastinx = Some(i);
        if let Some(tree) = self.tree(i) {
            let pos = tree.search_edge(&mut info.path, true).ok_or(HaError::END_OF_FILE)?;
            info.current_ptr = Some(pos);
            self.copy_to(pos, record);
            info.update = HA_STATE_AKTIV;
            return Ok(());
        }
        info.current_ptr = None;
        info.current_hash_ptr = None;
        info.update = HA_STATE_NEXT_FOUND;
        self.rprev(info, record)
    }

    /// `heap_rnext`
    pub fn rnext(&self, info: &mut HpInfo, record: &mut Record) -> HaResult<()> {
        let i = info.lastinx.ok_or(HaError::WRONG_INDEX)?;
        let found = if let Some(tree) = self.tree(i) {
            let pos = if !info.path.is_empty() {
                tree.search_next(&mut info.path, false)
            } else if info.lastkey.is_empty() {
                // The current record has been deleted, and it was the first.
                tree.search_edge(&mut info.path, false)
            } else {
                self.tree_search_last_key(info, i, info.last_find_flag, Search::Find)
            };
            if pos.is_some() {
                info.current_ptr = pos;
            }
            pos.ok_or(HaError::KEY_NOT_FOUND)
        } else {
            let key = std::mem::take(&mut info.lastkey);
            let found = match info.current_hash_ptr {
                Some(pos) => self.hp_search_next(info, i, &key, pos),
                None => match info.current_ptr {
                    None if info.update & HA_STATE_NEXT_FOUND != 0 => Err(HaError::KEY_NOT_FOUND),
                    None => self.hp_search(info, i, &key, 0),
                    Some(_) => self.hp_search(info, i, &key, 1),
                },
            };
            info.lastkey = key;
            found
        };
        self.end_read(info, record, found, HA_STATE_NEXT_FOUND)
    }

    /// `heap_rprev`
    pub fn rprev(&self, info: &mut HpInfo, record: &mut Record) -> HaResult<()> {
        let i = info.lastinx.ok_or(HaError::WRONG_INDEX)?;
        let found = if let Some(tree) = self.tree(i) {
            let pos = if !info.path.is_empty() {
                tree.search_next(&mut info.path, true)
            } else {
                self.tree_search_last_key(info, i, info.last_find_flag, Search::Same)
            };
            if pos.is_some() {
                info.current_ptr = pos;
            }
            pos.ok_or(HaError::KEY_NOT_FOUND)
        } else if info.current_ptr.is_some() || info.update & HA_STATE_NEXT_FOUND != 0 {
            let nextflag = if info.update & HA_STATE_DELETED != 0 { 3 } else { 2 };
            let key = std::mem::take(&mut info.lastkey);
            let found = self.hp_search(info, i, &key, nextflag);
            info.lastkey = key;
            found
        } else {
            Err(HaError::KEY_NOT_FOUND)
        };
        self.end_read(info, record, found, HA_STATE_PREV_FOUND)
    }

    /// The end of `heap_rnext` and `heap_rprev`.
    fn end_read(&self, info: &mut HpInfo, record: &mut Record, found: HaResult<u32>, way: u32) -> HaResult<()> {
        match found {
            Ok(pos) => {
                self.copy_to(pos, record);
                info.update = HA_STATE_AKTIV | way;
                Ok(())
            }
            Err(e) => {
                info.update = way;
                Err(if e == HaError::KEY_NOT_FOUND {
                    HaError::END_OF_FILE
                } else {
                    e
                })
            }
        }
    }

    /// `heap_scan`: the record behind `info.current_record`.
    #[inline]
    pub fn scan(&self, info: &mut HpInfo, record: &mut Record) -> HaResult<()> {
        let pos = info.current_record.wrapping_add(1);
        info.current_record = pos;
        if pos >= self.records + self.deleted {
            info.update = 0;
            return Err(HaError::END_OF_FILE);
        }
        info.current_ptr = Some(pos);
        self.read_current(info, record, pos)
    }

    fn read_current(&self, info: &mut HpInfo, record: &mut Record, pos: u32) -> HaResult<()> {
        info.update = HA_STATE_PREV_FOUND | HA_STATE_NEXT_FOUND;
        if self.is_deleted(pos) {
            return Err(HaError::RECORD_DELETED);
        }
        info.update |= HA_STATE_AKTIV;
        self.copy_to(pos, record);
        info.current_hash_ptr = None;
        Ok(())
    }

    /// `heap_position`: the address of the current record, 0 if there is none
    pub fn position(&self, info: &HpInfo) -> u64 {
        let current = info.current_ptr.filter(|_| info.update & HA_STATE_AKTIV != 0);
        current.map_or(0, |rec| self.block.address(rec))
    }

    /// `heap_rrnd`: the record at a position.
    pub fn rrnd(&self, info: &mut HpInfo, record: &mut Record, address: u64, record_no: u32) -> HaResult<()> {
        info.lastinx = None;
        let rec = self.block.record_at(address);
        info.current_ptr = rec;
        let Some(pos) = rec.filter(|&pos| pos < self.records + self.deleted) else {
            info.update = 0;
            return Err(HaError::END_OF_FILE);
        };
        self.read_current(info, record, pos)?;
        info.current_record = record_no;
        Ok(())
    }

    /// `hp_rb_records_in_range`; `None` if the index is no tree.
    pub fn rb_records_in_range(
        &self,
        info: &mut HpInfo,
        i: usize,
        min: Option<KeyRange>,
        max: Option<KeyRange>,
    ) -> Option<u64> {
        let tree = self.tree(i)?;
        info.lastinx = Some(i);
        let segs = &self.keydef[i].segs;
        let mut position = |range: KeyRange| {
            hp_rb_pack_key(segs, &mut info.recbuf, range.key, range.keypart_map);
            let own = &info.recbuf[..];
            tree.record_pos(range.flag, |a, _| ha_key_cmp(segs, a, own, Search::Find, || 0, 0))
        };
        let start = min.map_or(0, &mut position);
        let end = max.map_or(u64::from(tree.elements_in_tree) + 1, &mut position);
        if start == HA_POS_ERROR || end == HA_POS_ERROR {
            return Some(HA_POS_ERROR);
        }
        Some(match end {
            end if end < start => 0,
            end if end == start => 1,
            end => end - start,
        })
    }
}

/// `test_active`
fn active(info: &HpInfo) -> HaResult<u32> {
    let current = info.current_ptr.filter(|_| info.update & HA_STATE_AKTIV != 0);
    current.ok_or(HaError::NO_ACTIVE_RECORD)
}
