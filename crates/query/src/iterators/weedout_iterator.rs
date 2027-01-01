// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/iterators/composite_iterators.h (WeedoutIterator), sql/sql_executor.cc (do_sj_dups_weedout).

//! Semijoins joined as if they were inner joins: of the rows that differ only in the inner tables the first one stays.

use super::RowIterator;
use item::{EvalContext, TableId};
use session::Reported;
use std::collections::HashSet;

/// `WeedoutIterator`
/// shortcut: the positions seen lie in memory, MySQL has them in a temporary table that can go to disk.
pub struct WeedoutIterator {
    pub source: Box<dyn RowIterator>,
    /// The tables whose row positions tell rows apart, and whether each has to be asked for its position here.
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
