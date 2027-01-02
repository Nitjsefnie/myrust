// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/temptable/src/handler.cc, storage/temptable/src/plugin.cc.

use crate::allocator::{COUNT_HIT_MAX_RAM, release_shared_block};
use crate::index::Cursor;
use crate::table::TempTable;
use errors::HaError;
use handler::*;
use parking_lot::{Mutex, RwLock};
use session::{GLOBAL, Thd};
use std::any::Any;
use std::collections::HashMap;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, LazyLock};

type SharedTable = Arc<RwLock<TempTable>>;

/// `kv_store_shard`: the tables by name. Only the session that made one knows it.
static TABLES: LazyLock<Mutex<HashMap<String, SharedTable>>> = LazyLock::new(Mutex::default);

#[derive(Debug, Default)]
pub struct TemptableHton;

impl TemptableHton {
    /// The value of the status variable `TempTable_count_hit_max_ram`.
    pub fn count_hit_max_ram() -> u64 {
        COUNT_HIT_MAX_RAM.load(Relaxed)
    }
}

impl Handlerton for TemptableHton {
    fn name(&self) -> &'static str {
        "TempTable"
    }
    fn comment(&self) -> &'static str {
        "InnoDB temporary storage engine"
    }
    fn db_type(&self) -> u8 {
        DB_TYPE_TEMPTABLE
    }
    fn flags(&self) -> u32 {
        HTON_ALTER_NOT_SUPPORTED
            | HTON_CAN_RECREATE
            | HTON_HIDDEN
            | HTON_NOT_USER_SELECTABLE
            | HTON_NO_PARTITION
            | HTON_NO_BINLOG_ROW_OPT
            | HTON_SUPPORTS_EXTENDED_KEYS
    }
    fn create_handler(&self, _: bool) -> Box<dyn Handler> {
        Box::new(HaTemptable::default())
    }

    fn create_table(
        &self,
        thd: &mut Thd,
        name: &str,
        share: &Arc<TableShare>,
        _: &HaCreateInfo,
        _: &mut dyn Any,
    ) -> HaResult<()> {
        let table = TempTable::new(thd, share)?;
        let mut tables = TABLES.lock();
        if tables.contains_key(name) {
            return Err(HaError::TABLE_EXIST);
        }
        tables.insert(name.to_owned(), Arc::new(RwLock::new(table)));
        Ok(())
    }

    fn delete_table(&self, _: &mut Thd, name: &str, _: &dyn Any) -> HaResult<()> {
        let removed = TABLES.lock().remove(name);
        removed.map(|_| ()).ok_or(HaError::NO_SUCH_TABLE)
    }

    fn rename_table(&self, _: &mut Thd, _: &str, _: &str, _: &dyn Any, _: &mut dyn Any) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }

    fn close_connection(&self, thd: &mut Thd) {
        release_shared_block(thd.shared.thread_id);
    }
}

/// `temptable::Handler`
#[derive(Default)]
pub struct HaTemptable {
    opened_table: Option<SharedTable>,
    /// The row of a scan, or of `rnd_pos`; `None` is before the first.
    rnd_row: Option<u32>,
    cursor: Cursor,
    stats: HaStatistics,
    deleted_rows: u64,
}

impl HaTemptable {
    fn table(&self) -> &SharedTable {
        self.opened_table.as_ref().expect("the table is open")
    }

    fn set_deleted_row(&mut self, row: u32) {
        self.rnd_row = row.checked_sub(1);
    }

    /// The row that the last read found.
    fn current_row(&self) -> Option<u32> {
        self.rnd_row.or(self.cursor.row)
    }
}

impl Handler for HaTemptable {
    fn table_type(&self) -> &'static str {
        "TempTable"
    }
    fn table_flags(&self, _: &Thd) -> TableFlags {
        HA_NO_TRANSACTIONS
            | HA_CAN_GEOMETRY
            | HA_FAST_KEY_READ
            | HA_NULL_IN_KEY
            | HA_CAN_INDEX_BLOBS
            | HA_STATS_RECORDS_IS_EXACT
            | HA_NO_AUTO_INCREMENT
            | HA_COUNT_ROWS_INSTANT
    }
    fn index_flags(&self, share: &TableShare, idx: u32, _: u32, _: bool) -> IndexFlags {
        match share.keys[idx as usize].algorithm {
            KeyAlgorithm::Btree => HA_READ_NEXT | HA_READ_PREV | HA_READ_ORDER | HA_READ_RANGE | HA_KEY_SCAN_NOT_ROR,
            KeyAlgorithm::Hash => HA_READ_NEXT | HA_ONLY_WHOLE_INDEX | HA_KEY_SCAN_NOT_ROR,
            _ => 0,
        }
    }
    fn max_supported_keys(&self) -> u32 {
        MAX_KEY
    }
    fn max_supported_key_length(&self) -> u32 {
        u32::MAX
    }
    fn max_supported_key_part_length(&self, _: &HaCreateInfo) -> u32 {
        u32::MAX
    }
    fn get_default_index_algorithm(&self) -> KeyAlgorithm {
        KeyAlgorithm::Hash
    }
    fn is_index_algorithm_supported(&self, algorithm: KeyAlgorithm) -> bool {
        matches!(algorithm, KeyAlgorithm::Btree | KeyAlgorithm::Hash)
    }
    fn ref_length(&self) -> u32 {
        8
    }

    fn open(&mut self, _: &mut HaContext, name: &str, _: u32) -> HaResult<()> {
        self.opened_table = TABLES.lock().get(name).cloned();
        self.opened_table.as_ref().map(|_| ()).ok_or(HaError::NO_SUCH_TABLE)
    }

    fn close(&mut self) -> HaResult<()> {
        self.opened_table = None;
        self.rnd_row = None;
        self.cursor.unposition();
        Ok(())
    }

    fn rnd_init(&mut self, _: &mut HaContext, _: bool) -> HaResult<()> {
        self.rnd_row = None;
        Ok(())
    }

    #[inline]
    fn rnd_next(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_rnd_next_count.add(1);
        let table = self.opened_table.as_ref().expect("the table is open").read();
        // At the end the last row stays the current one: rows may come yet, as those of a recursive query do.
        let row = table.next_row(self.rnd_row.map_or(0, |row| row + 1));
        let row = row.ok_or(HaError::END_OF_FILE)?;
        table.copy_to(row, buf);
        self.rnd_row = Some(row);
        Ok(())
    }

    fn rnd_pos(&mut self, cx: &mut HaContext, buf: &mut Record, pos: &[u8]) -> HaResult<()> {
        cx.status().ha_read_rnd_count.add(1);
        let row = u32::from_le_bytes([pos[0], pos[1], pos[2], pos[3]]);
        self.table().read().copy_to(row, buf);
        self.rnd_row = Some(row);
        Ok(())
    }

    fn rnd_end(&mut self) -> HaResult<()> {
        self.rnd_row = None;
        Ok(())
    }

    fn position(&mut self, _: &TableShare, _: &Record, pos: &mut Vec<u8>) {
        let row = self.current_row().unwrap_or(0);
        pos.clear();
        pos.extend(u64::from(row).to_le_bytes());
    }

    fn index_init(&mut self, _: &mut HaContext, idx: u32, _: bool) -> HaResult<()> {
        if idx as usize >= self.table().read().indexes.len() {
            return Err(HaError::WRONG_INDEX);
        }
        Ok(())
    }

    fn index_end(&mut self) -> HaResult<()> {
        self.cursor.unposition();
        Ok(())
    }

    fn index_read(&mut self, cx: &mut HaContext, buf: &mut Record, key: KeyRange) -> HaResult<()> {
        cx.status().ha_read_key_count.add(1);
        let table = self.opened_table.as_ref().expect("the table is open").read();
        let idx = cx.state.active_index as usize;
        let row = table.index_read(idx, &mut self.cursor, key.key, key.flag)?;
        table.copy_to(row.ok_or(HaError::KEY_NOT_FOUND)?, buf);
        Ok(())
    }

    // MySQL has neither, and gives no row or a wrong one where a plan asks for it.
    fn index_first(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_first_count.add(1);
        let table = self.opened_table.as_ref().expect("the table is open").read();
        let row = table.indexes[cx.state.active_index as usize].edge(&mut self.cursor, false)?;
        table.copy_to(row, buf);
        Ok(())
    }

    fn index_last(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_last_count.add(1);
        let table = self.opened_table.as_ref().expect("the table is open").read();
        let row = table.indexes[cx.state.active_index as usize].edge(&mut self.cursor, true)?;
        table.copy_to(row, buf);
        Ok(())
    }

    fn index_next(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_next_count.add(1);
        let table = self.opened_table.as_ref().expect("the table is open").read();
        let row = table.index_next(cx.state.active_index as usize, &mut self.cursor, false)?;
        table.copy_to(row, buf);
        Ok(())
    }

    fn index_next_same(&mut self, cx: &mut HaContext, buf: &mut Record, _: &[u8]) -> HaResult<()> {
        cx.status().ha_read_next_count.add(1);
        let table = self.opened_table.as_ref().expect("the table is open").read();
        let row = table.index_next(cx.state.active_index as usize, &mut self.cursor, true)?;
        table.copy_to(row, buf);
        Ok(())
    }

    fn index_prev(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_prev_count.add(1);
        let table = self.opened_table.as_ref().expect("the table is open").read();
        let row = table.indexes[cx.state.active_index as usize].previous(&mut self.cursor)?;
        table.copy_to(row, buf);
        Ok(())
    }

    #[inline]
    fn write_row(&mut self, cx: &mut HaContext, row: &mut Record) -> HaResult<()> {
        cx.status().ha_write_count.add(1);
        let mut table = self.table().write();
        let inserted = table.insert(row);
        if inserted.is_err() && table.hit_table_limit() {
            cx.status().count_hit_tmp_table_size.add(1);
        }
        inserted
    }

    fn update_row(&mut self, cx: &mut HaContext, old: &Record, new: &mut Record) -> HaResult<()> {
        cx.status().ha_update_count.add(1);
        let row = self.current_row().ok_or(HaError::NO_ACTIVE_RECORD)?;
        self.table().write().update(cx.thd, old, new, row)
    }

    fn delete_row(&mut self, cx: &mut HaContext, _: &Record) -> HaResult<()> {
        cx.status().ha_delete_count.add(1);
        let row = self.current_row().ok_or(HaError::NO_ACTIVE_RECORD)?;
        self.table().write().remove(row)?;
        // The scan goes on behind it.
        self.set_deleted_row(row);
        self.deleted_rows += 1;
        Ok(())
    }

    fn truncate(&mut self, _: &mut HaContext, _: &mut dyn Any) -> HaResult<()> {
        self.table().write().truncate();
        self.rnd_row = None;
        self.cursor.unposition();
        Ok(())
    }

    fn delete_all_rows(&mut self, cx: &mut HaContext) -> HaResult<()> {
        self.truncate(cx, &mut ())
    }

    fn info(&mut self, cx: &mut HaContext, _: u32) -> HaResult<()> {
        self.stats.deleted = self.deleted_rows;
        let rows = self.table().read().number_of_rows();
        self.stats.records = rows;
        self.stats.table_in_mem_estimate = Some(1.0);
        self.stats.index_in_mem_estimate = vec![1.0; cx.share.keys.len()];
        Ok(())
    }

    fn stats(&self) -> &HaStatistics {
        &self.stats
    }

    fn get_memory_buffer_size(&self) -> Option<u64> {
        Some(GLOBAL.temptable_max_ram.get())
    }

    fn scan_time(&self) -> f64 {
        (self.stats.records + self.stats.deleted) as f64 / 20.0 + 10.0
    }

    fn read_time(&self, _: u32, _: u32, rows: u64) -> f64 {
        rows as f64 / 20.0 + 1.0
    }

    fn disable_indexes(&mut self, mode: KeySwitch) -> HaResult<()> {
        if mode != KeySwitch::All {
            return Err(HaError::WRONG_COMMAND);
        }
        self.table().write().disable_indexes();
        Ok(())
    }

    fn enable_indexes(&mut self, _: &mut HaContext, mode: KeySwitch) -> HaResult<()> {
        if mode != KeySwitch::All {
            return Err(HaError::WRONG_COMMAND);
        }
        self.table().write().enable_indexes()
    }

    fn indexes_are_disabled(&self) -> bool {
        self.opened_table
            .as_ref()
            .is_some_and(|t| !t.read().indexes_are_enabled())
    }
}
