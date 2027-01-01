// Copyright (c) 2015, 2026, Oracle and/or its affiliates.

//! The engine of the tables that the server computes. The rows are made when a statement reads the table. Every key is an order of the
//! rows, found when it is first asked for.

use errors::{ER_NOT_SUPPORTED_YET, ER_WRONG_PERFSCHEMA_USAGE, HaError};
use handler::*;
use mysys::my_time::{DATETIME_MAX_DECIMALS, MyTimeval, my_timestamp_to_binary};
use mysys::tztime::TimeZone;
use parking_lot::RwLock;
use session::{CheckFields, Reported, Thd};
use std::any::Any;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use strings::{SqlString, my_charset_bin, my_charset_utf8mb4_0900_ai_ci};

/// The value of a column.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Uint(u64),
    Int(i64),
    Double(f64),
    /// Of an ENUM the name.
    Text(Vec<u8>),
    /// Seconds since 1970, for a DATETIME in UTC.
    Datetime(i64),
    /// Microseconds since 1970, for a TIMESTAMP with a fraction.
    Micros(u64),
}

pub type Row = Vec<Value>;

pub fn text(s: impl AsRef<[u8]>) -> Value {
    Value::Text(s.as_ref().to_vec())
}

/// The value of an ENUM of YES and NO
pub(crate) fn yes_or_no(on: bool) -> Value {
    text(if on { "YES" } else { "NO" })
}

/// The columns of a row as texts
pub type Texts = Vec<Option<Vec<u8>>>;
pub(crate) type Change = fn(&mut Thd, Option<&Texts>, Option<&Texts>) -> HaResult<()>;

/// What a table shows, and what may be done to it. A statement is told of an error.
#[derive(Clone, Copy)]
pub struct StateTable {
    pub rows: fn(&mut Thd) -> Result<Vec<Row>, Reported>,
    /// TRUNCATE
    pub truncate: Option<fn(&mut Thd) -> Result<(), Reported>>,
    /// A row that UPDATE, INSERT (without the one before) or DELETE (without the one after) changes
    pub change: Option<Change>,
}

impl StateTable {
    pub const fn readonly(rows: fn(&mut Thd) -> Result<Vec<Row>, Reported>) -> StateTable {
        StateTable {
            rows,
            truncate: None,
            change: None,
        }
    }
}

static TABLES: RwLock<Option<HashMap<&'static str, StateTable>>> = RwLock::new(None);

/// A crate says how a table of its is filled: those of `information_schema` have names in upper case, those of `performance_schema` in lower.
pub fn register(name: &'static str, table: StateTable) {
    TABLES.write().get_or_insert_default().insert(name, table);
}

pub(crate) fn is_registered(name: &str) -> bool {
    find(name).is_some()
}

fn find(name: &str) -> Option<StateTable> {
    TABLES.read().as_ref()?.get(name).copied()
}

#[derive(Debug)]
pub struct ComputedHton {
    name: &'static str,
    comment: &'static str,
    db_type: u8,
    flags: u32,
}

/// The engine of `performance_schema`
pub const PERFORMANCE_SCHEMA: ComputedHton = ComputedHton {
    name: "PERFORMANCE_SCHEMA",
    comment: "Performance Schema",
    // DB_TYPE_PERFORMANCE_SCHEMA
    db_type: 28,
    flags: HTON_ALTER_NOT_SUPPORTED | HTON_TEMPORARY_NOT_SUPPORTED | HTON_NO_PARTITION,
};

/// That of the tables of `information_schema` that are no views; nobody sees it.
pub const INFORMATION_SCHEMA: ComputedHton = ComputedHton {
    name: "COMPUTED",
    comment: "Tables that the server computes",
    db_type: 0,
    flags: HTON_HIDDEN | HTON_NOT_USER_SELECTABLE | HTON_ALTER_NOT_SUPPORTED | HTON_TEMPORARY_NOT_SUPPORTED,
};

/// The rows of a table, and their order by each key.
struct Contents {
    rows: Vec<Record>,
    orders: Vec<OnceLock<Vec<u32>>>,
}

#[derive(Default)]
struct ComputedHandler {
    /// It is of `performance_schema`, where a key finds only what is equal to it.
    is_pfs: bool,
    contents: Option<Arc<Contents>>,
    /// The place of the last row that was read, in the rows or in the order of the index.
    place: Option<usize>,
    started: bool,
    row: usize,
    stats: HaStatistics,
}

/// Stores a value as the field has it.
fn store(thd: &mut Thd, field: &Field, row: &mut Record, value: Value) {
    if value == Value::Null {
        field.set_null(thd, row);
        let _ = field.reset(row);
        return;
    }
    field.set_notnull(row);
    match value {
        Value::Null => {}
        Value::Uint(v) => {
            let _ = field.store_int(thd, row, v as i64, true);
        }
        Value::Int(v) => {
            let _ = field.store_int(thd, row, v, false);
        }
        Value::Double(v) => {
            let _ = field.store_real(thd, row, v);
        }
        Value::Text(text) => {
            let is_binary = field.charset == my_charset_bin && field.field_type() != FieldType::Json;
            let cs = if is_binary {
                my_charset_bin
            } else {
                my_charset_utf8mb4_0900_ai_ci
            };
            let _ = field.store_str(thd, row, &text, cs);
        }
        Value::Micros(v) => {
            let (dec, v) = (u32::from(field.dec), v as i64);
            let unit = 10i64.pow(DATETIME_MAX_DECIMALS - dec);
            let tm = MyTimeval {
                tv_sec: v / 1_000_000,
                tv_usec: v % 1_000_000 / unit * unit,
            };
            my_timestamp_to_binary(&tm, &mut row.buf[field.offset as usize..], dec);
        }
        Value::Datetime(v) => {
            let _ = field.store_datetime(thd, row, &TimeZone::Utc.gmt_sec_to_TIME(v), 0);
        }
    }
}

impl Contents {
    fn new(thd: &mut Thd, share: &TableShare, rows: Vec<Row>) -> Contents {
        let saved = std::mem::replace(&mut thd.check_for_truncated_fields, CheckFields::Ignore);
        let mut records = Vec::with_capacity(rows.len());
        for row in rows {
            let mut record = share.new_record();
            for (field, value) in share.fields.iter().zip(row) {
                store(thd, field, &mut record, value);
            }
            records.push(record);
        }
        thd.check_for_truncated_fields = saved;
        Contents {
            rows: records,
            orders: share.keys.iter().map(|_| OnceLock::new()).collect(),
        }
    }

    fn order(&self, share: &TableShare, key: usize) -> &[u32] {
        self.orders[key].get_or_init(|| {
            let mut all = Bitmap::new(share.fields.len() as u32);
            all.set_all();
            let mut order: Vec<u32> = (0..self.rows.len() as u32).collect();
            let row = |i: &u32| &self.rows[*i as usize];
            order.sort_by(|a, b| key_rec_cmp(0, &share.fields, &all, &[&share.keys[key]], row(a), row(b)));
            order
        })
    }

    /// The rows of the index before and up to a key.
    fn bounds(&self, share: &TableShare, index: usize, key: &[u8]) -> (usize, usize) {
        let compare = |i: &u32| {
            let parts = share.keys[index].user_parts();
            key_cmp(0, &self.rows[*i as usize], &share.fields, parts, key, false)
        };
        let order = self.order(share, index);
        let first = order.partition_point(|i| compare(i) == Ordering::Less);
        let end = order.partition_point(|i| compare(i) != Ordering::Greater);
        (first, end)
    }
}

fn change(cx: &mut HaContext, old: Option<&Record>, new: Option<&Record>) -> HaResult<()> {
    let change = find(&cx.share.table_name).and_then(|t| t.change);
    let change = change.ok_or(HaError::WRONG_COMMAND)?;
    let mut texts = |row: &Record| -> HaResult<Texts> {
        let mut text = |field: &Field| {
            if field.is_null(row) {
                return Ok(None);
            }
            let mut text = SqlString::default();
            field.val_str_into(cx.thd, row, &mut text)?;
            Ok::<_, Reported>(Some(text.into_vec()))
        };
        let all: Result<Texts, Reported> = cx.share.fields.iter().map(&mut text).collect();
        all.map_err(|_| HaError::GENERIC)
    };
    let (old, new) = (old.map(&mut texts).transpose()?, new.map(&mut texts).transpose()?);
    // `ha_perfschema::print_error`
    change(cx.thd, old.as_ref(), new.as_ref()).map_err(|error| match error {
        HaError::WRONG_COMMAND => {
            cx.thd.my_error(ER_WRONG_PERFSCHEMA_USAGE, &[]);
            HaError::GENERIC
        }
        error => error,
    })
}

impl ComputedHandler {
    fn contents(&mut self, cx: &mut HaContext) -> HaResult<Arc<Contents>> {
        if let Some(contents) = &self.contents {
            return Ok(contents.clone());
        }
        let share = cx.share;
        let Some(table) = find(&share.table_name) else {
            let name = format!("{}.{}", share.db, share.table_name);
            cx.thd.my_error(ER_NOT_SUPPORTED_YET, &[(&name).into()]);
            return Err(HaError::GENERIC);
        };
        let rows = (table.rows)(cx.thd).map_err(|_| HaError::GENERIC)?;
        let contents = Arc::new(Contents::new(cx.thd, share, rows));
        self.contents = Some(contents.clone());
        Ok(contents)
    }

    /// Gives the row at a place in the order of the active index.
    fn give(&mut self, cx: &mut HaContext, buf: &mut Record, place: Option<usize>) -> HaResult<()> {
        let contents = self.contents(cx)?;
        let order = contents.order(cx.share, cx.state.active_index as usize);
        let row = *place.and_then(|p| order.get(p)).ok_or(HaError::END_OF_FILE)?;
        self.place = place;
        self.row = row as usize;
        buf.copy_from(&contents.rows[self.row]);
        Ok(())
    }
}

impl Handler for ComputedHandler {
    fn table_type(&self) -> &'static str {
        if self.is_pfs { PERFORMANCE_SCHEMA.name } else { "MEMORY" }
    }
    fn table_flags(&self, _: &Thd) -> TableFlags {
        if self.is_pfs {
            return HA_NO_TRANSACTIONS | HA_NO_AUTO_INCREMENT | HA_PRIMARY_KEY_REQUIRED_FOR_DELETE | HA_NULL_IN_KEY;
        }
        HA_NO_TRANSACTIONS
            | HA_CAN_GEOMETRY
            | HA_FAST_KEY_READ
            | HA_NULL_IN_KEY
            | HA_CAN_INDEX_BLOBS
            | HA_STATS_RECORDS_IS_EXACT
    }
    fn get_default_index_algorithm(&self) -> KeyAlgorithm {
        KeyAlgorithm::Hash
    }
    fn is_index_algorithm_supported(&self, algorithm: KeyAlgorithm) -> bool {
        algorithm == KeyAlgorithm::Hash
    }
    fn index_flags(&self, _: &TableShare, _: u32, _: u32, _: bool) -> IndexFlags {
        match self.is_pfs {
            true => HA_KEY_SCAN_NOT_ROR,
            false => HA_READ_NEXT | HA_READ_PREV | HA_READ_ORDER | HA_READ_RANGE | HA_KEY_SCAN_NOT_ROR,
        }
    }
    fn max_supported_keys(&self) -> u32 {
        MAX_KEY
    }
    fn max_supported_key_length(&self) -> u32 {
        MAX_KEY_LENGTH
    }
    fn max_supported_key_part_length(&self, _: &HaCreateInfo) -> u32 {
        MAX_KEY_LENGTH
    }
    fn ref_length(&self) -> u32 {
        8
    }
    fn open(&mut self, _: &mut HaContext, _: &str, _: u32) -> HaResult<()> {
        Ok(())
    }
    fn close(&mut self) -> HaResult<()> {
        Ok(())
    }
    fn reset(&mut self) -> HaResult<()> {
        self.contents = None;
        Ok(())
    }
    fn rnd_init(&mut self, cx: &mut HaContext, _: bool) -> HaResult<()> {
        (self.started, self.row) = (false, 0);
        self.contents(cx).map(|_| ())
    }
    fn rnd_next(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_rnd_next_count.add(1);
        let contents = self.contents(cx)?;
        let next = if self.started { self.row + 1 } else { 0 };
        buf.copy_from(contents.rows.get(next).ok_or(HaError::END_OF_FILE)?);
        (self.started, self.row) = (true, next);
        Ok(())
    }
    fn rnd_pos(&mut self, cx: &mut HaContext, buf: &mut Record, pos: &[u8]) -> HaResult<()> {
        cx.status().ha_read_rnd_count.add(1);
        let row = u64::from_le_bytes(pos.try_into().expect("a position of this engine")) as usize;
        buf.copy_from(self.contents(cx)?.rows.get(row).ok_or(HaError::KEY_NOT_FOUND)?);
        self.row = row;
        Ok(())
    }
    fn position(&mut self, _: &TableShare, _: &Record, pos: &mut Vec<u8>) {
        pos.clear();
        pos.extend((self.row as u64).to_le_bytes());
    }
    fn index_init(&mut self, cx: &mut HaContext, _: u32, _: bool) -> HaResult<()> {
        self.place = None;
        self.contents(cx).map(|_| ())
    }
    fn index_read(&mut self, cx: &mut HaContext, buf: &mut Record, key: KeyRange) -> HaResult<()> {
        cx.status().ha_read_key_count.add(1);
        let contents = self.contents(cx)?;
        let index = cx.state.active_index as usize;
        let (first, end) = contents.bounds(cx.share, index, key.key);
        use RkeyFunction::*;
        let place = match key.flag {
            ReadKeyExact | ReadPrefix => (first < end).then_some(first),
            ReadKeyOrNext => Some(first),
            ReadAfterKey => Some(end),
            ReadPrefixLast => (first < end).then(|| end - 1),
            ReadKeyOrPrev | ReadPrefixLastOrPrev => end.checked_sub(1),
            ReadBeforeKey => first.checked_sub(1),
            _ => return Err(HaError::WRONG_COMMAND),
        };
        let given = self.give(cx, buf, place);
        given.map_err(|_| HaError::KEY_NOT_FOUND)
    }
    fn index_next(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_next_count.add(1);
        let next = self.place.map(|p| p + 1);
        self.give(cx, buf, next)
    }
    fn index_prev(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_prev_count.add(1);
        let next = self.place.and_then(|p| p.checked_sub(1));
        self.give(cx, buf, next)
    }
    fn index_first(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_first_count.add(1);
        self.give(cx, buf, Some(0))
    }
    fn index_last(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_last_count.add(1);
        let last = self.contents(cx)?.rows.len().checked_sub(1);
        self.give(cx, buf, last)
    }
    fn write_row(&mut self, cx: &mut HaContext, new: &mut Record) -> HaResult<()> {
        change(cx, None, Some(new))
    }
    fn update_row(&mut self, cx: &mut HaContext, old: &Record, new: &mut Record) -> HaResult<()> {
        change(cx, Some(old), Some(new))
    }
    fn delete_row(&mut self, cx: &mut HaContext, old: &Record) -> HaResult<()> {
        change(cx, Some(old), None)
    }
    fn delete_all_rows(&mut self, cx: &mut HaContext) -> HaResult<()> {
        let truncate = find(&cx.share.table_name).and_then(|t| t.truncate);
        let truncate = truncate.ok_or(HaError::WRONG_COMMAND)?;
        truncate(cx.thd).map_err(|_| HaError::GENERIC)
    }
    fn truncate(&mut self, cx: &mut HaContext, _: &mut dyn Any) -> HaResult<()> {
        self.delete_all_rows(cx)
    }
    fn records_in_range(&mut self, cx: &mut HaContext, idx: u32, min: Option<KeyRange>, max: Option<KeyRange>) -> u64 {
        let Ok(contents) = self.contents(cx) else {
            return HA_POS_ERROR;
        };
        let bounds = |key: &KeyRange| contents.bounds(cx.share, idx as usize, key.key);
        let first = min.map_or(0, |key| match key.flag {
            RkeyFunction::ReadAfterKey => bounds(&key).1,
            _ => bounds(&key).0,
        });
        let end = max.map_or(contents.rows.len(), |key| match key.flag {
            RkeyFunction::ReadBeforeKey => bounds(&key).0,
            _ => bounds(&key).1,
        });
        end.saturating_sub(first) as u64
    }
    fn info(&mut self, cx: &mut HaContext, _: u32) -> HaResult<()> {
        // `get_row_count`: how many rows there is room for; nobody counts them for the optimizer.
        self.stats.records = match crate::row_count(&cx.share.table_name).filter(|_| self.is_pfs) {
            Some(count) => count,
            None => self.contents(cx)?.rows.len() as u64,
        };
        self.stats.mean_rec_length = cx.share.reclength;
        self.stats.rec_per_key = cx
            .share
            .keys
            .iter()
            .map(|key| {
                let parts = key.user_parts().len();
                let is_unique = |i: usize| key.is_unique() && i + 1 == parts;
                (0..parts).map(|i| if is_unique(i) { 1.0 } else { -1.0 }).collect()
            })
            .collect();
        Ok(())
    }
    fn stats(&self) -> &HaStatistics {
        &self.stats
    }
}

impl Handlerton for ComputedHton {
    fn name(&self) -> &'static str {
        self.name
    }
    fn comment(&self) -> &'static str {
        self.comment
    }
    fn db_type(&self) -> u8 {
        self.db_type
    }
    fn flags(&self) -> u32 {
        self.flags
    }
    fn create_handler(&self, _: bool) -> Box<dyn Handler> {
        Box::new(ComputedHandler {
            is_pfs: self.db_type == PERFORMANCE_SCHEMA.db_type,
            ..ComputedHandler::default()
        })
    }
    /// Only the tables that there are can be made, and nothing has to be done for them.
    fn create_table(
        &self,
        thd: &mut Thd,
        _: &str,
        share: &Arc<TableShare>,
        _: &HaCreateInfo,
        _: &mut dyn Any,
    ) -> HaResult<()> {
        if crate::pfs_tables().any(|t| share.table_name.eq_ignore_ascii_case(t.name)) {
            return Ok(());
        }
        if self.db_type != PERFORMANCE_SCHEMA.db_type {
            return Err(HaError::WRONG_COMMAND);
        }
        thd.my_error(ER_WRONG_PERFSCHEMA_USAGE, &[]);
        Err(HaError::GENERIC)
    }
    fn delete_table(&self, _: &mut Thd, _: &str, _: &dyn Any) -> HaResult<()> {
        Ok(())
    }
    fn rename_table(&self, _: &mut Thd, _: &str, _: &str, _: &dyn Any, _: &mut dyn Any) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
}

/// A table that a component or plugin brings. Its rows are [`register`]ed once.
pub struct LoadableTable {
    pub schema: &'static str,
    pub name: &'static str,
    /// The columns and options of CREATE TABLE
    pub definition: &'static str,
}

static LOADED_TABLES: RwLock<Vec<&'static LoadableTable>> = RwLock::new(Vec::new());

pub fn add_table(table: &'static LoadableTable) {
    LOADED_TABLES.write().push(table);
}

pub fn remove_table(table: &'static LoadableTable) {
    LOADED_TABLES.write().retain(|t| !std::ptr::eq(*t, table));
}

/// The table of that name, as long as its owner is installed
pub fn loaded_table(schema: &str, name: &str) -> Option<&'static LoadableTable> {
    let tables = LOADED_TABLES.read();
    tables.iter().copied().find(|t| t.schema == schema && t.name == name)
}
