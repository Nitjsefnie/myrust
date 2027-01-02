// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/opt_costmodel.h, sql/opt_costmodel.cc, sql/opt_costconstants.h, sql/opt_statistics.cc, sql/handler.cc (costs).

//! What operations cost: the default constants of `mysql.server_cost` and `mysql.engine_cost`.
//! shortcut: values that an administrator has put into these tables are not read, until the dictionary has them.

use handler::Table;

pub const ROW_EVALUATE_COST: f64 = 0.1;
pub const KEY_COMPARE_COST: f64 = 0.05;
pub const MEMORY_BLOCK_READ_COST: f64 = 0.25;
pub const IO_BLOCK_READ_COST: f64 = 1.0;

pub fn row_evaluate_cost(rows: f64) -> f64 {
    rows * ROW_EVALUATE_COST
}

/// The costs of reading a table: `handler::table_scan_cost` and the like with `Cost_model_table`.
pub trait TableCosts {
    fn page_read_cost(&self, pages: f64) -> f64;
    fn page_read_cost_index(&self, idx: u32, pages: f64) -> f64;
    fn table_scan_cost(&self) -> f64;
    /// The same for a temporary table that will have so many rows, or for another one with those that it has.
    fn scan_cost_with(&self, records: u64) -> f64 {
        let _ = records;
        self.table_scan_cost()
    }
    fn index_scan_cost(&self, idx: u32, rows: f64) -> f64;
    fn read_cost(&self, idx: u32, ranges: f64, rows: f64) -> f64;
    /// `KEY::records_per_key`: rows for a value of the first `part + 1` parts.
    fn records_per_key(&self, idx: u32, part: usize) -> f64;
    fn has_records_per_key(&self, idx: u32, part: usize) -> bool;
}

/// `handler::table_scan_cost` of the engines that temporary tables are made in.
pub(crate) fn temp_table_scan_cost(rows: f64) -> f64 {
    (rows.trunc() / 20.0 + 10.0) * MEMORY_BLOCK_READ_COST
}

fn block_cost(pages: f64, in_mem: f64) -> f64 {
    let pages_in_mem = pages * in_mem;
    pages_in_mem * MEMORY_BLOCK_READ_COST + (pages - pages_in_mem) * IO_BLOCK_READ_COST
}

impl TableCosts for Table {
    fn page_read_cost(&self, pages: f64) -> f64 {
        block_cost(pages, self.table_in_memory_estimate())
    }
    fn page_read_cost_index(&self, idx: u32, pages: f64) -> f64 {
        block_cost(pages, self.index_in_memory_estimate(idx))
    }
    fn table_scan_cost(&self) -> f64 {
        self.file.scan_time() * self.page_read_cost(1.0)
    }
    fn scan_cost_with(&self, records: u64) -> f64 {
        match self.created {
            true => self.table_scan_cost(),
            false => temp_table_scan_cost(records as f64),
        }
    }
    fn index_scan_cost(&self, idx: u32, rows: f64) -> f64 {
        self.index_only_read_time(idx, rows) * self.page_read_cost_index(idx, 1.0)
    }
    fn read_cost(&self, idx: u32, ranges: f64, rows: f64) -> f64 {
        self.file.read_time(idx, ranges as u32, rows as u64) * self.page_read_cost(1.0)
    }

    fn records_per_key(&self, idx: u32, part: usize) -> f64 {
        let stats = self.file.stats();
        let known = stats.rec_per_key.get(idx as usize).and_then(|k| k.get(part));
        if let Some(&known) = known.filter(|&&n| n >= 0.0) {
            return known.into();
        }
        // `guess_rec_per_key`: a hundredth of the rows for the first part, and evenly less with each part more.
        let key = &self.share.keys[idx as usize];
        let rows = stats.records as f32;
        let parts = key.user_defined_key_parts as usize;
        let of_all = stats.rec_per_key.get(idx as usize).and_then(|k| k.get(parts - 1));
        let is_unique = key.actual_flags & handler::HA_NOSAME != 0;
        let of_all = match of_all {
            Some(&n) if n >= 0.0 => n,
            _ if is_unique => 1.0,
            _ => (rows / 10.0).clamp(1.0, 10.0),
        };
        let of_first = rows * 0.01;
        f64::from(if of_first < of_all {
            of_all
        } else if parts > 1 {
            of_first - part as f32 / (parts - 1) as f32 * (of_first - of_all)
        } else if is_unique {
            1.0
        } else {
            of_first
        })
    }
    fn has_records_per_key(&self, idx: u32, part: usize) -> bool {
        let known = self.file.stats().rec_per_key.get(idx as usize);
        known.and_then(|k| k.get(part)).is_some_and(|&n| n >= 0.0)
    }
}
