// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/iterators/composite_iterators.h (WeedoutIterator), sql/sql_executor.cc (do_sj_dups_weedout).

//! Of rows that differ only in the inner tables of a semijoin the first stays.

use super::RowIterator;
use item::{EvalContext, TableId};
use session::Reported;
use std::cmp::Ordering;
use std::collections::HashSet;

/// `RemoveDuplicatesOnIndexIterator`, `NestedLoopSemiJoinWithDuplicateRemovalIterator`
pub struct RemoveDuplicatesOnIndexIterator {
    pub source: Box<dyn RowIterator>,
    pub inner: Option<Box<dyn RowIterator>>,
    pub table: TableId,
    pub key: u32,
    /// The key of the row that was given last.
    pub last: Vec<u8>,
    pub has_last: bool,
}

impl RowIterator for RemoveDuplicatesOnIndexIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        self.has_last = false;
        self.source.init(cx)
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        if let Some(inner) = &mut self.inner {
            inner.set_null_row_flag(cx, false);
        }
        while self.source.read(cx)? {
            cx.thd.check_killed()?;
            let table = &cx.tables[self.table];
            let (fields, key) = (&table.share.fields, &table.share.keys[self.key as usize]);
            let row = &table.record[0];
            let sql_mode = cx.thd.variables.sql_mode;
            let order = handler::key_cmp(sql_mode, row, fields, &key.key_part, &self.last, false);
            if self.has_last && order == Ordering::Equal {
                continue;
            }
            if let Some(inner) = &mut self.inner {
                inner.init(cx)?;
                if !inner.read(cx)? {
                    self.has_last = false;
                    continue;
                }
            }
            let table = &cx.tables[self.table];
            let key = &table.share.keys[self.key as usize];
            let length = self.last.len() as u32;
            handler::key_copy(&mut self.last, &table.record[0], &table.share.fields, key, length);
            self.has_last = true;
            return Ok(true);
        }
        Ok(false)
    }

    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        self.source.set_null_row_flag(cx, null_row);
        if let Some(inner) = &mut self.inner {
            inner.set_null_row_flag(cx, null_row);
        }
    }
    fn unlock_row(&mut self, cx: &mut EvalContext) {
        self.source.unlock_row(cx);
    }
}

/// shortcut: positions stay in memory, port the temporary table for large ones.
pub struct WeedoutIterator {
    pub source: Box<dyn RowIterator>,
    /// Each with whether it is asked for its position here.
    pub tables: Vec<(TableId, bool)>,
    pub seen: HashSet<Vec<u8>>,
}

impl RowIterator for WeedoutIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        self.seen.clear();
        self.source.init(cx)
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        while self.source.read(cx)? {
            let mut key = Vec::new();
            for &(table, ask) in &self.tables {
                let table = &mut cx.tables[table];
                let is_null = table.nullable && table.null_row;
                key.push(is_null.into());
                if is_null {
                    continue;
                }
                if ask {
                    table.position();
                }
                key.extend(&table.position);
            }
            if self.seen.insert(key) {
                return Ok(true);
            }
            self.source.unlock_row(cx);
        }
        Ok(false)
    }

    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        self.source.set_null_row_flag(cx, null_row);
    }
    fn unlock_row(&mut self, cx: &mut EvalContext) {
        self.source.unlock_row(cx);
    }
}
