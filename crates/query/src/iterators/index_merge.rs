// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/range_optimizer/index_merge.cc.

//! Reads the positions of the rows in ranges of several indexes, each position once, and then the rows in the order of their positions.

use super::basic_row_iterators::{check, table_row_iterator};
use super::{RowIterator, Tables, row_in_ranges};
use crate::range_optimizer::IndexRangeScan;
use filesort::{SortedRows, Unique};
use handler::RefOrder;
use item::{EvalContext, TableId};
use session::Reported;

/// `IndexMergeIterator`
pub struct IndexMergeIterator {
    table: TableId,
    children: Vec<Box<dyn RowIterator>>,
    /// The clustered primary key, whose rows are read last and without positions.
    primary: Option<(Box<dyn RowIterator>, IndexRangeScan)>,
    unique: Option<Unique<RefOrder>>,
    rows: SortedRows,
    doing_pk_scan: bool,
}

impl IndexMergeIterator {
    pub fn new(
        table: TableId,
        children: Vec<Box<dyn RowIterator>>,
        primary: Option<(Box<dyn RowIterator>, IndexRangeScan)>,
    ) -> IndexMergeIterator {
        IndexMergeIterator {
            table,
            children,
            primary,
            unique: None,
            rows: SortedRows::default(),
            doing_pk_scan: false,
        }
    }

    fn start_pk_scan(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        let Some((primary, _)) = &mut self.primary else {
            return Ok(false);
        };
        self.doing_pk_scan = true;
        let _ = cx.tables[self.table].ha_index_or_rnd_end();
        primary.init(cx)?;
        primary.read(cx)
    }
}

impl RowIterator for IndexMergeIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let table = &mut cx.tables[self.table];
        table.restore_default_values();
        table.prepare_for_position();
        let unique = self.unique.get_or_insert_with(|| {
            let (order, size) = (table.file.ref_order(), table.file.ref_length() as usize);
            Unique::new(order, size, cx.thd.variables.sort_buffer_size)
        });
        unique.reset();
        for child in &mut self.children {
            let table = &mut cx.tables[self.table];
            let ended = table.ha_index_or_rnd_end();
            table.set_keyread(true);
            check(cx, self.table, ended)?;
            child.init(cx)?;
            while child.read(cx)? {
                cx.thd.check_killed()?;
                let table = &mut cx.tables[self.table];
                let in_primary =
                    |(_, scan): &(_, IndexRangeScan)| row_in_ranges(table, cx.thd.variables.sql_mode, scan);
                if self.primary.as_ref().is_some_and(in_primary) {
                    continue;
                }
                table.position();
                unique.unique_add(cx.thd, &table.position)?;
            }
        }
        let positions = unique.get(cx.thd)?;
        self.doing_pk_scan = false;
        cx.tables[self.table].set_keyread(false);
        self.rows = SortedRows::of_unique(positions, false);
        self.rows.init(cx.thd, &mut Tables(cx.tables, &[self.table]), None)
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        let found = match &mut self.primary {
            Some((primary, _)) if self.doing_pk_scan => primary.read(cx)?,
            _ => self.rows.read(cx.thd, &mut Tables(cx.tables, &[self.table]), None)? || self.start_pk_scan(cx)?,
        };
        if !found {
            cx.tables[self.table].set_no_row();
        }
        Ok(found)
    }
    table_row_iterator!();
}
