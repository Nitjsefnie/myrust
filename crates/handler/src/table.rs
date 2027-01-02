// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/table.h, sql/table.cc.

use crate::table_psi::TablePsi;
use crate::*;
use errors::HaError;
use session::{Reported, Thd};
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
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

/// `TABLE_SHARE`: a table as the dictionary describes it, the same for all who have it open. Never changed: DDL makes a new one, and a key
/// that a temporary table gets while the query is optimized makes one for its `Table` (`Table::add_tmp_key`). `TableShare::from_definition`
/// makes it.
#[derive(Clone, Debug)]
pub struct TableShare {
    pub db: String,
    pub table_name: String,
    /// `normalized_path`: under which name the engine knows it (`./db/table`).
    pub normalized_path: String,
    pub category: TableCategory,
    pub tmp_table: TmpTableType,
    pub db_type: Arc<dyn Handlerton>,
    pub partitioned: bool,
    /// How it is divided; the server gives it once it knows the columns.
    pub part_info: Option<Arc<PartitionInfo>>,
    pub fields: Vec<Field>,
    pub keys: Vec<Key>,
    /// `owner_of_tmp_keys`: the query block that adds keys to a temporary table now, and how many were there before; those are of
    /// blocks that have their plan.
    pub owner_of_tmp_keys: Option<(u32, u32)>,
    /// `MAX_KEY` when there is none.
    pub primary_key: u32,
    /// A row of default values.
    pub default_values: Record,
    pub null_bytes: u32,
    pub last_null_bit_pos: u32,
    pub null_fields: u32,
    pub reclength: u32,
    /// `stored_rec_length`: without the virtual columns at its end.
    pub stored_rec_length: u32,
    pub rec_buff_length: u32,
    pub blob_fields: u16,
    /// `vfields`: generated columns, `gen_def_field_count`: defaults that are expressions.
    pub vfields: u32,
    pub gen_def_field_count: u32,
    pub masking_policy_field_count: u32,
    pub table_charset: &'static CharsetInfo,
    pub row_type: RowType,
    pub real_row_type: RowType,
    pub comment: Vec<u8>,
    pub min_rows: u64,
    pub max_rows: u64,
    pub avg_row_length: u32,
    pub key_block_size: u32,
    pub stats_sample_pages: u32,
    /// `stats_auto_recalc`; `None` is the default.
    pub stats_auto_recalc: Option<bool>,
    /// `HA_OPTION_…`
    pub db_create_options: u64,
    pub db_options_in_use: u64,
    pub compress: Vec<u8>,
    pub encrypt_type: Vec<u8>,
    pub connect_string: Vec<u8>,
    pub secondary_engine: Option<Vec<u8>>,
    pub secondary_load: bool,
    pub engine_attribute: Vec<u8>,
    pub secondary_engine_attribute: Vec<u8>,
    /// The AUTO_INCREMENT field, the key that serves it and its place in that key: the number of the part, and the bytes before it.
    pub found_next_number_field: Option<u16>,
    pub next_number_index: u32,
    pub next_number_keypart: u32,
    pub next_number_key_offset: u32,
    /// The field `_rowid` stands for, counted from 1.
    pub rowid_field_offset: u16,
    pub keys_in_use: u64,
    pub visible_indexes: u64,
    pub keys_for_keyread: u64,
    pub max_key_length: u32,
    pub max_unique_length: u32,
    pub total_key_length: u32,
    /// The table has one row at most, by its definition.
    pub system: bool,
    pub crashed: bool,
    pub table_map_id: u64,
    pub tablespace: Option<String>,
    pub mysql_version: u32,
    /// What the engine keeps for all who have the table open (`Handler_share`).
    pub ha_share: std::sync::OnceLock<Arc<dyn std::any::Any + Send + Sync>>,
    /// `se_private_id`, `se_private_data` and the like: the dictionary's object, which only the `dd` crate and the engine read.
    pub dd_table: Option<Arc<dyn std::any::Any + Send + Sync>>,
    /// `foreign_key`, `foreign_key_parent`: what the checks need, in the form of the crate that makes them.
    pub foreign_keys: Option<Arc<dyn std::any::Any + Send + Sync>>,
    /// The engine or the server itself keeps a second equal row out of a temporary table.
    pub is_distinct: bool,
    /// How many have a temporary table of the server open; the last one drops it.
    pub tmp_open_count: Arc<AtomicU32>,
    pub users: ShareUsers,
}

impl TableShare {
    /// A table of an engine without anything in it.
    pub fn new(db_type: Arc<dyn Handlerton>) -> TableShare {
        TableShare {
            db: String::new(),
            table_name: String::new(),
            normalized_path: String::new(),
            category: TableCategory::User,
            tmp_table: TmpTableType::NoTmpTable,
            db_type,
            partitioned: false,
            part_info: None,
            fields: Vec::new(),
            keys: Vec::new(),
            owner_of_tmp_keys: None,
            primary_key: MAX_KEY,
            default_values: Record::default(),
            null_bytes: 0,
            last_null_bit_pos: 0,
            null_fields: 0,
            reclength: 0,
            stored_rec_length: 0,
            rec_buff_length: 0,
            blob_fields: 0,
            vfields: 0,
            gen_def_field_count: 0,
            masking_policy_field_count: 0,
            table_charset: strings::my_charset_utf8mb4_0900_ai_ci,
            row_type: RowType::Default,
            real_row_type: RowType::Default,
            comment: Vec::new(),
            min_rows: 0,
            max_rows: 0,
            avg_row_length: 0,
            key_block_size: 0,
            stats_sample_pages: 0,
            stats_auto_recalc: None,
            db_create_options: 0,
            db_options_in_use: 0,
            compress: Vec::new(),
            encrypt_type: Vec::new(),
            connect_string: Vec::new(),
            secondary_engine: None,
            secondary_load: false,
            engine_attribute: Vec::new(),
            secondary_engine_attribute: Vec::new(),
            found_next_number_field: None,
            next_number_index: 0,
            next_number_keypart: 0,
            next_number_key_offset: 0,
            rowid_field_offset: 0,
            keys_in_use: 0,
            visible_indexes: 0,
            keys_for_keyread: 0,
            max_key_length: 0,
            max_unique_length: 0,
            total_key_length: 0,
            system: false,
            crashed: false,
            table_map_id: 0,
            tablespace: None,
            mysql_version: 0,
            ha_share: std::sync::OnceLock::new(),
            dd_table: None,
            foreign_keys: None,
            is_distinct: false,
            tmp_open_count: Arc::default(),
            users: ShareUsers::default(),
        }
    }

    pub fn has_primary_key(&self) -> bool {
        self.primary_key != MAX_KEY
    }

    pub fn new_record(&self) -> Record {
        Record::new(self.reclength as usize, self.blob_fields as usize)
    }

    /// `usable_indexes`, with `optimizer_switch=use_invisible_indexes` all of them.
    pub fn usable_indexes(&self, use_invisible: bool) -> u64 {
        self.keys_in_use & if use_invisible { !0 } else { self.visible_indexes }
    }

    /// Whether the engine has one of the `HTON_…`.
    pub fn engine_has(&self, flag: u32) -> bool {
        self.db_type.flags() & flag != 0
    }
}

/// The items of an opened table: what its generated columns, defaults and CHECK constraints are computed with. A higher crate makes them.
pub trait ValueGenerators: Send {
    /// `update_generated_columns`: computes the generated columns that are in `columns`, or only the virtual ones of them, into the row.
    fn update_generated_columns(
        &mut self,
        thd: &mut Thd,
        row: &mut Record,
        columns: &Bitmap,
        virtual_only: bool,
    ) -> Result<(), Reported>;

    /// `gcol_info->expr_item`: the items (`item::Items`), and the number of the generated column's in them.
    fn expression(&self, column: u16) -> Option<(&dyn std::any::Any, u32)>;

    /// The value of the expression that is the column's default.
    fn store_default(&mut self, thd: &mut Thd, row: &mut Record, column: u16) -> Result<(), Reported>;

    /// The CHECK constraints: of an UPDATE only those on the columns that are changed.
    fn check_constraints(&mut self, thd: &mut Thd, row: &mut Record, changed: Option<&Bitmap>) -> Result<(), Reported>;
}

/// Opens the description of a table (`dd::Table`) without its engine, for an engine that has to compute virtual columns.
pub type UnpackTable = fn(&mut Thd, &Arc<dyn std::any::Any + Send + Sync>) -> Result<Table, Reported>;
/// A higher crate knows how.
pub static UNPACK_TABLE: std::sync::OnceLock<UnpackTable> = std::sync::OnceLock::new();

pub fn unpack_table(thd: &mut Thd, def: &Arc<dyn std::any::Any + Send + Sync>) -> Result<Table, Reported> {
    match UNPACK_TABLE.get() {
        Some(unpack) => unpack(thd, def),
        None => Err(thd.my_error(errors::ER_INTERNAL_ERROR, &["no expressions yet".into()])),
    }
}

// Bits of `Table::status`.
/// Nothing has been read yet.
pub const STATUS_NOT_STARTED: u8 = 1;
/// A search found no row, or there is no more.
pub const STATUS_NOT_FOUND: u8 = 2;
/// UPDATE of several tables has changed the row.
pub const STATUS_UPDATED: u8 = 16;
/// `null_row` is set.
pub const STATUS_NULL_ROW: u8 = 32;
/// DELETE from several tables has deleted the row.
pub const STATUS_DELETED: u8 = 64;

/// `TABLE`: one opening of a table, used by one statement at a time. What the optimizer notes about a table in a query stands in the query.
pub struct Table {
    pub share: Arc<TableShare>,
    /// `record[0]` is the current row, `record[1]` the one before a change.
    pub record: [Record; 2],
    pub read_set: Bitmap,
    /// The columns that the query names. `read_set` has also what virtual generated columns are computed from, which no buffer of rows needs.
    pub read_set_internal: Bitmap,
    pub write_set: Bitmap,
    /// The row is the all-NULL one of an outer join.
    pub null_row: bool,
    /// `STATUS_…`
    pub status: u8,
    pub key_read: bool,
    /// It is the inner table of an outer join.
    pub nullable: bool,
    /// `reginfo.lock_type`
    pub lock_type: ThrLockType,
    pub file: Box<dyn Handler>,
    pub state: HandlerState,
    /// `handler::ref`: what `position` wrote.
    pub position: Vec<u8>,
    /// The engine has made and opened it; a temporary table is made when it is filled.
    pub created: bool,
    /// `m_psi`
    pub psi: TablePsi,
    pub materialized: bool,
    /// The field an INSERT wants numbered (`next_number_field`), and whether the row has a value of its own for it.
    pub next_number_field: Option<u16>,
    pub autoinc_field_has_explicit_non_null_value: Cell<bool>,
    /// The columns that an INSERT has given values (`fields_set_during_insert`), if it asks.
    pub fields_set_during_insert: Option<Bitmap>,
    pub generators: Option<Box<dyn ValueGenerators>>,
    pub part_info: Option<Box<TablePartitions>>,
    /// The row that INSERT ... ON DUPLICATE KEY UPDATE could not write: what `VALUES(col)` reads.
    pub insert_values: Option<Box<Record>>,
    /// Its rows are not written to the binary log.
    pub no_replicate: bool,
    /// Of a temporary table: how many of its first columns belong to the query only, the hash number and the counter among them.
    pub hidden_field_count: u16,
    /// `hash_field`: the column with a hash number of the row or its group, where these cannot be a key themselves (`check_unique_fields`).
    pub hash_field: Option<u16>,
    /// The columns of GROUP BY, of which the table has each combination once.
    pub group: Option<Vec<u16>>,
    /// It is filled by INTERSECT or EXCEPT.
    pub set_op: Option<SetOperation>,
    /// More openings of the table that the statement made for itself (`handler::clone`); `None` while one is used.
    pub clones: Vec<Option<Box<Table>>>,
    /// `in_use`, of a table that others can open too. The last member: the engine has closed the table when this is dropped.
    pub in_use: Option<ShareUse>,
}

/// `TABLE::set_set_op`: how INTERSECT or EXCEPT works on a temporary table.
#[derive(Clone, Copy, Debug)]
pub struct SetOperation {
    /// The column that counts the equal rows.
    pub set_counter: u16,
    pub is_except: bool,
    pub last_operation_is_distinct: bool,
    /// Rows are found by a hash table in memory first (`uses_hash_map`), so that the table has no key.
    pub use_hash_map: bool,
}

impl Table {
    /// A table whose engine has not opened it: a temporary one before `Table::open_engine`, or one that lives in its record only.
    pub fn new(share: Arc<TableShare>) -> Table {
        let n = share.fields.len() as u32;
        let mut record = [share.new_record(), share.new_record()];
        for field in &share.fields {
            let _ = field.reset(&mut record[0]);
        }
        Table {
            record,
            read_set: Bitmap::new(n),
            read_set_internal: Bitmap::new(n),
            write_set: Bitmap::new(n),
            null_row: false,
            status: STATUS_NOT_STARTED | STATUS_NOT_FOUND,
            key_read: false,
            nullable: false,
            lock_type: ThrLockType::Unlock,
            file: share.db_type.create_handler(share.partitioned),
            state: HandlerState {
                active_index: MAX_KEY,
                ..HandlerState::default()
            },
            position: Vec::new(),
            created: false,
            psi: TablePsi::default(),
            materialized: false,
            next_number_field: None,
            autoinc_field_has_explicit_non_null_value: Cell::new(false),
            fields_set_during_insert: None,
            generators: None,
            part_info: None,
            insert_values: None,
            no_replicate: true,
            hidden_field_count: 0,
            hash_field: None,
            group: None,
            set_op: None,
            clones: Vec::new(),
            in_use: None,
            share,
        }
    }

    /// `open_table_from_share`: opens the table in its engine; the error is reported. `flags` are `HA_OPEN_…`. A table with generated columns,
    /// defaults that are expressions or CHECK constraints gets its `generators` from the caller.
    pub fn open(thd: &mut Thd, share: Arc<TableShare>, flags: u32) -> Result<Table, Reported> {
        Table::open_or_crashed(thd, share, flags, &mut false)
    }

    /// The same. `crashed`: the table is marked as crashed, and the engine can repair it (`TABLE_SHARE::crashed`).
    pub fn open_or_crashed(
        thd: &mut Thd,
        share: Arc<TableShare>,
        flags: u32,
        crashed: &mut bool,
    ) -> Result<Table, Reported> {
        let mut table = Table::new(share.clone());
        let table_flags = table.file.table_flags(thd);
        let unsupported = |thd: &mut Thd, code| Err(thd.my_error(code, &["Specified storage engine".into()]));
        if share.vfields > 0 && table_flags & HA_GENERATED_COLUMNS == 0 {
            return unsupported(thd, errors::ER_UNSUPPORTED_ACTION_ON_GENERATED_COLUMN);
        }
        if share.gen_def_field_count > 0 && table_flags & HA_SUPPORTS_DEFAULT_EXPRESSION == 0 {
            return unsupported(thd, errors::ER_UNSUPPORTED_ACTION_ON_DEFAULT_VAL_GENERATED);
        }
        if let Err(e) = table.open_engine(thd, flags) {
            *crashed = e == HaError::CRASHED_ON_USAGE && table.file.auto_repair() && flags & HA_OPEN_FOR_REPAIR == 0;
            return Err(match e {
                HaError::NO_SUCH_TABLE | HaError::TABLESPACE_MISSING => {
                    let args = [(&share.db).into(), (&share.table_name).into()];
                    thd.my_error(errors::ER_NO_SUCH_TABLE, &args)
                }
                HaError(libc::EMFILE) => {
                    let name = format!("{}.frm", share.normalized_path);
                    let text = e.text();
                    let args = [(&name).into(), e.0.into(), (&text).into()];
                    thd.my_error(errors::ER_CANT_OPEN_FILE, &args)
                }
                e => table.print_error(thd, e),
            });
        }
        table.created = true;
        table.psi = TablePsi::open(&share);
        table.no_replicate = share.tmp_table != TmpTableType::NoTmpTable
            || matches!(
                share.category,
                TableCategory::Dictionary | TableCategory::Log | TableCategory::RplInfo | TableCategory::Gtid
            )
            || table_flags & (HA_BINLOG_STMT_CAPABLE | HA_BINLOG_ROW_CAPABLE) == 0
            || table_flags & HA_HAS_OWN_BINLOGGING != 0;
        thd.shared.status.opened_tables.add(1);
        Ok(table)
    }

    /// `ha_open`
    pub fn open_engine(&mut self, thd: &mut Thd, flags: u32) -> HaResult<()> {
        let name = self.share.clone();
        let (file, mut cx, _) = self.parts(thd);
        file.open(&mut cx, &name.normalized_path, flags)?;
        let _ = self.file.extra(HaExtra::NoReadcheck);
        self.state.cached_table_flags = self.file.table_flags(thd);
        Ok(())
    }

    /// `ha_close`
    pub fn close(&mut self) -> HaResult<()> {
        self.file.close()
    }

    /// `TABLE::reset`, `clear_column_bitmaps`: a statement begins to use the table.
    pub fn reset(&mut self) {
        self.nullable = false;
        self.set_not_started();
        self.set_keyread(false);
        self.next_number_field = None;
        self.autoinc_field_has_explicit_non_null_value.set(false);
        self.read_set.clear_all();
        self.read_set_internal.clear_all();
        self.write_set.clear_all();
        self.fields_set_during_insert = None;
        self.insert_values = None;
        if let Some(part_info) = &mut self.part_info {
            part_info.reset();
        }
        self.record.iter_mut().for_each(Record::reset_states);
    }

    pub fn use_all_columns(&mut self) {
        self.read_set.set_all();
        self.read_set_internal.set_all();
        self.write_set.set_all();
        self.file.column_bitmaps_signal();
    }

    pub fn is_started(&self) -> bool {
        self.status & STATUS_NOT_STARTED == 0
    }

    pub fn set_not_started(&mut self) {
        (self.status, self.null_row) = (STATUS_NOT_STARTED | STATUS_NOT_FOUND, false);
    }

    pub fn set_found_row(&mut self) {
        (self.status, self.null_row) = (0, false);
    }

    pub fn set_no_row(&mut self) {
        (self.status, self.null_row) = (STATUS_NOT_FOUND, false);
    }

    pub fn has_row(&self) -> bool {
        self.status & STATUS_NOT_FOUND == 0
    }

    /// `set_null_row`: the row is the NULLs that an outer join gives.
    pub fn set_null_row(&mut self) {
        self.null_row = true;
        self.status |= STATUS_NULL_ROW;
        self.record[0].buf[..self.share.null_bytes as usize].fill(0xff);
    }

    pub fn reset_null_row(&mut self) {
        self.null_row = false;
        self.status &= !STATUS_NULL_ROW;
    }

    /// `save_null_flags`; `restore_null_flags` puts them back.
    pub fn null_flags(&self) -> &[u8] {
        &self.record[0].buf[..self.share.null_bytes as usize]
    }

    pub fn restore_null_flags(&mut self, saved: &[u8]) {
        self.record[0].buf[..saved.len()].copy_from_slice(saved);
    }

    /// `store_record(table, record[1])`: the row before a change.
    pub fn store_record(&mut self) {
        let [current, old] = &mut self.record;
        old.copy_from(current);
    }

    /// `restore_record(table, s->default_values)`
    pub fn restore_default_values(&mut self) {
        self.record[0].copy_from(&self.share.default_values);
    }

    pub fn set_keyread(&mut self, flag: bool) {
        if flag != self.key_read {
            self.key_read = flag;
            if self.created {
                let _ = self
                    .file
                    .extra(if flag { HaExtra::Keyread } else { HaExtra::NoKeyread });
            }
        }
    }

    /// `set_created`: the engine has made and opened a temporary table.
    pub fn set_created(&mut self) {
        if !self.created && self.key_read {
            let _ = self.file.extra(HaExtra::Keyread);
        }
        self.created = true;
    }

    /// `mark_columns_used_by_index_no_reset`: the columns of a key become ones that are read; `key_parts` is how many of its parts, 0 those
    /// that the user named.
    pub fn mark_columns_used_by_index(&mut self, idx: u32, key_parts: u32) {
        let key = &self.share.keys[idx as usize];
        let parts = if key_parts == 0 {
            key.user_parts()
        } else {
            &key.key_part[..key.actual_key_parts().min(key_parts as usize)]
        };
        for part in parts {
            self.read_set.set(part.field_index.into());
        }
    }

    /// `fts_doc_id_field`: the column that the user has made for the number of the document, of a table with a FULLTEXT index
    pub fn fts_doc_id_field(&self) -> Option<u16> {
        let share = &self.share;
        if self.state.cached_table_flags & HA_CAN_FULLTEXT_EXT == 0
            || !share.keys.iter().any(|k| k.flags & HA_FULLTEXT != 0)
        {
            return None;
        }
        let is_doc_id = |field: &Field| field.field_name == FTS_DOC_ID_COL_NAME;
        share.fields.iter().position(is_doc_id).map(|i| i as u16)
    }

    /// `prepare_for_position`: the engine's `position` may need the primary key.
    pub fn prepare_for_position(&mut self) {
        if self.state.cached_table_flags & HA_PRIMARY_KEY_REQUIRED_FOR_POSITION != 0 && self.share.has_primary_key() {
            self.mark_columns_used_by_index(self.share.primary_key, 0);
            self.file.column_bitmaps_signal();
        }
    }

    /// `mark_auto_increment_column`
    pub fn mark_auto_increment_column(&mut self) {
        let share = self.share.clone();
        let Some(field) = share.found_next_number_field else {
            return;
        };
        self.read_set.set(field.into());
        self.write_set.set(field.into());
        if share.next_number_keypart > 0 {
            self.mark_columns_used_by_index(share.next_number_index, 0);
        }
        self.file.column_bitmaps_signal();
    }

    /// `mark_columns_needed_for_delete`, but for triggers and the binary log. `logs_rows`: the binary log takes the rows.
    pub fn mark_columns_needed_for_delete(&mut self, logs_rows: bool) {
        self.mark_columns_of_keys(logs_rows, |field| field.flags & PART_KEY_FLAG != 0);
        self.mark_generated_columns(true);
    }

    /// `mark_columns_needed_for_update`, but for check constraints and the binary log. `merge_keys` are the keys with a changed column.
    pub fn mark_columns_needed_for_update(&mut self, logs_rows: bool, merge_keys: u64) {
        self.mark_columns_of_keys(logs_rows, |field| field.part_of_key & merge_keys != 0);
        self.mark_generated_columns(true);
    }

    /// `mark_columns_needed_for_insert`, with the same exceptions.
    pub fn mark_columns_needed_for_insert(&mut self) {
        self.mark_auto_increment_column();
        self.mark_generated_columns(false);
    }

    /// `mark_columns_per_binlog_row_image`: what the log takes of a changed row; `binlog_row_image` is 0 for MINIMAL, 1 for NOBLOB, 2 for FULL.
    pub fn mark_columns_per_binlog_row_image(&mut self, binlog_row_image: u64) {
        let share = self.share.clone();
        let has_key = share.has_primary_key();
        if !has_key {
            self.read_set.set_all();
        }
        match binlog_row_image {
            0 if has_key => self.mark_columns_used_by_index(share.primary_key, 0),
            0 => {}
            1 => {
                for field in &share.fields {
                    let is_blob = field.field_type() == FieldType::Blob;
                    if has_key && (!is_blob || field.flags & PRI_KEY_FLAG != 0) {
                        self.read_set.set(field.field_index.into());
                    }
                    if !is_blob {
                        self.write_set.set(field.field_index.into());
                    }
                }
            }
            _ => {
                self.read_set.set_all();
                self.write_set.set_all();
            }
        }
        self.file.column_bitmaps_signal();
    }

    /// What an engine must know of a row that it changes in its indexes or finds by its primary key.
    fn mark_columns_of_keys(&mut self, logs_rows: bool, is_needed: impl Fn(&Field) -> bool) {
        let share = self.share.clone();
        let flags = self.state.cached_table_flags;
        if flags & HA_REQUIRES_KEY_COLUMNS_FOR_DELETE != 0 {
            for field in share.fields.iter().filter(|f| is_needed(f)) {
                self.read_set.set(field.field_index.into());
            }
        }
        if flags & HA_PRIMARY_KEY_REQUIRED_FOR_DELETE != 0 {
            if share.has_primary_key() {
                self.mark_columns_used_by_index(share.primary_key, 0);
            } else if !logs_rows {
                self.file.use_hidden_primary_key();
                self.use_all_columns();
            }
        }
        self.file.column_bitmaps_signal();
    }

    /// `mark_generated_columns`: those that an UPDATE changes, or all for an INSERT.
    pub fn mark_generated_columns(&mut self, is_update: bool) {
        let share = self.share.clone();
        if share.vfields == 0 {
            return;
        }
        for field in &share.fields {
            let Some(generator) = &field.gcol_info else { continue };
            let indexed = field.is_virtual_gcol() && field.part_of_key | field.part_of_prefixkey | field.key_start != 0;
            if is_update && !indexed && !self.write_set.overlaps(&generator.base_columns) {
                continue;
            }
            self.write_set.set(field.field_index.into());
            self.mark_gcol_in_maps(field, generator);
            if is_update {
                self.read_set.set(field.field_index.into());
            }
        }
        self.file.column_bitmaps_signal();
    }

    /// `mark_gcol_in_maps`: a generated column needs what it is computed from.
    pub fn mark_gcol_in_maps(&mut self, field: &Field, generator: &ValueGenerator) {
        self.write_set.set(field.field_index.into());
        if field.is_array() {
            self.read_set.set(field.field_index.into());
        }
        for i in generator.base_columns.iter() {
            self.read_set.set(i);
            if self.share.fields[i as usize].is_virtual_gcol() {
                self.write_set.set(i);
            }
        }
    }

    /// `empty_result_table`: a temporary table is to be filled again.
    pub fn empty_result_table(&mut self, thd: &mut Thd) -> HaResult<()> {
        self.materialized = false;
        self.set_not_started();
        if !self.created {
            return Ok(());
        }
        self.ha_index_or_rnd_end()?;
        self.file.extra(HaExtra::ResetState)?;
        self.ha_delete_all_rows(thd)
    }

    /// `add_tmp_key`: gives a temporary table that its engine has not made yet a key of these columns, `<auto_key0>` and so on; `None` if
    /// it would be too long.
    pub fn add_tmp_key(&mut self, columns: &Bitmap) -> Option<u32> {
        const MI_MAX_KEY_LENGTH: u32 = 1000;
        assert!(!self.created);
        let parts: Vec<_> = columns
            .iter()
            .map(|i| KeyPart::init_from_field(&self.share.fields[i as usize]))
            .collect();
        let key_length = parts.iter().map(|p| u32::from(p.store_length)).sum();
        if key_length > MI_MAX_KEY_LENGTH {
            return None;
        }
        let share = Arc::make_mut(&mut self.share);
        let keyno = share.keys.len();
        for (n, part) in parts.iter().enumerate() {
            let field = &mut share.fields[part.field_index as usize];
            field.key_start |= u64::from(n == 0) << keyno;
            field.part_of_key |= 1 << keyno;
            field.part_of_sortkey |= 1 << keyno;
            field.flags |= PART_KEY_FLAG;
        }
        share.max_key_length = share.max_key_length.max(key_length);
        share.keys.push(Key {
            name: format!("<auto_key{keyno}>"),
            flags: HA_GENERATED_KEY,
            actual_flags: HA_GENERATED_KEY,
            user_defined_key_parts: parts.len() as u16,
            usable_key_parts: parts.len() as u16,
            key_part: parts,
            key_length,
            algorithm: KeyAlgorithm::Btree,
            ..Key::default()
        });
        Some(keyno as u32)
    }

    /// `move_tmp_key`, `drop_unused_tmp_keys`: only the keys in `keep` stay, numbered anew in their order.
    pub fn keep_tmp_keys(&mut self, keep: u64) {
        assert!(!self.created);
        let share = Arc::make_mut(&mut self.share);
        let kept: Vec<usize> = (0..share.keys.len()).filter(|&i| keep >> i & 1 != 0).collect();
        let renumber = |old: u64| {
            let bits = kept.iter().enumerate();
            bits.fold(0, |new, (to, &from)| new | (old >> from & 1) << to)
        };
        share.keys = kept.iter().map(|&i| share.keys[i].clone()).collect();
        share.owner_of_tmp_keys = None;
        for (i, key) in share.keys.iter_mut().enumerate() {
            key.name = format!("<auto_key{i}>");
        }
        for field in &mut share.fields {
            field.key_start = renumber(field.key_start);
            field.part_of_key = renumber(field.part_of_key);
            field.part_of_sortkey = renumber(field.part_of_sortkey);
            if field.part_of_key == 0 {
                field.flags &= !PART_KEY_FLAG;
            }
        }
    }
}
