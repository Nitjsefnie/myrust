// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/handler.cc (MYSQL_TABLE_IO_WAIT, start_psi_batch_mode, end_psi_batch_mode).

//! What the performance schema measures of an open table. Reads are counted together until the scan ends, unless somebody wants to see
//! each of them as an event.

use crate::{MAX_KEY, TableShare, TmpTableType};
pub(crate) use psi::TableIo;
use psi::{Consumer, NO_INDEX, TableHandle, WaitLocker};
use session::Thd;
use std::sync::Arc;

/// `TABLE::m_psi`, `handler::m_psi_…`
#[derive(Debug, Default)]
pub struct TablePsi {
    handle: Option<Arc<TableHandle>>,
    /// Rows that were read and are not counted yet, by which index, since when
    rows: u64,
    index: u32,
    start: u64,
}

fn place(index: u32) -> usize {
    if index < MAX_KEY { index as usize } else { NO_INDEX }
}

impl TablePsi {
    /// `get_table_share`, of a table that is being made
    pub fn known(share: &TableShare, is_temporary: bool) {
        let names = share.keys.iter().map(|key| Arc::from(&*key.name));
        let _ = psi::get_table_share(is_temporary, &share.db, &share.table_name, names);
    }

    /// `open_table`. What a query makes for itself is no table of anybody.
    pub fn open(share: &TableShare) -> TablePsi {
        let handle = match share.tmp_table {
            TmpTableType::Internal | TmpTableType::System => None,
            kind => {
                let names = share.keys.iter().map(|key| Arc::from(&*key.name));
                psi::open_table(kind != TmpTableType::NoTmpTable, &share.db, &share.table_name, names)
            }
        };
        TablePsi {
            handle,
            ..TablePsi::default()
        }
    }

    pub fn handle(&self) -> Option<&Arc<TableHandle>> {
        self.handle.as_ref()
    }

    /// Before a change
    #[inline]
    pub(crate) fn start(&self, operation: TableIo, index: u32) -> Option<WaitLocker> {
        self.handle.as_ref()?.start_io(operation, place(index))
    }

    /// Before a row is read. It runs for every row of every table, so only the first one of a scan goes further.
    #[inline(always)]
    pub(crate) fn start_fetch(&mut self, index: u32) -> Option<WaitLocker> {
        if self.handle.is_none() || self.start != 0 && !Consumer::EventsWaitsCurrent.is_on() {
            return None;
        }
        self.start_scan(index)
    }

    fn start_scan(&mut self, index: u32) -> Option<WaitLocker> {
        if Consumer::EventsWaitsCurrent.is_on() {
            return self.start(TableIo::Fetch, index);
        }
        (self.start, self.index) = (psi::timer(), index);
        None
    }

    #[inline(always)]
    pub(crate) fn end_fetch(&mut self, wait: Option<WaitLocker>, index: u32, is_found: bool, thd: &mut Thd) {
        thd.examined_row_count += u64::from(is_found);
        match wait {
            Some(_) => self.end(wait, TableIo::Fetch, index),
            None => self.rows += u64::from(is_found),
        }
    }

    pub(crate) fn end(&self, wait: Option<WaitLocker>, operation: TableIo, index: u32) {
        if let (Some(handle), Some(wait)) = (&self.handle, wait) {
            handle.end_io(wait, operation, place(index), 1);
        }
    }

    /// `end_psi_batch_mode`
    #[inline]
    pub(crate) fn flush(&mut self) {
        if self.start != 0 {
            if let Some(handle) = self.handle.as_ref().filter(|_| self.rows > 0) {
                handle.count_batch(place(self.index), self.rows, self.start);
            }
            (self.rows, self.start) = (0, 0);
        }
    }
}
