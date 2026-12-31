// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/iterators/basic_row_iterators.h.

//! Iterators that have no other below them.

use super::RowIterator;
use item::EvalContext;
use session::Reported;

/// `FakeSingleRowIterator`: one row, which reads no table.
#[derive(Default)]
pub struct FakeSingleRowIterator {
    has_row: bool,
}

impl RowIterator for FakeSingleRowIterator {
    fn init(&mut self, _: &mut EvalContext) -> Result<(), Reported> {
        self.has_row = true;
        Ok(())
    }
    fn read(&mut self, _: &mut EvalContext) -> Result<bool, Reported> {
        Ok(std::mem::take(&mut self.has_row))
    }
    fn set_null_row_flag(&mut self, _: &mut EvalContext, _: bool) {}
    fn unlock_row(&mut self, _: &mut EvalContext) {}
}

/// `ZeroRowsIterator`
pub struct ZeroRowsIterator;

impl RowIterator for ZeroRowsIterator {
    fn init(&mut self, _: &mut EvalContext) -> Result<(), Reported> {
        Ok(())
    }
    fn read(&mut self, _: &mut EvalContext) -> Result<bool, Reported> {
        Ok(false)
    }
    fn set_null_row_flag(&mut self, _: &mut EvalContext, _: bool) {}
    fn unlock_row(&mut self, _: &mut EvalContext) {}
}
