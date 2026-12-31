// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/table.h.

use crate::{Bitmap, Field, Handler, Handlerton, Key, MAX_KEY, Record};
use std::sync::Arc;
use strings::CharsetInfo;

/// `row_type`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RowType {
    #[default]
    Default,
    Fixed,
    Dynamic,
    Compressed,
    Redundant,
    Compact,
    Paged,
}

/// `tmp_table_type`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TmpTableType {
    #[default]
    NoTmpTable,
    NonTransactional,
    Transactional,
    Internal,
    System,
}

/// `TABLE_CATEGORY`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TableCategory {
    #[default]
    User,
    Temporary,
    System,
    Information,
    Performance,
    Log,
    RplInfo,
    Gtid,
    Dictionary,
    AclTable,
}

/// `TABLE_SHARE`: a table as the dictionary describes it, the same for all who have it open. Never changed: DDL makes a new one.
#[derive(Debug)]
pub struct TableShare {
    pub db: String,
    pub table_name: String,
    /// `normalized_path`: under which name the engine knows it (`./db/table`).
    pub normalized_path: String,
    pub category: TableCategory,
    pub tmp_table: TmpTableType,
    pub db_type: Arc<dyn Handlerton>,
    pub fields: Vec<Field>,
    pub keys: Vec<Key>,
    /// `MAX_KEY` when there is none.
    pub primary_key: u32,
    /// A row of default values.
    pub default_values: Record,
    pub null_bytes: u32,
    pub reclength: u32,
    /// `stored_rec_length`: without the virtual columns at its end.
    pub stored_rec_length: u32,
    pub blob_fields: u16,
    pub table_charset: &'static CharsetInfo,
    pub row_type: RowType,
    pub comment: Vec<u8>,
    pub min_rows: u64,
    pub max_rows: u64,
    pub avg_row_length: u32,
    pub key_block_size: u32,
    /// `HA_OPTION_…`
    pub db_create_options: u32,
    /// The AUTO_INCREMENT field, the key that serves it and its place in that key.
    pub found_next_number_field: Option<u16>,
    pub next_number_index: u32,
    /// The field `_rowid` stands for, counted from 1.
    pub rowid_field_offset: u16,
    pub next_number_keypart: u32,
    pub keys_in_use: u64,
    pub visible_indexes: u64,
    pub keys_for_keyread: u64,
    pub table_map_id: u64,
    pub tablespace: Option<String>,
    pub mysql_version: u32,
    /// What the engine keeps for all who have the table open (`Handler_share`).
    pub ha_share: std::sync::OnceLock<Arc<dyn std::any::Any + Send + Sync>>,
    /// `se_private_id`, `se_private_data` and the like: the dictionary's object, which only the `dd` crate and the engine read.
    pub dd_table: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

impl TableShare {
    pub fn has_primary_key(&self) -> bool {
        self.primary_key != MAX_KEY
    }

    pub fn new_record(&self) -> Record {
        Record::new(self.reclength as usize, self.blob_fields as usize)
    }
}

/// `TABLE`: one opening of a table, used by one statement at a time. What the optimizer notes about a table in a query stands in the query.
pub struct Table {
    pub share: Arc<TableShare>,
    /// `record[0]` is the current row, `record[1]` the one before a change.
    pub record: [Record; 2],
    pub read_set: Bitmap,
    pub write_set: Bitmap,
    /// The row is the all-NULL one of an outer join.
    pub null_row: bool,
    /// `STATUS_NOT_FOUND` and friends.
    pub status: u8,
    pub key_read: bool,
    pub lock_type: LockType,
    pub file: Box<dyn Handler>,
}

/// `thr_lock_type`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum LockType {
    #[default]
    Unlock,
    ReadDefault,
    Read,
    ReadWithSharedLocks,
    ReadHighPriority,
    ReadNoInsert,
    WriteAllowWrite,
    WriteConcurrentDefault,
    WriteConcurrentInsert,
    WriteDefault,
    WriteLowPriority,
    Write,
    WriteOnly,
}
