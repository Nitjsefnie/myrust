// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/opt_costmodel.h, sql/opt_costmodel.cc, sql/opt_costconstants.h, sql/opt_statistics.cc, sql/handler.cc (costs).

//! What operations cost: the default constants of `mysql.server_cost` and `mysql.engine_cost`.
//! shortcut: values that an administrator has put into these tables are not read, until the dictionary has them.

use crate::optimizer_switch::*;
use handler::{KeyPart, Table, TmpTableType};
use session::Thd;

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

/// `DISK_SEEK_BASE_COST`, `DISK_SEEK_PROP_COST`, `BLOCKS_IN_AV_SEEK`
pub(crate) const DISK_SEEK_BASE_COST: f64 = 0.9;
const DISK_SEEK_PROP_COST: f64 = 0.1 / 128.0;
/// `IO_SIZE`
const IO_SIZE: f64 = 4096.0;

/// `get_sweep_read_cost`: reading so many rows of a table in the order in which it has them; `interrupted`: with other reads between.
pub(crate) fn sweep_read_cost(table: &Table, rows: f64, interrupted: bool) -> f64 {
    if rows <= 0.0 {
        return 0.0;
    }
    let blocks = (table.file.stats().data_file_length as f64 / IO_SIZE).ceil().max(1.0);
    let busy = (blocks * (1.0 - (1.0 - 1.0 / blocks).powf(rows))).max(1.0);
    if interrupted {
        return table.page_read_cost(busy);
    }
    let busy_mem = busy * table.table_in_memory_estimate();
    let busy_disk = busy - busy_mem;
    let distance = if busy_disk > 1.0 { blocks / busy_disk } else { blocks };
    let seek = (DISK_SEEK_BASE_COST + DISK_SEEK_PROP_COST * distance) * IO_BLOCK_READ_COST;
    let sweep = busy_mem * MEMORY_BLOCK_READ_COST + busy_disk * seek;
    sweep.min(table.page_read_cost(busy))
}

/// `get_sort_and_sweep_cost`
fn sort_and_sweep_cost(table: &Table, rows: u64) -> f64 {
    if rows == 0 {
        return 0.0;
    }
    let rows = rows as f64;
    sweep_read_cost(table, rows, false) + rows * rows.log2() * (KEY_COMPARE_COST / 10.0)
}

/// `DsMrr_impl::choose_mrr_impl` with what `Lex::mrr_hints` says, where the caller needs neither the order of the index nor its columns alone: what reading `rows` rows of a
/// key by sorted positions costs, and the size of the buffer, if that is to be done. `range_info_size`: what the buffer has beside a position.
pub(crate) fn choose_ds_mrr(
    thd: &Thd,
    (is_on, forced_by_hint): (bool, bool),
    table: &Table,
    key: u32,
    rows: u64,
    range_info_size: usize,
    default_cost: f64,
    buffer_size: usize,
) -> Option<(f64, usize)> {
    let share = &table.share;
    // `key_uses_partial_cols`
    let is_partial = |p: &KeyPart| share.fields[p.field_index as usize].part_of_key >> key & 1 == 0;
    if !table.file.has_ds_mrr()
        || !(is_on || forced_by_hint)
        || key == share.primary_key && table.file.primary_key_is_clustered()
        || share.keys[key as usize].user_parts().iter().any(is_partial)
        || share.tmp_table != TmpTableType::NoTmpTable
    {
        return None;
    }
    let by_cost = thd.optimizer_switch(OPTIMIZER_SWITCH_MRR_COST_BASED) && !forced_by_hint;
    let min_size = || table.file.get_memory_buffer_size().unwrap_or(100 << 20);
    if by_cost && (rows <= 50 || table.file.stats().data_file_length < min_size()) {
        return None;
    }
    // `get_disk_sweep_mrr_cost`
    let elem_size = table.file.ref_length() as usize + range_info_size;
    let capacity = (buffer_size / elem_size) as u64;
    if capacity == 0 {
        return None;
    }
    let (full_steps, last_step) = (rows / capacity, rows % capacity);
    let mut used_size = buffer_size;
    if full_steps == 0 {
        let wanted = ((1.2 * last_step as f64) as u64).max(100) as usize;
        used_size = buffer_size.min(wanted * elem_size);
    }
    let mut cost = full_steps as f64 * sort_and_sweep_cost(table, capacity) + sort_and_sweep_cost(table, last_step);
    cost += table.index_scan_cost(key, rows as f64) + row_evaluate_cost(rows as f64);
    if !by_cost {
        cost = cost.min(default_cost);
    }
    (cost <= default_cost).then_some((cost, used_size))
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
