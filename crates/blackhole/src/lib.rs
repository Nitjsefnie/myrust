// Copyright (c) 2005, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/blackhole/ha_blackhole.cc, storage/blackhole/ha_blackhole.h.

//! The engine BLACKHOLE: a table takes every row and has none. The binary log gets the rows all the same. Only the applier of a replica that works
//! on rows may change or delete one, and finds every row it looks for.

use errors::HaError;
use handler::*;
use parking_lot::Mutex;
use session::{Thd, ThreadType};
use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Weak};

/// `blackhole_open_tables`: the lock of each table that is open.
static OPEN_TABLES: LazyLock<Mutex<HashMap<String, Weak<ThrLock>>>> = LazyLock::new(Mutex::default);

#[derive(Debug, Default)]
pub struct BlackholeHton;

impl Handlerton for BlackholeHton {
    fn name(&self) -> &'static str {
        "BLACKHOLE"
    }
    fn comment(&self) -> &'static str {
        "/dev/null storage engine (anything you write to it disappears)"
    }
    fn db_type(&self) -> u8 {
        DB_TYPE_BLACKHOLE_DB
    }
    fn flags(&self) -> u32 {
        HTON_CAN_RECREATE
    }
    fn create_handler(&self, _: bool) -> Box<dyn Handler> {
        Box::new(HaBlackhole::default())
    }
    fn create_table(
        &self,
        _: &mut Thd,
        _: &str,
        _: &Arc<TableShare>,
        _: &HaCreateInfo,
        _: &mut dyn Any,
    ) -> HaResult<()> {
        Ok(())
    }
    /// `handler::delete_table`: there is no file.
    fn delete_table(&self, _: &mut Thd, _: &str, _: &dyn Any) -> HaResult<()> {
        Ok(())
    }
    fn rename_table(&self, _: &mut Thd, _: &str, _: &str, _: &dyn Any, _: &mut dyn Any) -> HaResult<()> {
        Ok(())
    }
}

/// `ha_blackhole`
#[derive(Default)]
pub struct HaBlackhole {
    lock: Option<ThrLockData>,
    stats: HaStatistics,
}

/// A replica applies an event with a row, not a statement.
fn applies_rows(thd: &Thd) -> bool {
    let is_slave_applier = matches!(thd.system_thread, ThreadType::SlaveSql | ThreadType::SlaveWorker);
    is_slave_applier && thd.query().is_none()
}

fn found(cx: &HaContext) -> HaResult<()> {
    if applies_rows(cx.thd) {
        Ok(())
    } else {
        Err(HaError::END_OF_FILE)
    }
}

impl Handler for HaBlackhole {
    fn table_type(&self) -> &'static str {
        "BLACKHOLE"
    }
    fn table_flags(&self, _: &Thd) -> TableFlags {
        HA_NULL_IN_KEY
            | HA_CAN_FULLTEXT
            | HA_CAN_SQL_HANDLER
            | HA_BINLOG_STMT_CAPABLE
            | HA_BINLOG_ROW_CAPABLE
            | HA_CAN_INDEX_BLOBS
            | HA_AUTO_PART_KEY
            | HA_READ_OUT_OF_SYNC
            | HA_FILE_BASED
            | HA_CAN_GEOMETRY
    }
    fn index_flags(&self, share: &TableShare, idx: u32, _: u32, _: bool) -> IndexFlags {
        match share.keys[idx as usize].algorithm {
            KeyAlgorithm::Fulltext => 0,
            _ => HA_READ_NEXT | HA_READ_PREV | HA_READ_RANGE | HA_READ_ORDER | HA_KEYREAD_ONLY,
        }
    }
    fn max_supported_keys(&self) -> u32 {
        64
    }
    fn max_supported_key_length(&self) -> u32 {
        3072
    }
    fn max_supported_key_part_length(&self, _: &HaCreateInfo) -> u32 {
        3072
    }
    fn get_default_index_algorithm(&self) -> KeyAlgorithm {
        KeyAlgorithm::Btree
    }
    fn is_index_algorithm_supported(&self, algorithm: KeyAlgorithm) -> bool {
        matches!(algorithm, KeyAlgorithm::Btree | KeyAlgorithm::Rtree)
    }
    fn ref_length(&self) -> u32 {
        8
    }

    fn open(&mut self, _: &mut HaContext, name: &str, _: u32) -> HaResult<()> {
        let mut tables = OPEN_TABLES.lock();
        tables.retain(|_, lock| lock.strong_count() > 0);
        let lock = tables.get(name).and_then(Weak::upgrade).unwrap_or_else(|| {
            let lock = ThrLock::new();
            tables.insert(name.to_owned(), Arc::downgrade(&lock));
            lock
        });
        self.lock = Some(ThrLockData::new(lock));
        Ok(())
    }
    fn close(&mut self) -> HaResult<()> {
        self.lock = None;
        Ok(())
    }
    /// Rows of several writers do not meet here, so that they need not wait for each other.
    fn store_lock(&mut self, thd: &mut Thd, mut lock_type: ThrLockType) -> Option<&mut ThrLockData> {
        let lock = self.lock.as_mut()?;
        if lock_type != ThrLockType::Ignore && lock.lock_type == ThrLockType::Unlock {
            if !thd.in_lock_tables {
                let writes = ThrLockType::WriteConcurrentInsert..=ThrLockType::Write;
                if writes.contains(&lock_type) {
                    lock_type = ThrLockType::WriteAllowWrite;
                }
                if lock_type == ThrLockType::ReadNoInsert {
                    lock_type = ThrLockType::Read;
                }
            }
            lock.lock_type = lock_type;
        }
        Some(lock)
    }

    fn rnd_init(&mut self, _: &mut HaContext, _: bool) -> HaResult<()> {
        Ok(())
    }
    fn rnd_next(&mut self, cx: &mut HaContext, _: &mut Record) -> HaResult<()> {
        found(cx)
    }
    fn rnd_pos(&mut self, _: &mut HaContext, _: &mut Record, _: &[u8]) -> HaResult<()> {
        Ok(())
    }
    fn position(&mut self, _: &TableShare, _: &Record, pos: &mut Vec<u8>) {
        pos.resize(8, 0);
    }
    fn index_read(&mut self, cx: &mut HaContext, _: &mut Record, _: KeyRange) -> HaResult<()> {
        found(cx)
    }
    fn index_next(&mut self, _: &mut HaContext, _: &mut Record) -> HaResult<()> {
        Err(HaError::END_OF_FILE)
    }
    fn index_prev(&mut self, _: &mut HaContext, _: &mut Record) -> HaResult<()> {
        Err(HaError::END_OF_FILE)
    }
    fn index_first(&mut self, _: &mut HaContext, _: &mut Record) -> HaResult<()> {
        Err(HaError::END_OF_FILE)
    }
    fn index_last(&mut self, _: &mut HaContext, _: &mut Record) -> HaResult<()> {
        Err(HaError::END_OF_FILE)
    }

    fn write_row(&mut self, cx: &mut HaContext, row: &mut Record) -> HaResult<()> {
        if cx.next_number_field.is_some() {
            cx.update_auto_increment(self, row)?;
        }
        Ok(())
    }
    fn update_row(&mut self, cx: &mut HaContext, _: &Record, _: &mut Record) -> HaResult<()> {
        found(cx).map_err(|_| HaError::WRONG_COMMAND)
    }
    fn delete_row(&mut self, cx: &mut HaContext, _: &Record) -> HaResult<()> {
        found(cx).map_err(|_| HaError::WRONG_COMMAND)
    }
    fn info(&mut self, _: &mut HaContext, flag: u32) -> HaResult<()> {
        self.stats = HaStatistics {
            auto_increment_value: u64::from(flag & HA_STATUS_AUTO != 0),
            ..HaStatistics::default()
        };
        Ok(())
    }
    fn stats(&self) -> &HaStatistics {
        &self.stats
    }
}
