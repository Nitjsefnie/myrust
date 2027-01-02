// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/heap/ha_heap.cc, storage/heap/ha_heap.h, storage/heap/hp_open.cc, storage/heap/hp_delete.cc.

//! The engine as the server sees it, and the tables that exist (`heap_share_list`).

use crate::hp_table::{HA_STATE_AKTIV, HpCreateInfo, HpInfo, HpShare};
use errors::HaError;
use handler::*;
use parking_lot::{Mutex, RwLock};
use session::Thd;
use std::any::Any;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, LazyLock};
use std::time::{SystemTime, UNIX_EPOCH};

const HEAP_STATS_UPDATE_THRESHOLD: u64 = 10;

/// A table, for all who have it open.
#[derive(Debug)]
struct HpTable {
    /// Whoever calls holds the lock on the table (`THR_LOCK`) already, so that nobody waits here.
    share: RwLock<HpShare>,
    lock: Arc<ThrLock>,
    /// How many have it open. It is changed under the lock of `SHARES`.
    open_count: AtomicU32,
}

#[derive(Debug)]
struct Registered {
    table: Arc<HpTable>,
    /// A temporary table of the server, or one that was dropped while it was open.
    delete_on_close: bool,
}

/// `heap_share_list` and `THR_LOCK_heap`: the tables by name.
static SHARES: LazyLock<Mutex<HashMap<String, Registered>>> = LazyLock::new(Mutex::default);

impl HpTable {
    fn new(thd: &Thd, share: &TableShare, auto_increment: u64) -> Arc<HpTable> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        let info = HpCreateInfo {
            max_table_size: thd.variables.max_heap_table_size,
            auto_increment,
            // `my_default_record_cache_size`
            record_cache_size: session::system_variables::global_system_variables().read_buffer_size,
            create_time: now.map_or(0, |d| d.as_secs() as i64),
        };
        Arc::new(HpTable {
            share: RwLock::new(HpShare::new(share, &info)),
            lock: ThrLock::new(),
            open_count: AtomicU32::new(0),
        })
    }
}

/// The handlerton.
#[derive(Debug, Default)]
pub struct HeapHton;

impl Handlerton for HeapHton {
    fn name(&self) -> &'static str {
        "MEMORY"
    }
    fn comment(&self) -> &'static str {
        "Hash based, stored in memory, useful for temporary tables"
    }
    fn db_type(&self) -> u8 {
        DB_TYPE_HEAP
    }
    fn flags(&self) -> u32 {
        HTON_CAN_RECREATE
    }
    fn create_handler(&self, _partitioned: bool) -> Box<dyn Handler> {
        Box::new(HaHeap::default())
    }

    /// `heap_create`: one of the same name stays if it is open.
    fn create_table(
        &self,
        thd: &mut Thd,
        name: &str,
        share: &Arc<TableShare>,
        info: &HaCreateInfo,
        _dd_table: &mut dyn Any,
    ) -> HaResult<()> {
        let mut shares = SHARES.lock();
        if shares
            .get(name)
            .is_none_or(|old| old.table.open_count.load(Relaxed) == 0)
        {
            let table = HpTable::new(thd, share, info.auto_increment_value.saturating_sub(1));
            let delete_on_close = false;
            shares.insert(name.to_owned(), Registered { table, delete_on_close });
        }
        Ok(())
    }

    /// `heap_delete_table`: a table that nobody has opened since the server started is not there, which is no error.
    fn delete_table(&self, _: &mut Thd, name: &str, _: &dyn Any) -> HaResult<()> {
        let mut shares = SHARES.lock();
        if let Some(share) = shares.get_mut(name) {
            if share.table.open_count.load(Relaxed) == 0 {
                shares.remove(name);
            } else {
                share.delete_on_close = true;
            }
        }
        Ok(())
    }

    fn rename_table(&self, _: &mut Thd, from: &str, to: &str, _: &dyn Any, _: &mut dyn Any) -> HaResult<()> {
        let mut shares = SHARES.lock();
        if let Some(share) = shares.remove(from) {
            shares.insert(to.to_owned(), share);
        }
        Ok(())
    }

    /// `hp_panic`
    fn panic(&self) -> HaResult<()> {
        SHARES.lock().clear();
        Ok(())
    }
}

/// `ha_heap`
#[derive(Default)]
pub struct HaHeap {
    open: Option<Open>,
    stats: HaStatistics,
    records_changed: u64,
}

struct Open {
    table: Arc<HpTable>,
    info: HpInfo,
    lock: ThrLockData,
    /// The version of the numbers in `stats.rec_per_key`; `None` before the first.
    key_stat_version: Option<u32>,
}

impl HaHeap {
    fn file(&mut self) -> &mut Open {
        self.open.as_mut().expect("the table is open")
    }

    /// A read of one row.
    #[inline]
    fn read(&mut self, read: impl FnOnce(&HpShare, &mut HpInfo) -> HaResult<()>) -> HaResult<()> {
        let Open { table, info, .. } = self.file();
        let result = read(&table.share.read(), info);
        result.inspect_err(|&e| info.last_error = e)
    }

    /// A change of the table.
    fn change(&mut self, change: impl FnOnce(&mut HpShare, &mut HpInfo) -> HaResult<()>) -> HaResult<()> {
        let Open { table, info, .. } = self.file();
        let result = change(&mut table.share.write(), info);
        result.inspect_err(|&e| info.last_error = e)
    }

    /// `update_key_stats`: every tenth of the rows that was changed makes the numbers of the hash indexes old.
    fn row_changed(&mut self) {
        self.records_changed += 1;
        let changed = self.records_changed * HEAP_STATS_UPDATE_THRESHOLD;
        let mut share = self.file().table.share.write();
        if changed > share.records.into() {
            share.key_stat_version = share.key_stat_version.wrapping_add(1);
        }
    }

    /// `update_key_stats`
    fn update_key_stats(&mut self, table: &TableShare) {
        let file = self.open.as_mut().expect("the table is open");
        let share = file.table.share.read();
        let of_key = |(i, key): (usize, &Key)| {
            let mut parts = vec![-1.0; key.actual_key_parts()];
            if let (Some(last), Some(hash_buckets)) = (parts.last_mut(), share.hash_buckets(i)) {
                *last = match hash_buckets {
                    _ if key.flags & HA_NOSAME != 0 => 1.0,
                    0 => 2.0,
                    n => (share.records as f32 / n as f32).max(2.0),
                };
            }
            parts
        };
        self.stats.rec_per_key = table.keys.iter().enumerate().map(of_key).collect();
        self.stats.index_in_mem_estimate = vec![1.0; table.keys.len()];
        self.records_changed = 0;
        file.key_stat_version = Some(share.key_stat_version);
    }
}

impl Drop for HaHeap {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

impl Handler for HaHeap {
    fn table_type(&self) -> &'static str {
        "MEMORY"
    }
    fn table_flags(&self, _: &Thd) -> TableFlags {
        HA_FAST_KEY_READ
            | HA_NO_BLOBS
            | HA_NULL_IN_KEY
            | HA_BINLOG_ROW_CAPABLE
            | HA_BINLOG_STMT_CAPABLE
            | HA_NO_TRANSACTIONS
            | HA_COUNT_ROWS_INSTANT
            | HA_STATS_RECORDS_IS_EXACT
    }
    fn index_flags(&self, share: &TableShare, idx: u32, _: u32, _: bool) -> IndexFlags {
        if share.keys[idx as usize].algorithm == KeyAlgorithm::Btree {
            HA_READ_NEXT | HA_READ_PREV | HA_READ_ORDER | HA_READ_RANGE
        } else {
            HA_ONLY_WHOLE_INDEX | HA_KEY_SCAN_NOT_ROR
        }
    }
    fn max_supported_keys(&self) -> u32 {
        MAX_KEY
    }
    fn max_supported_key_part_length(&self, _: &HaCreateInfo) -> u32 {
        MAX_KEY_LENGTH
    }
    fn get_default_index_algorithm(&self) -> KeyAlgorithm {
        KeyAlgorithm::Hash
    }
    fn is_index_algorithm_supported(&self, algorithm: KeyAlgorithm) -> bool {
        matches!(algorithm, KeyAlgorithm::Btree | KeyAlgorithm::Hash)
    }
    fn get_real_row_type(&self, _: &HaCreateInfo) -> RowType {
        RowType::Fixed
    }
    /// `sizeof(HP_HEAP_POSITION)`
    fn ref_length(&self) -> u32 {
        16
    }

    /// The first who opens a table after the server started finds none, and makes an empty one.
    fn open(&mut self, cx: &mut HaContext, name: &str, flags: u32) -> HaResult<()> {
        let mut shares = SHARES.lock();
        let registered = shares.entry(name.to_owned()).or_insert_with(|| Registered {
            table: HpTable::new(cx.thd, cx.share, 0),
            delete_on_close: flags & HA_OPEN_INTERNAL_TABLE != 0,
        });
        let table = registered.table.clone();
        table.open_count.fetch_add(1, Relaxed);
        self.open = Some(Open {
            lock: ThrLockData::new(table.lock.clone()),
            info: HpInfo::new(),
            key_stat_version: None,
            table,
        });
        Ok(())
    }

    fn close(&mut self) -> HaResult<()> {
        let Some(mut file) = self.open.take() else {
            return Ok(());
        };
        file.lock.unlock();
        let mut shares = SHARES.lock();
        if file.table.open_count.fetch_sub(1, Relaxed) == 1 {
            // It may have been renamed since, or dropped and made again.
            shares.retain(|_, r| !(r.delete_on_close && Arc::ptr_eq(&r.table, &file.table)));
        }
        Ok(())
    }

    fn store_lock(&mut self, _: &mut Thd, lock_type: ThrLockType) -> Option<&mut ThrLockData> {
        let lock = &mut self.file().lock;
        if lock_type != ThrLockType::Ignore && lock.lock_type == ThrLockType::Unlock {
            lock.lock_type = lock_type;
        }
        Some(lock)
    }

    fn reset(&mut self) -> HaResult<()> {
        self.file().info.reset();
        Ok(())
    }

    fn rnd_init(&mut self, _: &mut HaContext, scan: bool) -> HaResult<()> {
        if scan {
            self.file().info.reset();
        }
        Ok(())
    }

    #[inline]
    fn rnd_next(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_rnd_next_count.add(1);
        self.read(|share, info| share.scan(info, buf))
    }

    fn rnd_pos(&mut self, cx: &mut HaContext, buf: &mut Record, pos: &[u8]) -> HaResult<()> {
        cx.status().ha_read_rnd_count.add(1);
        let number = |at: usize| u64::from_le_bytes(pos[at..at + 8].try_into().expect("eight bytes"));
        let (rec, record_no) = (number(0).checked_sub(1), number(8) as u32);
        self.read(|share, info| share.rrnd(info, buf, rec.map(|rec| rec as u32), record_no))
    }

    /// `heap_position`: the number of the record from 1, or 0 for none, and its place in the scan.
    fn position(&mut self, _: &TableShare, _: &Record, pos: &mut Vec<u8>) {
        let info = &self.file().info;
        let current = info.current_ptr.filter(|_| info.update & HA_STATE_AKTIV != 0);
        pos.clear();
        pos.extend(current.map_or(0, |rec| u64::from(rec) + 1).to_le_bytes());
        pos.extend(u64::from(info.current_record).to_le_bytes());
    }

    fn cmp_ref(&self, a: &[u8], b: &[u8]) -> std::cmp::Ordering {
        a[..8].cmp(&b[..8])
    }
    fn ref_order(&self) -> RefOrder {
        Box::new(|a, b| a[..8].cmp(&b[..8]))
    }

    fn index_read(&mut self, cx: &mut HaContext, buf: &mut Record, key: KeyRange) -> HaResult<()> {
        self.index_read_idx(cx, buf, cx.state.active_index, key)
    }

    fn index_read_idx(&mut self, cx: &mut HaContext, buf: &mut Record, idx: u32, key: KeyRange) -> HaResult<()> {
        cx.status().ha_read_key_count.add(1);
        self.read(|share, info| share.rkey(info, buf, idx as usize, key))
    }

    fn index_next(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_next_count.add(1);
        self.read(|share, info| share.rnext(info, buf))
    }

    fn index_prev(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_prev_count.add(1);
        self.read(|share, info| share.rprev(info, buf))
    }

    fn index_first(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_first_count.add(1);
        let idx = cx.state.active_index as usize;
        self.read(|share, info| share.rfirst(info, buf, idx))
    }

    fn index_last(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_last_count.add(1);
        let idx = cx.state.active_index as usize;
        self.read(|share, info| share.rlast(info, buf, idx))
    }

    fn records_in_range(&mut self, cx: &mut HaContext, idx: u32, min: Option<KeyRange>, max: Option<KeyRange>) -> u64 {
        let Open { table, info, .. } = self.file();
        if let Some(rows) = table.share.read().rb_records_in_range(info, idx as usize, min, max) {
            return rows;
        }
        let key = &cx.share.keys[idx as usize];
        let whole = |range: &KeyRange| range.key.len() == key.key_length as usize;
        let (Some(min), Some(max)) = (min.filter(whole), max.filter(whole)) else {
            return HA_POS_ERROR;
        };
        if (min.flag, max.flag) != (RkeyFunction::ReadKeyExact, RkeyFunction::ReadAfterKey) {
            return HA_POS_ERROR;
        }
        if self.stats.records <= 1 {
            return self.stats.records;
        }
        let of_key = self.stats.rec_per_key.get(idx as usize).and_then(|parts| parts.last());
        of_key.map_or(HA_POS_ERROR, |&rows| rows as u64)
    }

    fn write_row(&mut self, cx: &mut HaContext, row: &mut Record) -> HaResult<()> {
        cx.status().ha_write_count.add(1);
        if cx.next_number_field.is_some() {
            cx.update_auto_increment(self, row)?;
        }
        let result = self.change(|share, info| share.write(info, &row.buf));
        match result {
            Ok(()) => self.row_changed(),
            Err(HaError::RECORD_FILE_FULL) => cx.status().count_hit_tmp_table_size.add(1),
            Err(_) => {}
        }
        result
    }

    fn update_row(&mut self, cx: &mut HaContext, old: &Record, new: &mut Record) -> HaResult<()> {
        cx.status().ha_update_count.add(1);
        self.change(|share, info| share.update(info, &old.buf, &new.buf))?;
        self.row_changed();
        Ok(())
    }

    fn delete_row(&mut self, cx: &mut HaContext, row: &Record) -> HaResult<()> {
        cx.status().ha_delete_count.add(1);
        self.change(|share, info| share.delete(info, &row.buf))?;
        if cx.share.tmp_table == TmpTableType::NoTmpTable {
            self.row_changed();
        }
        Ok(())
    }

    fn delete_all_rows(&mut self, cx: &mut HaContext) -> HaResult<()> {
        let mut share = self.file().table.share.write();
        share.clear();
        if cx.share.tmp_table == TmpTableType::NoTmpTable {
            share.key_stat_version = share.key_stat_version.wrapping_add(1);
        }
        Ok(())
    }

    fn disable_indexes(&mut self, mode: KeySwitch) -> HaResult<()> {
        if mode != KeySwitch::All {
            return Err(HaError::WRONG_COMMAND);
        }
        self.file().table.share.write().disable_indexes();
        Ok(())
    }

    fn enable_indexes(&mut self, _: &mut HaContext, mode: KeySwitch) -> HaResult<()> {
        if mode != KeySwitch::All {
            return Err(HaError::WRONG_COMMAND);
        }
        self.file().table.share.write().enable_indexes()
    }

    fn indexes_are_disabled(&self) -> bool {
        (self.open.as_ref()).is_some_and(|file| file.table.share.read().indexes_are_disabled())
    }

    fn get_auto_increment(&mut self, _: &mut HaContext, _: &Record, _: u64, _: u64, _: u64) -> (u64, u64) {
        (self.file().table.share.read().auto_increment.wrapping_add(1), u64::MAX)
    }

    fn info(&mut self, cx: &mut HaContext, flag: u32) -> HaResult<()> {
        let table = self.file().table.clone();
        let share = table.share.read();
        let reclength = share.reclength as u64;
        let stats = &mut self.stats;
        stats.records = share.records.into();
        stats.deleted = share.deleted.into();
        stats.mean_rec_length = reclength as u32;
        stats.data_file_length = share.data_length;
        stats.index_file_length = share.index_length;
        stats.max_data_file_length = share.max_records() * reclength;
        stats.delete_length = stats.deleted * reclength;
        stats.create_time = Some(share.create_time);
        if flag & HA_STATUS_AUTO != 0 {
            stats.auto_increment_value = share.auto_increment.wrapping_add(1);
        }
        stats.table_in_mem_estimate = Some(1.0);
        let version = share.key_stat_version;
        drop(share);
        if self.file().key_stat_version != Some(version) {
            self.update_key_stats(cx.share);
        }
        Ok(())
    }

    fn needs_copy_for_auto_increment(&self, value: u64) -> bool {
        value != 0
    }

    fn stats(&self) -> &HaStatistics {
        &self.stats
    }

    fn errkey(&self) -> Option<u32> {
        self.open.as_ref()?.info.errkey
    }

    fn extra(&mut self, operation: HaExtra) -> HaResult<()> {
        match operation {
            HaExtra::ResetState => self.file().info.reset(),
            HaExtra::ChangeKeyToUnique => self.file().table.share.write().change_keys(true),
            HaExtra::ChangeKeyToDup => self.file().table.share.write().change_keys(false),
            _ => {}
        }
        Ok(())
    }

    fn scan_time(&self) -> f64 {
        (self.stats.records + self.stats.deleted) as f64 / 20.0 + 10.0
    }

    fn read_time(&self, _: u32, _: u32, rows: u64) -> f64 {
        rows as f64 / 20.0 + 1.0
    }
}
