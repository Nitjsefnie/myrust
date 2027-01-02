// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/iterators/timing_iterator.h.

//! EXPLAIN ANALYZE: how often an iterator was started, how many rows it gave, and when.

use super::RowIterator;
use item::EvalContext;
use session::Reported;
use std::cell::Cell;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// `IteratorProfilerImpl`
#[derive(Debug, Default)]
pub struct IteratorProfiler {
    pub init_calls: Cell<u64>,
    pub rows: Cell<u64>,
    first_row: Cell<bool>,
    elapsed_first_row: Cell<Duration>,
    elapsed_other_rows: Cell<Duration>,
}

impl IteratorProfiler {
    /// `GetFirstRowMs`, `GetLastRowMs`: of all runs together.
    pub fn first_row_ms(&self) -> f64 {
        self.elapsed_first_row.get().as_secs_f64() * 1000.0
    }
    pub fn last_row_ms(&self) -> f64 {
        (self.elapsed_first_row.get() + self.elapsed_other_rows.get()).as_secs_f64() * 1000.0
    }

    fn stop_init(&self, start: Instant) {
        self.init_calls.set(self.init_calls.get() + 1);
        self.elapsed_first_row
            .set(self.elapsed_first_row.get() + start.elapsed());
        self.first_row.set(true);
    }

    fn stop_read(&self, start: Instant, found: bool) {
        let elapsed = match self.first_row.replace(false) {
            true => &self.elapsed_first_row,
            false => &self.elapsed_other_rows,
        };
        elapsed.set(elapsed.get() + start.elapsed());
        self.rows.set(self.rows.get() + u64::from(found));
    }
}

/// `TimingIterator`
pub struct TimingIterator {
    pub iterator: Box<dyn RowIterator>,
    pub profile: Rc<IteratorProfiler>,
}

impl RowIterator for TimingIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let start = Instant::now();
        let result = self.iterator.init(cx);
        self.profile.stop_init(start);
        result
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        let start = Instant::now();
        let result = self.iterator.read(cx);
        self.profile.stop_read(start, matches!(result, Ok(true)));
        result
    }

    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        self.iterator.set_null_row_flag(cx, null_row);
    }
    fn unlock_row(&mut self, cx: &mut EvalContext) {
        self.iterator.unlock_row(cx);
    }
    fn skipped_rows(&self) -> u64 {
        self.iterator.skipped_rows()
    }
    fn last_rowid(&self) -> &[u8] {
        self.iterator.last_rowid()
    }
}
