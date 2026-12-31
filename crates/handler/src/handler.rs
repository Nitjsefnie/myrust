// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/handler.h, sql/handler.cc.

use crate::{Bitmap, KeyRange, LockType, Record, RkeyFunction, RowType, Table, TableShare};
use errors::HaError;
use session::{Reported, Thd};
use std::sync::Arc;
use strings::CharsetInfo;

pub type HaResult<T> = Result<T, HaError>;

/// `HA_POS_ERROR`
pub const HA_POS_ERROR: u64 = u64::MAX;

macro_rules! flags {
    ($t:ident: $($name:ident = $bit:expr),* $(,)?) => { $(pub const $name: $t = 1 << $bit;)* };
}

/// `handler::Table_flags`
pub type TableFlags = u64;
flags!(TableFlags:
    HA_NO_TRANSACTIONS = 0, HA_PARTIAL_COLUMN_READ = 1, HA_TABLE_SCAN_ON_INDEX = 2, HA_CAN_GEOMETRY = 4,
    HA_FAST_KEY_READ = 5, HA_REQUIRES_KEY_COLUMNS_FOR_DELETE = 6, HA_NULL_IN_KEY = 7, HA_DUPLICATE_POS = 8,
    HA_NO_BLOBS = 9, HA_CAN_INDEX_BLOBS = 10, HA_AUTO_PART_KEY = 11, HA_REQUIRE_PRIMARY_KEY = 12,
    HA_STATS_RECORDS_IS_EXACT = 13, HA_PRIMARY_KEY_IN_READ_INDEX = 15, HA_PRIMARY_KEY_REQUIRED_FOR_POSITION = 16,
    HA_CAN_RTREEKEYS = 17, HA_PRIMARY_KEY_REQUIRED_FOR_DELETE = 19, HA_NO_PREFIX_CHAR_KEYS = 20,
    HA_CAN_FULLTEXT = 21, HA_CAN_SQL_HANDLER = 22, HA_NO_AUTO_INCREMENT = 23, HA_HAS_CHECKSUM = 24,
    HA_FILE_BASED = 26, HA_NO_VARCHAR = 27, HA_CAN_BIT_FIELD = 28, HA_ANY_INDEX_MAY_BE_UNIQUE = 30,
    HA_NO_COPY_ON_ALTER = 31, HA_COUNT_ROWS_INSTANT = 32, HA_HAS_OWN_BINLOGGING = 33, HA_BINLOG_ROW_CAPABLE = 34,
    HA_BINLOG_STMT_CAPABLE = 35, HA_DUPLICATE_KEY_NOT_IN_ORDER = 36, HA_CAN_REPAIR = 37,
    HA_READ_BEFORE_WRITE_REMOVAL = 38, HA_CAN_FULLTEXT_EXT = 39, HA_READ_OUT_OF_SYNC = 40, HA_CAN_EXPORT = 41,
    HA_BLOCK_CONST_TABLE = 42, HA_CAN_FULLTEXT_HINTS = 43, HA_NO_READ_LOCAL_LOCK = 44,
    HA_ATTACHABLE_TRX_COMPATIBLE = 45, HA_GENERATED_COLUMNS = 46, HA_CAN_INDEX_VIRTUAL_GENERATED_COLUMN = 47,
    HA_DESCENDING_INDEX = 48, HA_BLOB_PARTIAL_UPDATE = 49, HA_SUPPORTS_GEOGRAPHIC_GEOMETRY_COLUMN = 50,
    HA_SUPPORTS_DEFAULT_EXPRESSION = 51, HA_UPDATE_NOT_SUPPORTED = 52, HA_DELETE_NOT_SUPPORTED = 53,
    HA_NO_INDEX_ACCESS = 54, HA_MULTI_VALUED_KEY_SUPPORT = 55,
);

/// What `Handler::index_flags` answers for a key.
pub type IndexFlags = u32;
flags!(IndexFlags:
    HA_READ_NEXT = 0, HA_READ_PREV = 1, HA_READ_ORDER = 2, HA_READ_RANGE = 3, HA_ONLY_WHOLE_INDEX = 4,
    HA_TABLE_SCAN_ON_NULL = 5, HA_KEYREAD_ONLY = 6, HA_KEY_SCAN_NOT_ROR = 7, HA_DO_INDEX_COND_PUSHDOWN = 8,
);

/// `ha_statistics`
#[derive(Clone, Debug, Default)]
pub struct HaStatistics {
    pub data_file_length: u64,
    pub max_data_file_length: u64,
    pub index_file_length: u64,
    pub max_index_file_length: u64,
    pub delete_length: u64,
    pub auto_increment_value: u64,
    pub records: u64,
    pub deleted: u64,
    pub mean_rec_length: u32,
    pub create_time: Option<i64>,
    pub check_time: Option<i64>,
    pub update_time: Option<i64>,
    pub block_size: u32,
    pub table_in_mem_estimate: f64,
    /// `KEY::rec_per_key_float`: rows for one value of the first 1, 2, … parts of each key; negative when unknown.
    pub rec_per_key: Vec<Vec<f32>>,
}

/// `HA_CREATE_INFO`: what `CREATE TABLE` says beside the columns and keys.
#[derive(Clone, Debug, Default)]
pub struct HaCreateInfo {
    pub table_charset: Option<&'static CharsetInfo>,
    pub default_table_charset: Option<&'static CharsetInfo>,
    pub db_type: Option<Arc<dyn Handlerton>>,
    pub row_type: RowType,
    pub max_rows: u64,
    pub min_rows: u64,
    pub avg_row_length: u32,
    pub auto_increment_value: u64,
    /// `HA_OPTION_…`
    pub table_options: u64,
    /// `HA_CREATE_USED_…`: what the statement named.
    pub used_fields: u64,
    pub key_block_size: u32,
    pub stats_sample_pages: u32,
    pub comment: Vec<u8>,
    pub compress: Vec<u8>,
    pub encrypt_type: Vec<u8>,
    pub connect_string: Vec<u8>,
    pub password: Vec<u8>,
    pub tablespace: Option<String>,
    pub data_file_name: Option<Vec<u8>>,
    pub index_file_name: Option<Vec<u8>>,
    pub secondary_engine: Option<Vec<u8>>,
    pub engine_attribute: Vec<u8>,
    pub secondary_engine_attribute: Vec<u8>,
    /// `HA_LEX_CREATE_TMP_TABLE` and friends.
    pub options: u32,
}

/// What an engine sees of the table and the session in a call: `handler::table` and `ha_thd()`.
pub struct HaContext<'a> {
    pub thd: &'a mut Thd,
    pub share: &'a Arc<TableShare>,
    pub read_set: &'a Bitmap,
    pub write_set: &'a Bitmap,
    /// Only the columns of the key are wanted (`TABLE::key_read`).
    pub key_read: bool,
}

/// `ICP_RESULT`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IcpResult {
    NoMatch,
    Match,
    OutOfRange,
}

/// A pushed index condition: asked with the index columns of the row in place.
pub type IndexCondition<'a> = dyn FnMut(&mut Thd, &Record) -> Result<IcpResult, Reported> + 'a;

/// `handler`: one opening of a table in an engine. An engine answers `Err(HaError::END_OF_FILE)` or `KEY_NOT_FOUND` where there is no row.
/// Everything a table may be without has a default that says so.
pub trait Handler: Send {
    fn table_type(&self) -> &'static str;
    fn table_flags(&self) -> TableFlags;
    fn index_flags(&self, share: &TableShare, idx: u32, part: u32, all_parts: bool) -> IndexFlags;
    fn max_supported_keys(&self) -> u32 {
        0
    }
    fn max_supported_key_length(&self) -> u32 {
        crate::MAX_KEY_LENGTH
    }
    fn max_supported_key_part_length(&self, _info: &HaCreateInfo) -> u32 {
        255
    }
    fn primary_key_is_clustered(&self) -> bool {
        false
    }
    /// Length of what `position` gives.
    fn ref_length(&self) -> u32;

    fn open(&mut self, cx: &mut HaContext, name: &str) -> HaResult<()>;
    fn close(&mut self) -> HaResult<()>;
    /// `external_lock`: a statement begins or ends (`Unlock`) with the table.
    fn external_lock(&mut self, _cx: &mut HaContext, _lock: LockType) -> HaResult<()> {
        Ok(())
    }
    /// `start_stmt`: the same under LOCK TABLES.
    fn start_stmt(&mut self, _cx: &mut HaContext, _lock: LockType) -> HaResult<()> {
        Ok(())
    }
    /// `reset`: the statement is over.
    fn reset(&mut self) -> HaResult<()> {
        Ok(())
    }

    fn rnd_init(&mut self, cx: &mut HaContext, scan: bool) -> HaResult<()>;
    fn rnd_end(&mut self) -> HaResult<()> {
        Ok(())
    }
    fn rnd_next(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()>;
    fn rnd_pos(&mut self, cx: &mut HaContext, buf: &mut Record, pos: &[u8]) -> HaResult<()>;
    /// Writes the position of the current row, which is `record`.
    fn position(&mut self, share: &TableShare, record: &Record, pos: &mut Vec<u8>);
    fn cmp_ref(&self, a: &[u8], b: &[u8]) -> std::cmp::Ordering {
        a.cmp(b)
    }

    fn index_init(&mut self, _cx: &mut HaContext, _idx: u32, _sorted: bool) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn index_end(&mut self) -> HaResult<()> {
        Ok(())
    }
    fn index_read(&mut self, _cx: &mut HaContext, _buf: &mut Record, _key: KeyRange) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn index_next(&mut self, _cx: &mut HaContext, _buf: &mut Record) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn index_prev(&mut self, _cx: &mut HaContext, _buf: &mut Record) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn index_first(&mut self, _cx: &mut HaContext, _buf: &mut Record) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn index_last(&mut self, _cx: &mut HaContext, _buf: &mut Record) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    /// The next row while it has the same leading bytes `key` as the last.
    fn index_next_same(&mut self, _cx: &mut HaContext, _buf: &mut Record, _key: &[u8]) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    /// Takes a condition on the columns of index `idx`; answers whether it will be used.
    fn idx_cond_push(&mut self, _idx: u32) -> bool {
        false
    }
    /// Reads on in the index and gives only rows on which `cond` holds.
    fn index_next_cond(&mut self, _cx: &mut HaContext, _buf: &mut Record, _cond: &mut IndexCondition) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn records_in_range(
        &mut self,
        _cx: &mut HaContext,
        _idx: u32,
        _min: Option<KeyRange>,
        _max: Option<KeyRange>,
    ) -> u64 {
        10
    }

    fn write_row(&mut self, _cx: &mut HaContext, _row: &mut Record) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn update_row(&mut self, _cx: &mut HaContext, _old: &Record, _new: &mut Record) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn delete_row(&mut self, _cx: &mut HaContext, _row: &Record) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn delete_all_rows(&mut self, _cx: &mut HaContext) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn start_bulk_insert(&mut self, _rows: u64) {}
    fn end_bulk_insert(&mut self) -> HaResult<()> {
        Ok(())
    }
    /// The first of `nb_desired` numbers and how many of them are reserved.
    fn get_auto_increment(
        &mut self,
        _cx: &mut HaContext,
        _offset: u64,
        _increment: u64,
        _nb_desired: u64,
    ) -> HaResult<(u64, u64)> {
        Err(HaError::WRONG_COMMAND)
    }
    fn release_auto_increment(&mut self) {}
    /// Gives back the lock on the last row read: it did not match.
    fn unlock_row(&mut self) {}
    fn was_semi_consistent_read(&self) -> bool {
        false
    }
    fn try_semi_consistent_read(&mut self, _yes: bool) {}

    /// `info(HA_STATUS_…)`
    fn info(&mut self, cx: &mut HaContext, flag: u32) -> HaResult<()>;
    fn stats(&self) -> &HaStatistics;
    /// `records`: counts all rows.
    fn records(&mut self, cx: &mut HaContext) -> HaResult<u64>;
    /// The key a duplicate was found in (`info(HA_STATUS_ERRKEY)`), and the position of the row that has it.
    fn errkey(&self) -> Option<u32> {
        None
    }
    fn dup_ref(&self) -> &[u8] {
        &[]
    }
    fn extra(&mut self, _operation: HaExtra) -> HaResult<()> {
        Ok(())
    }
}

/// `ha_extra_function`: the ones the server still uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HaExtra {
    Normal,
    Keyread,
    NoKeyread,
    IgnoreDupKey,
    NoIgnoreDupKey,
    WriteCanReplace,
    WriteCannotReplace,
    InsertWithUpdate,
    DeleteCannotBatch,
    UpdateCannotBatch,
    NoAutoincLocking,
    PrepareForRename,
    PrepareForDrop,
    ForceReopen,
    Flush,
    MarkAsLogTable,
    BeginAlterCopy,
    EndAlterCopy,
    NoReadLocking,
    EnableUniqueRecordFilter,
    DisableUniqueRecordFilter,
    KeyreadPreserveFields,
}

pub const HA_STATUS_POS: u32 = 1;
pub const HA_STATUS_NO_LOCK: u32 = 2;
pub const HA_STATUS_TIME: u32 = 4;
pub const HA_STATUS_CONST: u32 = 8;
pub const HA_STATUS_VARIABLE: u32 = 16;
pub const HA_STATUS_ERRKEY: u32 = 32;
pub const HA_STATUS_AUTO: u32 = 64;

/// `handlerton`: an engine.
pub trait Handlerton: Send + Sync + std::fmt::Debug {
    fn name(&self) -> &'static str;
    fn comment(&self) -> &'static str;
    /// `legacy_db_type`
    fn db_type(&self) -> u8;
    /// `HTON_…`
    fn flags(&self) -> u32 {
        0
    }
    fn create_handler(&self, share: &Arc<TableShare>) -> Box<dyn Handler>;
    /// `handler::create`. `dd_table` is the dictionary's object of the new table, into which the engine writes its private data.
    fn create_table(
        &self,
        thd: &mut Thd,
        name: &str,
        share: &Arc<TableShare>,
        info: &HaCreateInfo,
        dd_table: &mut dyn std::any::Any,
    ) -> HaResult<()>;
    fn delete_table(&self, thd: &mut Thd, name: &str, dd_table: &dyn std::any::Any) -> HaResult<()>;
    fn rename_table(
        &self,
        thd: &mut Thd,
        from: &str,
        to: &str,
        dd_from: &dyn std::any::Any,
        dd_to: &mut dyn std::any::Any,
    ) -> HaResult<()>;
    /// `commit(hton, thd, all)`: the statement, or with `all` the transaction.
    fn commit(&self, _thd: &mut Thd, _all: bool) -> HaResult<()> {
        Ok(())
    }
    fn rollback(&self, _thd: &mut Thd, _all: bool) -> HaResult<()> {
        Ok(())
    }
    fn prepare(&self, _thd: &mut Thd, _all: bool) -> HaResult<()> {
        Ok(())
    }
    fn savepoint_set(&self, _thd: &mut Thd, _name: &str) -> HaResult<()> {
        Err(HaError::UNSUPPORTED)
    }
    fn savepoint_rollback(&self, _thd: &mut Thd, _name: &str) -> HaResult<()> {
        Err(HaError::UNSUPPORTED)
    }
    fn savepoint_release(&self, _thd: &mut Thd, _name: &str) -> HaResult<()> {
        Ok(())
    }
    fn start_consistent_snapshot(&self, _thd: &mut Thd) -> HaResult<()> {
        Ok(())
    }
    fn close_connection(&self, _thd: &mut Thd) {}
    fn drop_database(&self, _path: &str) {}
    fn flush_logs(&self) -> HaResult<()> {
        Ok(())
    }
    fn panic(&self) -> HaResult<()> {
        Ok(())
    }
}

pub const HTON_CAN_RECREATE: u32 = 1 << 2;
pub const HTON_HIDDEN: u32 = 1 << 3;
pub const HTON_NOT_USER_SELECTABLE: u32 = 1 << 5;
pub const HTON_TEMPORARY_NOT_SUPPORTED: u32 = 1 << 6;
pub const HTON_SUPPORTS_FOREIGN_KEYS: u32 = 1 << 11;
pub const HTON_SUPPORTS_ATOMIC_DDL: u32 = 1 << 12;

/// The `ha_…` methods of MySQL's `handler`: the engine's call with the table around it.
impl Table {
    /// The engine, what it may see of the table, and the current record, apart from each other.
    #[inline]
    pub fn parts<'a>(&'a mut self, thd: &'a mut Thd) -> (&'a mut dyn Handler, HaContext<'a>, &'a mut [Record; 2]) {
        let cx = HaContext {
            thd,
            share: &self.share,
            read_set: &self.read_set,
            write_set: &self.write_set,
            key_read: self.key_read,
        };
        (&mut *self.file, cx, &mut self.record)
    }

    pub fn ha_rnd_init(&mut self, thd: &mut Thd, scan: bool) -> HaResult<()> {
        let (file, mut cx, _) = self.parts(thd);
        file.rnd_init(&mut cx, scan)
    }

    #[inline]
    pub fn ha_rnd_next(&mut self, thd: &mut Thd) -> HaResult<()> {
        let (file, mut cx, record) = self.parts(thd);
        file.rnd_next(&mut cx, &mut record[0])
    }

    pub fn ha_rnd_pos(&mut self, thd: &mut Thd, pos: &[u8]) -> HaResult<()> {
        let (file, mut cx, record) = self.parts(thd);
        file.rnd_pos(&mut cx, &mut record[0], pos)
    }

    pub fn ha_index_init(&mut self, thd: &mut Thd, idx: u32, sorted: bool) -> HaResult<()> {
        let (file, mut cx, _) = self.parts(thd);
        file.index_init(&mut cx, idx, sorted)
    }

    pub fn ha_index_read(&mut self, thd: &mut Thd, key: KeyRange) -> HaResult<()> {
        let (file, mut cx, record) = self.parts(thd);
        file.index_read(&mut cx, &mut record[0], key)
    }

    pub fn ha_index_next(&mut self, thd: &mut Thd) -> HaResult<()> {
        let (file, mut cx, record) = self.parts(thd);
        file.index_next(&mut cx, &mut record[0])
    }

    pub fn ha_write_row(&mut self, thd: &mut Thd) -> HaResult<()> {
        let (file, mut cx, record) = self.parts(thd);
        file.write_row(&mut cx, &mut record[0])
    }

    /// `record[1]` is the old row, `record[0]` the new one.
    pub fn ha_update_row(&mut self, thd: &mut Thd) -> HaResult<()> {
        let (file, mut cx, [new, old]) = self.parts(thd);
        file.update_row(&mut cx, old, new)
    }

    pub fn ha_delete_row(&mut self, thd: &mut Thd) -> HaResult<()> {
        let (file, mut cx, record) = self.parts(thd);
        file.delete_row(&mut cx, &record[0])
    }
}

/// The parts `index_read` may ask for that need a sorted index.
impl RkeyFunction {
    pub fn is_range(self) -> bool {
        !matches!(self, RkeyFunction::ReadKeyExact)
    }
}
