// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/temptable/ (what the server asks of it for a table without keys).

//! The engine of the tables that hold the rows of derived tables and set operations: a list of rows in memory.
//! shortcut: no keys and no file, take crate `temptable` once it is there.

use errors::HaError;
use handler::*;
use session::{Reported, Thd};
use std::any::Any;
use std::sync::Arc;

#[derive(Debug, Default)]
pub struct RowsEngine;

#[derive(Default)]
struct Rows {
    rows: Vec<Record>,
    next: usize,
    stats: HaStatistics,
}

impl Handler for Rows {
    fn table_type(&self) -> &'static str {
        "TempTable"
    }
    fn table_flags(&self, _: &Thd) -> TableFlags {
        HA_NO_TRANSACTIONS | HA_CAN_GEOMETRY | HA_FAST_KEY_READ | HA_NULL_IN_KEY | HA_CAN_INDEX_BLOBS
    }
    fn index_flags(&self, _: &TableShare, _: u32, _: u32, _: bool) -> IndexFlags {
        0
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
    fn rnd_init(&mut self, _: &mut HaContext, _: bool) -> HaResult<()> {
        self.next = 0;
        Ok(())
    }
    fn rnd_next(&mut self, cx: &mut HaContext, buf: &mut Record) -> HaResult<()> {
        cx.status().ha_read_rnd_next_count.add(1);
        let row = self.rows.get(self.next).ok_or(HaError::END_OF_FILE)?;
        self.next += 1;
        buf.copy_from(row);
        Ok(())
    }
    fn rnd_pos(&mut self, cx: &mut HaContext, buf: &mut Record, pos: &[u8]) -> HaResult<()> {
        cx.status().ha_read_rnd_count.add(1);
        let place = u64::from_le_bytes(pos.try_into().expect("a position of this engine"));
        buf.copy_from(self.rows.get(place as usize).ok_or(HaError::KEY_NOT_FOUND)?);
        Ok(())
    }
    fn position(&mut self, _: &TableShare, _: &Record, pos: &mut Vec<u8>) {
        pos.clear();
        pos.extend((self.next as u64 - 1).to_le_bytes());
    }
    fn write_row(&mut self, _: &mut HaContext, row: &mut Record) -> HaResult<()> {
        self.rows.push(row.clone());
        Ok(())
    }
    fn delete_all_rows(&mut self, _: &mut HaContext) -> HaResult<()> {
        self.rows.clear();
        Ok(())
    }
    /// The number of rows is what the optimizer has guessed (`Table_ref::fetch_number_of_rows`), until there are any.
    fn info(&mut self, _: &mut HaContext, _: u32) -> HaResult<()> {
        self.stats.records = if self.rows.is_empty() {
            2
        } else {
            self.rows.len() as u64
        };
        Ok(())
    }
    fn stats(&self) -> &HaStatistics {
        &self.stats
    }
}

/// The definition of a table that lives in its record only: the variables of a stored program, the value of a function.
pub fn share_of_columns(thd: &mut Thd, columns: &[CreateField]) -> Result<Arc<TableShare>, Reported> {
    let share = TableShare {
        tmp_table: TmpTableType::Internal,
        ..TableShare::new(Arc::new(RowsEngine))
    };
    if columns.is_empty() {
        return Ok(Arc::new(share));
    }
    let definitions = columns.iter().map(|c| ColumnDefinition::from_create_field(thd, c));
    let definitions = definitions.collect::<Result<Vec<_>, _>>()?;
    Ok(Arc::new(share.from_definition(thd, definitions, &[])?))
}

impl Handlerton for RowsEngine {
    fn name(&self) -> &'static str {
        "TempTable"
    }
    fn comment(&self) -> &'static str {
        "InnoDB temporary storage engine"
    }
    fn db_type(&self) -> u8 {
        0
    }
    fn create_handler(&self, _: bool) -> Box<dyn Handler> {
        Box::new(Rows::default())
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
    fn delete_table(&self, _: &mut Thd, _: &str, _: &dyn Any) -> HaResult<()> {
        Ok(())
    }
    fn rename_table(&self, _: &mut Thd, _: &str, _: &str, _: &dyn Any, _: &mut dyn Any) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
}
