// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/handler.h, include/my_base.h.

//! The traits of a storage engine. What MySQL's `handler` does itself around the calls of an engine (`ha_rnd_next` around `rnd_next`) are
//! functions of `Table`, in `ha_table.rs`.

use crate::*;
use errors::HaError;
use session::{Reported, Thd};
use std::cmp::Ordering;
use std::sync::{Arc, RwLock};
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
    /// The share of the table that is in memory; `None` is not known.
    pub table_in_mem_estimate: Option<f64>,
    /// The same of each key (`KEY::m_in_memory_estimate`); empty when unknown.
    pub index_in_mem_estimate: Vec<f64>,
    /// `KEY::rec_per_key_float`: rows for one value of the first 1, 2, … parts of each key; negative when unknown.
    pub rec_per_key: Vec<Vec<f32>>,
}

/// `ts_command_type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TsCommandType {
    CreateTablespace,
    AlterTablespace,
    DropTablespace,
    CreateUndoTablespace,
    AlterUndoTablespace,
    DropUndoTablespace,
    CreateLogfileGroup,
    AlterLogfileGroup,
    DropLogfileGroup,
}

/// `ts_alter_tablespace_type`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TsAlterTablespaceType {
    #[default]
    NotDefined,
    AddFile,
    DropFile,
    Rename,
    Options,
    SetActive,
    SetInactive,
}

/// `HA_ADMIN_NOT_IMPLEMENTED`, which `alter_tablespace` may answer
pub const HA_ADMIN_NOT_IMPLEMENTED: HaError = HaError(-1);

/// `st_alter_tablespace`, without what only NDB reads
#[derive(Clone, Debug)]
pub struct StAlterTablespace {
    /// Of the tablespace or the logfile group
    pub name: String,
    pub ts_cmd_type: TsCommandType,
    pub ts_alter_tablespace_type: TsAlterTablespaceType,
    pub data_file_name: Option<String>,
    pub file_block_size: u64,
    pub autoextend_size: Option<u64>,
    /// `ENCRYPTION` is named.
    pub encryption: bool,
}

/// `ha_tablespace_statistics`, without what only NDB has
#[derive(Clone, Debug, Default)]
pub struct HaTablespaceStatistics {
    pub id: u64,
    pub type_: &'static str,
    pub free_extents: u64,
    pub total_extents: u64,
    pub extent_size: u64,
    pub initial_size: u64,
    /// `u64::MAX`: as far as it goes
    pub maximum_size: u64,
    pub autoextend_size: u64,
    pub data_free: u64,
    pub status: &'static str,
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
    /// `m_implicit_tablespace_autoextend_size`
    pub autoextend_size: u64,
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
    /// The engine has looked at the options already, in `prepare_inplace_alter_table`.
    pub options_checked: bool,
}

/// In `HaCreateInfo::options`
pub const HA_LEX_CREATE_TMP_TABLE: u32 = 1;

impl HaCreateInfo {
    pub fn is_temporary(&self) -> bool {
        self.options & HA_LEX_CREATE_TMP_TABLE != 0
    }
}

/// What an engine sees of the table and the session in a call: `handler::table`, `ha_thd()` and the members of `handler`.
pub struct HaContext<'a> {
    pub thd: &'a mut Thd,
    pub share: &'a Arc<TableShare>,
    pub read_set: &'a Bitmap,
    pub write_set: &'a Bitmap,
    /// Only the columns of the key are wanted (`TABLE::key_read`).
    pub key_read: bool,
    pub state: &'a mut HandlerState,
    /// `TABLE::next_number_field`: a row that is written may ask for the next AUTO_INCREMENT.
    pub next_number_field: Option<u16>,
    /// `autoinc_field_has_explicit_non_null_value`
    pub autoinc_is_explicit: bool,
    /// The condition that `idx_cond_push` took, with every read of that index: only rows on which it holds are given.
    pub index_cond: Option<&'a mut IndexCondition<'a>>,
    pub part_info: Option<&'a mut TablePartitions>,
}

/// `ICP_RESULT`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IcpResult {
    NoMatch,
    Match,
    OutOfRange,
}

/// How an engine orders positions, without the table.
pub type RefOrder = Box<dyn Fn(&[u8], &[u8]) -> Ordering>;

/// A pushed index condition: asked with the index columns of the row in place.
pub type IndexCondition<'a> = dyn FnMut(&mut Thd, &Record) -> Result<IcpResult, Reported> + 'a;

/// `handler::inited`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Inited {
    #[default]
    None,
    Index,
    Rnd,
    Sampling,
}

/// `end_range`: where a scan of an index ends.
#[derive(Clone, Debug, Default)]
pub struct EndRange {
    pub key: Vec<u8>,
    pub keypart_map: KeyPartMap,
    /// `key_compare_result_on_equal`: how a row with this very key counts.
    pub on_equal: Option<Ordering>,
    /// The scan goes down (`RANGE_SCAN_DESC`).
    pub descending: bool,
}

/// `Discrete_interval`: AUTO_INCREMENT values from `minimum` on; `maximum` is behind the last one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiscreteInterval {
    pub minimum: u64,
    pub maximum: u64,
}

/// The members of `handler` that are no engine's own.
#[derive(Clone, Debug, Default)]
pub struct HandlerState {
    pub inited: Inited,
    /// `MAX_KEY` where no index is read.
    pub active_index: u32,
    /// `None`: up to the end of the index.
    pub end_range: Option<EndRange>,
    pub eq_range: bool,
    /// The engine itself ends the scan at `end_range`.
    pub in_range_check_pushed_down: bool,
    pub next_insert_id: u64,
    /// The AUTO_INCREMENT that the row got; 0 if it had its own.
    pub insert_id_for_cur_row: u64,
    pub auto_inc_interval_for_cur_row: DiscreteInterval,
    pub auto_inc_intervals_count: u32,
    /// How many rows `start_bulk_insert` was told; 0 is not known.
    pub estimation_rows_to_insert: u64,
    /// `lex->bulk_insert_row_cnt`: the rows of INSERT … VALUES.
    pub bulk_insert_row_cnt: u64,
    pub cached_table_flags: TableFlags,
    pub lock_type: ExternalLock,
    /// What CHECK TABLE and its kind have to say (`mi_check_print_msg`): the type of each message and its text.
    pub admin_messages: Vec<(&'static str, String)>,
    /// `mark_trx_read_write` was called for this statement.
    pub trx_read_write: bool,
}

/// `F_UNLCK`, `F_RDLCK`, `F_WRLCK` as `external_lock` gets them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExternalLock {
    #[default]
    Unlock,
    Read,
    Write,
}

/// `HA_KEY_SWITCH_…`: what `disable_indexes` is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeySwitch {
    Nonuniq,
    All,
    NonuniqSave,
    AllSave,
}

// Flags of `Handler::open`.
pub const HA_OPEN_TMP_TABLE: u32 = 4;
pub const HA_OPEN_FOR_REPAIR: u32 = 32;
/// A temporary table of the server itself.
pub const HA_OPEN_INTERNAL_TABLE: u32 = 512;

/// `handler`: one opening of a table in an engine. An engine answers `Err(HaError::END_OF_FILE)` or `KEY_NOT_FOUND` where there is no row.
/// Everything a table may be without has a default that says so.
pub trait Handler: Send {
    fn table_type(&self) -> &'static str;
    fn table_flags(&self, thd: &Thd) -> TableFlags;
    /// Of key `idx`, for its first parts up to `part` (`all_parts`) or the part alone.
    fn index_flags(&self, share: &TableShare, idx: u32, part: u32, all_parts: bool) -> IndexFlags;
    fn max_supported_record_length(&self) -> u32 {
        HA_MAX_REC_LENGTH
    }
    fn max_supported_keys(&self) -> u32 {
        0
    }
    fn max_supported_key_parts(&self) -> u32 {
        MAX_REF_PARTS
    }
    fn max_supported_key_length(&self) -> u32 {
        MAX_KEY_LENGTH
    }
    fn max_supported_key_part_length(&self, _info: &HaCreateInfo) -> u32 {
        255
    }
    fn min_record_length(&self, _options: u64) -> u32 {
        1
    }
    /// Bytes that the engine wants behind the record.
    fn extra_rec_buf_length(&self) -> u32 {
        0
    }
    fn get_default_index_algorithm(&self) -> KeyAlgorithm {
        KeyAlgorithm::SeSpecific
    }
    fn is_index_algorithm_supported(&self, algorithm: KeyAlgorithm) -> bool {
        algorithm == KeyAlgorithm::SeSpecific
    }
    fn get_real_row_type(&self, info: &HaCreateInfo) -> RowType {
        if info.table_options & HA_OPTION_COMPRESS_RECORD != 0 {
            RowType::Compressed
        } else if info.table_options & HA_OPTION_PACK_RECORD != 0 {
            RowType::Dynamic
        } else {
            RowType::Fixed
        }
    }
    fn primary_key_is_clustered(&self) -> bool {
        false
    }
    /// Length of what `position` gives.
    fn ref_length(&self) -> u32;

    /// `name` is `TableShare::normalized_path`, `flags` are `HA_OPEN_…`.
    fn open(&mut self, cx: &mut HaContext, name: &str, flags: u32) -> HaResult<()>;
    fn close(&mut self) -> HaResult<()>;
    /// `external_lock`: a statement begins or ends (`Unlock`) with the table.
    fn external_lock(&mut self, _cx: &mut HaContext, _lock: ExternalLock) -> HaResult<()> {
        Ok(())
    }
    /// `start_stmt`: the same under LOCK TABLES.
    fn start_stmt(&mut self, _cx: &mut HaContext, _lock: ThrLockType) -> HaResult<()> {
        Ok(())
    }
    /// `store_lock`: hears how the statement uses the table, and gives the lock on the table that it needs. An engine that locks rows
    /// needs none (`lock_count` is 0) and keeps the type for itself. `Ignore` leaves the type as it is.
    fn store_lock(&mut self, _thd: &mut Thd, _lock_type: ThrLockType) -> Option<&mut ThrLockData> {
        None
    }
    /// `lock_descriptor().action`: what a read that locks does where a row is locked. Told before `store_lock`.
    fn set_locked_row_action(&mut self, _action: ThrLockedRowAction) {}
    /// The lock on rows that `store_lock` and `start_stmt` chose: `clone` gives it to the other handler.
    fn select_lock(&self) -> u32 {
        0
    }
    fn set_select_lock(&mut self, _lock: u32) {}
    /// `DsMrr_impl`: the ranges of an index can be read in the order of the rows.
    fn has_ds_mrr(&self) -> bool {
        false
    }
    /// `reset`: the statement is over.
    fn reset(&mut self) -> HaResult<()> {
        Ok(())
    }

    /// Before `rnd_next` (`scan`) or `rnd_pos`.
    fn rnd_init(&mut self, cx: &mut HaContext, scan: bool) -> HaResult<()>;
    fn rnd_end(&mut self) -> HaResult<()> {
        Ok(())
    }
    /// The next row in no order. `RECORD_DELETED`: there was none here, go on.
    fn rnd_next(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()>;
    fn rnd_pos(&mut self, cx: &mut HaContext, buf: &mut Record, pos: &[u8]) -> HaResult<()>;
    /// Writes the position of the current row, which is `record`, over `pos`.
    fn position(&mut self, share: &TableShare, record: &Record, pos: &mut Vec<u8>);
    fn cmp_ref(&self, a: &[u8], b: &[u8]) -> Ordering {
        a.cmp(b)
    }
    /// `cmp_ref` as a function that does not hold the table.
    fn ref_order(&self) -> RefOrder {
        Box::new(|a, b| a.cmp(b))
    }

    /// The reads that follow use index `cx.state.active_index`, which is `idx`.
    fn index_init(&mut self, _cx: &mut HaContext, _idx: u32, _sorted: bool) -> HaResult<()> {
        Ok(())
    }

    /// `ft_init`: a scan of the result that `ft_read` is then given begins.
    fn ft_init(&mut self, _cx: &mut HaContext) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    /// `ft_init_ext_with_hints`: searches `key`, which has the character set of the index, in key `inx`, or in any for `NO_SUCH_KEY`. An
    /// error has been reported.
    fn ft_init_ext_with_hints(
        &mut self,
        cx: &mut HaContext,
        _inx: u32,
        _key: &[u8],
        _cs: &'static CharsetInfo,
        _hints: &FtHints,
    ) -> Result<Box<dyn FtInfo>, Reported> {
        Err(cx.thd.my_error(errors::ER_TABLE_HAS_NO_FT, &[]))
    }
    /// `ft_read`: the next row by its rank. `END_OF_FILE` behind the last one.
    fn ft_read(&mut self, _cx: &mut HaContext, _ft: &mut dyn FtInfo, _buf: &mut Record) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    /// `m_prebuilt->fts_doc_id`: the document that the last row read is
    fn ft_doc_id(&self) -> u64 {
        0
    }
    fn index_end(&mut self) -> HaResult<()> {
        Ok(())
    }
    /// `index_read_map`
    fn index_read(&mut self, _cx: &mut HaContext, _buf: &mut Record, _key: KeyRange) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    /// `index_read_last_map`: the last row that begins with the key.
    fn index_read_last(&mut self, cx: &mut HaContext, buf: &mut Record, key: KeyRange) -> HaResult<()> {
        let flag = RkeyFunction::ReadPrefixLast;
        self.index_read(cx, buf, KeyRange { flag, ..key })
    }
    /// `index_read_idx_map`: one row of an index without `index_init`.
    fn index_read_idx(&mut self, cx: &mut HaContext, buf: &mut Record, idx: u32, key: KeyRange) -> HaResult<()> {
        let active = std::mem::replace(&mut cx.state.active_index, idx);
        let read = self.index_init(cx, idx, false).and_then(|()| {
            let read = self.index_read(cx, buf, key);
            read.and(self.index_end())
        });
        cx.state.active_index = active;
        read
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
    fn index_next_same(&mut self, cx: &mut HaContext, buf: &mut Record, key: &[u8]) -> HaResult<()> {
        self.index_next(cx, buf)?;
        let index = &cx.share.keys[cx.state.active_index as usize];
        if key_cmp_if_same(cx.thd.variables.sql_mode, buf, &cx.share.fields, index, key) {
            return Err(HaError::END_OF_FILE);
        }
        Ok(())
    }
    /// Takes a condition on the columns of index `idx`; answers whether it will be used (`HaContext::index_cond`).
    fn idx_cond_push(&mut self, _idx: u32) -> bool {
        false
    }
    fn cancel_pushed_idx_cond(&mut self) {}
    /// How many rows about are between two keys; `None` is the start or the end. `HA_POS_ERROR`: not known.
    fn records_in_range(
        &mut self,
        _cx: &mut HaContext,
        _idx: u32,
        _min: Option<KeyRange>,
        _max: Option<KeyRange>,
    ) -> u64 {
        10
    }

    /// An engine with AUTO_INCREMENT calls `cx.update_auto_increment` first.
    fn write_row(&mut self, _cx: &mut HaContext, _row: &mut Record) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn update_row(&mut self, _cx: &mut HaContext, _old: &Record, _new: &mut Record) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn delete_row(&mut self, _cx: &mut HaContext, _row: &Record) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    /// `checksum`, with `HA_HAS_CHECKSUM`
    fn checksum(&self) -> u32 {
        0
    }
    fn delete_all_rows(&mut self, _cx: &mut HaContext) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn truncate(&mut self, _cx: &mut HaContext, _dd_table: &mut dyn std::any::Any) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn start_bulk_insert(&mut self, _rows: u64) {}
    fn end_bulk_insert(&mut self, _cx: &mut HaContext) -> HaResult<()> {
        Ok(())
    }
    fn disable_indexes(&mut self, _mode: KeySwitch) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn enable_indexes(&mut self, _cx: &mut HaContext, _mode: KeySwitch) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn indexes_are_disabled(&self) -> bool {
        false
    }
    /// The first of `nb_desired` numbers and how many of them are reserved. The first is `u64::MAX` if there is no more.
    fn get_auto_increment(
        &mut self,
        cx: &mut HaContext,
        row: &Record,
        _offset: u64,
        _increment: u64,
        _nb_desired: u64,
    ) -> (u64, u64) {
        cx.get_auto_increment_by_index(self, row)
    }
    fn release_auto_increment(&mut self) {}
    /// Gives back the lock on the last row read: it did not match.
    fn unlock_row(&mut self) {}
    fn was_semi_consistent_read(&self) -> bool {
        false
    }
    fn try_semi_consistent_read(&mut self, _yes: bool) {}
    /// `column_bitmaps_signal`: `read_set` or `write_set` has changed while the table is in use.
    fn column_bitmaps_signal(&mut self) {}
    fn use_hidden_primary_key(&mut self) {}
    /// `init_table_handle_for_HANDLER`: the statement goes on with the scan of one before it.
    fn init_table_handle_for_handler(&mut self, _cx: &mut HaContext) {}

    /// `info(HA_STATUS_…)`: brings `stats` up to date.
    fn info(&mut self, cx: &mut HaContext, flag: u32) -> HaResult<()>;
    fn stats(&self) -> &HaStatistics;
    /// The keys that are kept up to date, bit by key number: ALTER TABLE … DISABLE KEYS takes some out.
    fn keys_in_use(&self) -> u64 {
        u64::MAX
    }
    /// `records`: counts all rows. `buf` is only used for it.
    fn records(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<u64> {
        let mut rows = 0;
        self.rnd_init(cx, true)?;
        let error = loop {
            if cx.thd.shared.killed() != session::KilledState::NotKilled {
                break HaError::QUERY_INTERRUPTED;
            }
            match self.rnd_next(cx, buf) {
                Ok(()) => rows += 1,
                Err(HaError::RECORD_DELETED) => {}
                Err(e) => break e,
            }
        };
        let end = self.rnd_end();
        if error != HaError::END_OF_FILE {
            return Err(error);
        }
        end.map(|()| rows)
    }
    /// The key a duplicate was found in (`errkey` after `info(HA_STATUS_ERRKEY)`), and the position of the row that has it.
    fn errkey(&self) -> Option<u32> {
        None
    }
    fn dup_ref(&self) -> &[u8] {
        &[]
    }
    fn extra(&mut self, _operation: HaExtra) -> HaResult<()> {
        Ok(())
    }
    /// `get_error_message`: the text of an error that only the engine knows, and whether it will pass.
    fn get_error_message(&self, _error: HaError) -> Option<(Vec<u8>, bool)> {
        None
    }
    /// The table and the key of a child whose foreign key a duplicate was found in.
    fn get_foreign_dup_key(&self) -> Option<(String, String)> {
        None
    }

    /// `check`: CHECK TABLE; `flags` are `T_…`.
    fn check(&mut self, _cx: &mut HaContext, _flags: u32) -> HaAdmin {
        HaAdmin::NotImplemented
    }
    /// `repair`: REPAIR TABLE.
    fn repair(&mut self, _cx: &mut HaContext, _flags: u32) -> HaAdmin {
        HaAdmin::NotImplemented
    }
    /// The part of `check_if_incompatible_data` about `AUTO_INCREMENT = value` of ALTER TABLE: whether only a copy can have it.
    fn needs_copy_for_auto_increment(&self, _value: u64) -> bool {
        false
    }
    fn analyze(&mut self, _cx: &mut HaContext, _flags: u32) -> HaAdmin {
        HaAdmin::NotImplemented
    }
    fn optimize(&mut self, _cx: &mut HaContext, _flags: u32) -> HaAdmin {
        HaAdmin::NotImplemented
    }
    /// `assign_to_keycache`: CACHE INDEX, for the keys of these names, or for all of them.
    fn assign_to_keycache(&mut self, _cx: &mut HaContext, _keys: Option<&[Vec<u8>]>, _key_cache: &str) -> HaAdmin {
        HaAdmin::NotImplemented
    }
    /// `preload_keys`: LOAD INDEX INTO CACHE.
    fn preload_keys(&mut self, _cx: &mut HaContext, _keys: Option<&[Vec<u8>]>, _ignore_leaves: bool) -> HaAdmin {
        HaAdmin::NotImplemented
    }
    /// The table was left in the middle of a change; the server repairs it when it opens it, if `auto_repair` says so.
    fn is_crashed(&self) -> bool {
        false
    }
    fn auto_repair(&self) -> bool {
        false
    }
    /// `check_and_repair`, before the table is used.
    fn check_and_repair(&mut self, _cx: &mut HaContext) -> bool {
        false
    }

    /// What reading the whole table costs, in reads of a page.
    fn scan_time(&self) -> f64 {
        self.stats().data_file_length as f64 / 4096.0 + 2.0
    }
    /// The same of `rows` rows in `ranges` ranges of an index.
    fn read_time(&self, _idx: u32, ranges: u32, rows: u64) -> f64 {
        (ranges as u64 + rows) as f64
    }
    /// The size of the engine's buffer; `None` is not known.
    fn get_memory_buffer_size(&self) -> Option<u64> {
        None
    }
}

// `HA_CHECK_OPT::flags` (include/my_check_opt.h).
flags!(u32:
    T_AUTO_INC = 0, T_AUTO_REPAIR = 1, T_BACKUP_DATA = 2, T_CALC_CHECKSUM = 3, T_CHECK = 4, T_CHECK_ONLY_CHANGED = 5,
    T_CREATE_MISSING_KEYS = 6, T_DONT_CHECK_CHECKSUM = 8, T_EXTEND = 9, T_FAST = 10, T_FORCE_CREATE = 11,
    T_FORCE_UNIQUENESS = 12, T_MEDIUM = 14, T_QUICK = 15, T_REP = 17, T_REP_BY_SORT = 18, T_RETRY_WITHOUT_QUICK = 20,
    T_SAFE_REPAIR = 21, T_SILENT = 22, T_SORT_INDEX = 23, T_STATISTICS = 25, T_VERY_SILENT = 29,
);

/// `HA_ADMIN_…`: how CHECK TABLE and its kind ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i8)]
pub enum HaAdmin {
    AlreadyDone = 1,
    Ok = 0,
    NotImplemented = -1,
    Failed = -2,
    Corrupt = -3,
    InternalError = -4,
    Invalid = -5,
    Reject = -6,
    TryAlter = -7,
    WrongChecksum = -8,
    NotBaseTable = -9,
    NeedsUpgrade = -10,
    NeedsAlter = -11,
    NeedsCheck = -12,
    StatsUpdErr = -13,
    NeedsDumpUpgrade = -14,
}

/// `HA_MAX_REC_LENGTH`
pub const HA_MAX_REC_LENGTH: u32 = 65535;

/// `ha_extra_function`: the ones the server still uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HaExtra {
    Normal,
    NoReadcheck,
    Keyread,
    NoKeyread,
    ForceReopen,
    Flush,
    ResetState,
    IgnoreDupKey,
    NoIgnoreDupKey,
    PrepareForDrop,
    PrepareForUpdate,
    ChangeKeyToUnique,
    ChangeKeyToDup,
    KeyreadPreserveFields,
    IgnoreNoKey,
    NoIgnoreNoKey,
    MarkAsLogTable,
    WriteCanReplace,
    WriteCannotReplace,
    DeleteCannotBatch,
    UpdateCannotBatch,
    InsertWithUpdate,
    PrepareForRename,
    Export,
    SecondarySortRowid,
    NoReadLocking,
    BeginAlterCopy,
    EndAlterCopy,
    NoAutoincLocking,
    EnableUniqueRecordFilter,
    DisableUniqueRecordFilter,
    EnableLockingRecord,
    ResetLockingRecord,
}

pub const HA_STATUS_POS: u32 = 1;
pub const HA_STATUS_NO_LOCK: u32 = 2;
pub const HA_STATUS_TIME: u32 = 4;
pub const HA_STATUS_CONST: u32 = 8;
pub const HA_STATUS_VARIABLE: u32 = 16;
pub const HA_STATUS_ERRKEY: u32 = 32;
pub const HA_STATUS_AUTO: u32 = 64;
pub const HA_STATUS_VARIABLE_EXTRA: u32 = 128;
pub const HA_STATUS_CONST_WHEN_UPDATED: u32 = 256;

/// `ha_stat_type`: what SHOW ENGINE asks
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HaStatType {
    EngineStatus,
    EngineLogs,
    EngineMutex,
}

/// `handlerton`: an engine.
pub trait Handlerton: Send + Sync + std::fmt::Debug {
    fn name(&self) -> &'static str;
    /// `show_status`: names and texts
    fn show_status(&self, _thd: &mut Thd, _stat: HaStatType) -> Vec<(String, String)> {
        Vec::new()
    }
    fn comment(&self) -> &'static str;
    /// `legacy_db_type`
    fn db_type(&self) -> u8;
    /// `HTON_…`
    fn flags(&self) -> u32 {
        0
    }
    /// `file_extensions`: of the keys, then of the rows.
    fn file_extensions(&self) -> &'static [&'static str] {
        &[]
    }
    /// `partition_flags() & HA_CAN_PARTITION`: it has tables with partitions.
    fn can_partition(&self) -> bool {
        false
    }
    /// The partitions of a table that are made and dropped while the others stay (`truncate_partition_low`, `alter_parts`): drops those of
    /// the numbers `drop` in `old`, then makes those of the numbers `create` in `new`. Both are tables of the dictionary. Without any, the
    /// table gets the AUTO_INCREMENT of `info`.
    #[allow(clippy::too_many_arguments)]
    fn change_partitions(
        &self,
        _thd: &mut Thd,
        _name: &str,
        _share: &Arc<TableShare>,
        _info: &HaCreateInfo,
        _old: &dyn std::any::Any,
        _new: &mut dyn std::any::Any,
        _drop: &[u32],
        _create: &[u32],
    ) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    /// `exchange_partition_low`: partition `part_id` of a table and another table take each other's place.
    fn exchange_partition(
        &self,
        _thd: &mut Thd,
        _name: &str,
        _swap_name: &str,
        _part_id: u32,
        _part_table: &mut dyn std::any::Any,
        _swap_table: &mut dyn std::any::Any,
    ) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    /// `is_valid_tablespace_name`: whether the statement may name it, or without one whether a table can be put there; why not is told.
    fn is_valid_tablespace_name(&self, _thd: &mut Thd, _command: Option<TsCommandType>, _name: &str) -> bool {
        true
    }
    /// `handlerton::alter_tablespace` is there.
    fn has_alter_tablespace(&self) -> bool {
        false
    }
    /// `alter_tablespace`: `old` and `new` are the dictionary's objects; into `new` the engine writes its private data.
    fn alter_tablespace(
        &self,
        _thd: &mut Thd,
        _info: &StAlterTablespace,
        _old: Option<&dyn std::any::Any>,
        _new: Option<&mut dyn std::any::Any>,
    ) -> HaResult<()> {
        Err(HaError::UNSUPPORTED)
    }
    /// `get_tablespace_statistics`, by the tablespace's private data in the dictionary; `None`: the engine has no such thing. An error
    /// has been reported.
    fn get_tablespace_statistics(
        &self,
        _thd: &mut Thd,
        _name: &str,
        _file_name: &str,
        _se_private_data: &dyn std::any::Any,
    ) -> Result<Option<HaTablespaceStatistics>, Reported> {
        Ok(None)
    }
    /// `create`: a handler that has not opened a table yet; `partitioned`: for a table with partitions.
    fn create_handler(&self, partitioned: bool) -> Box<dyn Handler>;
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
    /// `prepare` of an XA transaction
    fn prepare_xa(&self, _thd: &mut Thd, _xid: &XaXid) -> HaResult<()> {
        Ok(())
    }
    /// `replace_native_transaction_in_thd`
    fn detach_xa(&self, _thd: &mut Thd, _xid: &XaXid) {}
    /// `commit_by_xid`, `rollback_by_xid`; `None` for one that the engine does not have
    fn second_phase_xa(&self, _xid: &XaXid, _commits: bool) -> Option<HaResult<()>> {
        None
    }
    fn recover_xa(&self) -> Vec<XaXid> {
        Vec::new()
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
    /// Whether the locks on names taken after the savepoint may go: the engine then holds nothing on those tables.
    fn savepoint_rollback_can_release_mdl(&self, _thd: &mut Thd) -> bool {
        false
    }
    /// `START TRANSACTION WITH CONSISTENT SNAPSHOT`; `this` is the engine as `trans_register_ha` wants it.
    fn start_consistent_snapshot(&self, _thd: &mut Thd, _this: &Arc<dyn Handlerton>) -> HaResult<()> {
        Err(HaError::UNSUPPORTED)
    }
    fn close_connection(&self, _thd: &mut Thd) {}
    /// `sdi_set`, and without a text `sdi_delete`: the serialized form of an object (`key`: its kind and number) in a tablespace of the
    /// dictionary.
    fn sdi_set(
        &self,
        _thd: &mut Thd,
        _tablespace: &dyn std::any::Any,
        _key: (u32, u64),
        _sdi: Option<&[u8]>,
    ) -> HaResult<()> {
        Ok(())
    }
    fn drop_database(&self, _path: &str) {}
    /// `handler::check_if_supported_inplace_alter`. `old` and `new` are the dictionary's objects.
    fn check_if_supported_inplace_alter(
        &self,
        _thd: &mut Thd,
        _info: &mut AlterInplaceInfo,
        _old: &dyn std::any::Any,
        _new: &dyn std::any::Any,
    ) -> AlterInplaceResult {
        AlterInplaceResult::NotSupported
    }
    /// The part of `prepare_inplace_alter_table` about the options of the table, also where a new one is made (`rebuilds`)
    fn prepare_inplace_alter_table(
        &self,
        _thd: &mut Thd,
        _info: &AlterInplaceInfo,
        _new: &dyn std::any::Any,
    ) -> HaResult<()> {
        Ok(())
    }
    /// `prepare_inplace_alter_table` to `commit_inplace_alter_table`, where the engine makes no new table (`rebuilds`): writes its
    /// private data into `new`.
    fn inplace_alter_table(
        &self,
        _thd: &mut Thd,
        _info: &AlterInplaceInfo,
        _old: &dyn std::any::Any,
        _new: &mut dyn std::any::Any,
    ) -> HaResult<()> {
        Err(HaError::UNSUPPORTED)
    }
    /// `dd_implicit_alter_tablespace`: `AUTOEXTEND_SIZE` of the tablespaces that are the table's own, where no new table is made
    fn alter_autoextend_size(&self, _thd: &mut Thd, _table: &dyn std::any::Any, _size: u64) -> HaResult<()> {
        Ok(())
    }
    /// Whether the dictionary's tables cannot be changed
    fn is_dict_readonly(&self) -> bool {
        false
    }
    /// Whether a statement that would change one of them is refused: `high_level_read_only`
    fn is_high_level_read_only(&self) -> bool {
        false
    }
    /// `dict_recover`, the first part: the tables of the dictionary are known to the engine, and nobody has read them yet. What a crash
    /// interrupted there is undone.
    fn recover_dictionary(&self) -> HaResult<()> {
        Ok(())
    }
    /// The dictionary writes what the session with this number has changed, and commits with `dd_thd` next: what the engine has to
    /// remember of it goes along (`trx_t` of the DDL).
    fn ddl_commits(&self, _dd_thd: &mut Thd, _of: u32) -> HaResult<()> {
        Ok(())
    }
    /// `handlerton::post_ddl`: the statement has ended, and the dictionary has its changes or has not.
    fn post_ddl(&self, _thd: &mut Thd, _committed: bool) {}
    /// `binlog_group_flush`: the group commit of the binary log asks, and the engine does what its settings say; else all goes to the
    /// disk.
    fn flush_logs(&self, _binlog_group_flush: bool) -> HaResult<()> {
        Ok(())
    }
    fn panic(&self) -> HaResult<()> {
        Ok(())
    }
}

pub const HTON_CLOSE_CURSORS_AT_COMMIT: u32 = 1;
pub const HTON_ALTER_NOT_SUPPORTED: u32 = 1 << 1;
pub const HTON_CAN_RECREATE: u32 = 1 << 2;
pub const HTON_HIDDEN: u32 = 1 << 3;
pub const HTON_NOT_USER_SELECTABLE: u32 = 1 << 5;
pub const HTON_TEMPORARY_NOT_SUPPORTED: u32 = 1 << 6;
pub const HTON_SUPPORT_LOG_TABLES: u32 = 1 << 7;
pub const HTON_NO_PARTITION: u32 = 1 << 8;
pub const HTON_NO_BINLOG_ROW_OPT: u32 = 1 << 9;
pub const HTON_SUPPORTS_EXTENDED_KEYS: u32 = 1 << 10;
pub const HTON_SUPPORTS_FOREIGN_KEYS: u32 = 1 << 11;
pub const HTON_SUPPORTS_ATOMIC_DDL: u32 = 1 << 12;
pub const HTON_SUPPORTS_PACKED_KEYS: u32 = 1 << 13;
pub const HTON_IS_SECONDARY_ENGINE: u32 = 1 << 14;
pub const HTON_SUPPORTS_SECONDARY_ENGINE: u32 = 1 << 15;
pub const HTON_SUPPORTS_TABLE_ENCRYPTION: u32 = 1 << 16;
pub const HTON_SUPPORTS_ENGINE_ATTRIBUTE: u32 = 1 << 17;
pub const HTON_SUPPORTS_GENERATED_INVISIBLE_PK: u32 = 1 << 18;
pub const HTON_NO_TRIGGER_SUPPORT: u32 = 1 << 20;
pub const HTON_SUPPORTS_EXTERNAL_SOURCE: u32 = 1 << 21;
pub const HTON_SUPPORTS_BULK_LOAD: u32 = 1 << 22;
pub const HTON_NO_DEFAULT_ENGINE_SUPPORT: u32 = 1 << 24;

// `legacy_db_type`
pub const DB_TYPE_HEAP: u8 = 6;
pub const DB_TYPE_MYISAM: u8 = 9;
pub const DB_TYPE_MRG_MYISAM: u8 = 10;
pub const DB_TYPE_INNODB: u8 = 12;
pub const DB_TYPE_EXAMPLE_DB: u8 = 15;
pub const DB_TYPE_ARCHIVE_DB: u8 = 16;
pub const DB_TYPE_CSV_DB: u8 = 17;
pub const DB_TYPE_BLACKHOLE_DB: u8 = 19;
pub const DB_TYPE_PERFORMANCE_SCHEMA: u8 = 28;
pub const DB_TYPE_TEMPTABLE: u8 = 29;

/// `installed_htons`, `hton2plugin`: the engines of this server.
static INSTALLED: RwLock<Vec<Arc<dyn Handlerton>>> = RwLock::new(Vec::new());

/// `ha_initialize_handlerton`: the program adds its engines when it starts, and a test those that it needs. One of the same type takes the place of
/// the other.
pub fn ha_install_engine(engine: Arc<dyn Handlerton>) {
    let mut installed = INSTALLED.write().unwrap();
    installed.retain(|e| e.db_type() != engine.db_type());
    installed.push(engine);
}

/// `ha_finalize_handlerton`
pub fn ha_remove_engine(name: &str) {
    INSTALLED
        .write()
        .unwrap()
        .retain(|e| !e.name().eq_ignore_ascii_case(name));
}

/// All engines, in the order in which they came.
pub fn installed_engines() -> Vec<Arc<dyn Handlerton>> {
    INSTALLED.read().unwrap().clone()
}

/// `ha_resolve_by_name`: an engine by its name, or an old name of it, in any case.
pub fn ha_resolve_by_name(name: &str) -> Option<Arc<dyn Handlerton>> {
    // `sys_table_aliases`
    let aliases = [("INNOBASE", "INNODB"), ("HEAP", "MEMORY"), ("MERGE", "MRG_MYISAM")];
    let alias = aliases.iter().find(|a| a.0.eq_ignore_ascii_case(name));
    let name = alias.map_or(name, |a| a.1);
    let installed = INSTALLED.read().unwrap();
    installed.iter().find(|e| e.name().eq_ignore_ascii_case(name)).cloned()
}

/// `ha_resolve_by_legacy_type`
pub fn ha_resolve_by_legacy_type(db_type: u8) -> Option<Arc<dyn Handlerton>> {
    let installed = INSTALLED.read().unwrap();
    installed.iter().find(|e| e.db_type() == db_type).cloned()
}

/// In `HaCreateInfo::used_fields`: the statement names the option.
pub const HA_CREATE_USED_AUTOEXTEND_SIZE: u64 = 1 << 35;

// `HA_OPTION_…`: options of CREATE TABLE.
pub const HA_OPTION_PACK_RECORD: u64 = 1;
pub const HA_OPTION_PACK_KEYS: u64 = 2;
pub const HA_OPTION_COMPRESS_RECORD: u64 = 4;
pub const HA_OPTION_CHECKSUM: u64 = 32;
pub const HA_OPTION_DELAY_KEY_WRITE: u64 = 64;
pub const HA_OPTION_NO_PACK_KEYS: u64 = 128;
pub const HA_OPTION_STATS_PERSISTENT: u64 = 4096;
pub const HA_OPTION_NO_STATS_PERSISTENT: u64 = 8192;
pub const HA_OPTION_READ_ONLY_DATA: u64 = 32768;
pub const HA_OPTION_NO_CHECKSUM: u64 = 1 << 17;
pub const HA_OPTION_NO_DELAY_KEY_WRITE: u64 = 1 << 18;

/// The engine of a table that lives in one record only (`TABLE::file` is no pointer there): it has no rows, and nothing may be asked of it.
#[derive(Debug, Default)]
pub struct NoEngine(HaStatistics);

impl Handler for NoEngine {
    fn table_type(&self) -> &'static str {
        "none"
    }
    fn table_flags(&self, _: &Thd) -> TableFlags {
        0
    }
    fn index_flags(&self, _: &TableShare, _: u32, _: u32, _: bool) -> IndexFlags {
        0
    }
    fn ref_length(&self) -> u32 {
        0
    }
    fn open(&mut self, _: &mut HaContext, _: &str, _: u32) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn close(&mut self) -> HaResult<()> {
        Ok(())
    }
    fn rnd_init(&mut self, _: &mut HaContext, _: bool) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn rnd_next(&mut self, _: &mut HaContext, _: &mut Record) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn rnd_pos(&mut self, _: &mut HaContext, _: &mut Record, _: &[u8]) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn position(&mut self, _: &TableShare, _: &Record, _: &mut Vec<u8>) {}
    fn info(&mut self, _: &mut HaContext, _: u32) -> HaResult<()> {
        Ok(())
    }
    fn stats(&self) -> &HaStatistics {
        &self.0
    }
}

impl Handlerton for NoEngine {
    fn name(&self) -> &'static str {
        "none"
    }
    fn comment(&self) -> &'static str {
        ""
    }
    fn db_type(&self) -> u8 {
        0
    }
    fn create_handler(&self, _: bool) -> Box<dyn Handler> {
        Box::new(NoEngine::default())
    }
    fn create_table(
        &self,
        _: &mut Thd,
        _: &str,
        _: &Arc<TableShare>,
        _: &HaCreateInfo,
        _: &mut dyn std::any::Any,
    ) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn delete_table(&self, _: &mut Thd, _: &str, _: &dyn std::any::Any) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn rename_table(
        &self,
        _: &mut Thd,
        _: &str,
        _: &str,
        _: &dyn std::any::Any,
        _: &mut dyn std::any::Any,
    ) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
}
