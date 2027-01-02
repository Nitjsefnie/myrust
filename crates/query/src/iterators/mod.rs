// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/iterators/row_iterator.h.

//! What runs a plan: every access path becomes an iterator, which has the next row in the record buffers of its tables.

mod basic_row_iterators;
mod bka_iterator;
mod composite_iterators;
mod ds_mrr;
mod group_index_skip_scan;
mod hash_join_iterator;
mod index_condition;
mod index_merge;
mod index_range_scan;
mod index_skip_scan;
mod materialize;
mod ref_row_iterators;
mod rowid_ordered_retrieval;
mod sorting_iterator;
mod timing_iterator;
mod weedout_iterator;
mod window_iterators;

pub(crate) use basic_row_iterators::check;
pub use basic_row_iterators::*;
pub use bka_iterator::*;
pub use composite_iterators::*;
pub use ds_mrr::*;
pub use group_index_skip_scan::GroupIndexSkipScanIterator;
pub use hash_join_iterator::*;
pub use index_condition::PushedCondition;
pub use index_merge::IndexMergeIterator;
pub use index_range_scan::*;
pub use index_skip_scan::IndexSkipScanIterator;
pub use materialize::*;
pub use ref_row_iterators::*;
pub use rowid_ordered_retrieval::*;
use sorting_iterator::Tables;
pub use sorting_iterator::{Filesort, SavedRows, SortField, SortingIterator};
pub use timing_iterator::*;
pub use weedout_iterator::*;
pub use window_iterators::*;

use item::EvalContext;
use session::Reported;

/// `RowIterator`
pub trait RowIterator {
    /// `Init`: before the first row; again, to read all rows once more.
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported>;

    /// `Read`: `false` after the last row.
    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported>;

    /// `SetNullRowFlag`: from now on the tables read have only NULL, as an outer join needs it.
    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool);

    /// `UnlockRow`: the row read last does not belong to the result; an engine need not keep it locked.
    fn unlock_row(&mut self, cx: &mut EvalContext);

    /// How many rows were read past a limit, to be counted (`m_skipped_rows`).
    fn skipped_rows(&self) -> u64 {
        0
    }

    /// `RowIDCapableRowIterator::last_rowid`: where the row read last is in its table. Only what a union or an intersection reads knows it.
    fn last_rowid(&self) -> &[u8] {
        unreachable!("the plan has rows in the order of their positions")
    }
}
