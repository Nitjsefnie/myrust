// Copyright (c) 2015, 2026, Oracle and/or its affiliates.

//! The engine of the tables that the server computes. The rows are made when a statement reads the table, and those of the dictionary are
//! kept until it changes. Every key is an order of the rows, found when it is first asked for.

use dd::raw::{self, Value};
use errors::HaError;
use handler::*;
use mysys::tztime::TimeZone;
use parking_lot::Mutex;
use session::{CheckFields, Reported, Thd};
use std::any::Any;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, OnceLock};
use strings::{my_charset_bin, my_charset_utf8mb4_0900_ai_ci};

#[derive(Debug, Default)]
pub struct ComputedHton;

/// The rows of a table, and their order by each key.
struct Contents {
    rows: Vec<Record>,
    orders: Vec<OnceLock<Vec<u32>>>,
}

/// The rows of the dictionary's tables, with the version of the dictionary that they are from.
type Kept = HashMap<String, (u64, Arc<Contents>)>;
static KEPT: LazyLock<Mutex<Kept>> = LazyLock::new(Mutex::default);

#[derive(Default)]
struct ComputedHandler {
    contents: Option<Arc<Contents>>,
    /// The place of the last row that was read, in the rows or in the order of the index.
    place: Option<usize>,
    started: bool,
    row: usize,
    stats: HaStatistics,
}

fn internal(_: Reported) -> HaError {
    HaError::GENERIC
}

/// Stores a value as the field has it.
fn store(thd: &mut Thd, field: &Field, row: &mut Record, value: Value) {
    if value == Value::Null {
        field.set_null(thd, row);
        let _ = field.reset(row);
        return;
    }
    field.set_notnull(row);
    let seconds = |row: &mut Record, seconds: u32| {
        let at = field.offset as usize;
        row.buf[at..at + 4].copy_from_slice(&seconds.to_be_bytes());
    };
    match value {
        Value::Null => {}
        Value::Uint(v) => {
            let _ = field.store_int(thd, row, v as i64, true);
        }
        Value::Int(v) => {
            let _ = field.store_int(thd, row, v, false);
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
        Value::Timestamp(number) => {
            let part = |divisor: u64, modulus: u64| (number / divisor % modulus) as u32;
            let time = mysys::my_time::MysqlTime {
                year: part(10_000_000_000, 10_000),
                month: part(100_000_000, 100),
                day: part(1_000_000, 100),
                hour: part(10_000, 100),
                minute: part(100, 100),
                second: part(1, 100),
                time_type: mysys::my_time::TimestampType::Datetime,
                ..Default::default()
            };
            seconds(row, TimeZone::Utc.TIME_to_gmt_sec(&time).0 as u32);
        }
        Value::Micros(v) => {
            seconds(row, (v / 1_000_000) as u32);
            if field.dec > 0 {
                row.buf[field.offset as usize + 4] = (v / 10_000 % 100) as u8;
            }
        }
        Value::Datetime(v) => {
            let _ = field.store_datetime(thd, row, &TimeZone::Utc.gmt_sec_to_TIME(v), 0);
        }
    }
}

impl Contents {
    fn new(thd: &mut Thd, share: &TableShare, rows: Vec<raw::Row>) -> Contents {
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

impl ComputedHandler {
    fn contents(&mut self, cx: &mut HaContext) -> HaResult<Arc<Contents>> {
        if let Some(contents) = &self.contents {
            return Ok(contents.clone());
        }
        let share = cx.share;
        let is_dictionary = share.db == dd::bootstrapper::MYSQL_SCHEMA_NAME;
        let version = dd::cache::version();
        // What the session has changed itself is not for others.
        let may_keep = is_dictionary && !dd::DictionaryClient::has_modified_objects(cx.thd);
        if may_keep
            && let Some((of, contents)) = KEPT.lock().get(&share.table_name)
            && *of == version
        {
            self.contents = Some(contents.clone());
            return Ok(contents.clone());
        }
        let rows = match is_dictionary {
            true => raw::rows(cx.thd, &share.table_name).map_err(internal)?,
            false => super::state::rows(cx.thd, &share.table_name),
        };
        let contents = Arc::new(Contents::new(cx.thd, share, rows.ok_or(HaError::NO_SUCH_TABLE)?));
        if may_keep {
            KEPT.lock()
                .insert(share.table_name.clone(), (version, contents.clone()));
        }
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
        "MEMORY"
    }
    fn table_flags(&self, _: &Thd) -> TableFlags {
        HA_NO_TRANSACTIONS
            | HA_CAN_GEOMETRY
            | HA_FAST_KEY_READ
            | HA_NULL_IN_KEY
            | HA_CAN_INDEX_BLOBS
            | HA_STATS_RECORDS_IS_EXACT
    }
    fn index_flags(&self, _: &TableShare, _: u32, _: u32, _: bool) -> IndexFlags {
        HA_READ_NEXT | HA_READ_PREV | HA_READ_ORDER | HA_READ_RANGE | HA_KEY_SCAN_NOT_ROR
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
        self.stats.records = self.contents(cx)?.rows.len() as u64;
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
        "COMPUTED"
    }
    fn comment(&self) -> &'static str {
        "Tables that the server computes"
    }
    fn db_type(&self) -> u8 {
        0
    }
    fn flags(&self) -> u32 {
        HTON_HIDDEN | HTON_NOT_USER_SELECTABLE | HTON_ALTER_NOT_SUPPORTED | HTON_TEMPORARY_NOT_SUPPORTED
    }
    fn create_handler(&self, _: bool) -> Box<dyn Handler> {
        Box::new(ComputedHandler::default())
    }
    fn create_table(
        &self,
        _: &mut Thd,
        _: &str,
        _: &Arc<TableShare>,
        _: &HaCreateInfo,
        _: &mut dyn Any,
    ) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn delete_table(&self, _: &mut Thd, _: &str, _: &dyn Any) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn rename_table(&self, _: &mut Thd, _: &str, _: &str, _: &dyn Any, _: &mut dyn Any) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
}
