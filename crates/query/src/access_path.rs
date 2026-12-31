// Copyright (c) 2020, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/join_optimizer/access_path.h, sql/join_optimizer/access_path.cc.

//! The plan of a query: a tree in which each node says how rows are made from those of its children.

use crate::iterators::*;
use item::ItemId;

#[derive(Clone, Debug)]
pub struct AccessPath {
    pub kind: AccessPathKind,
    /// `num_output_rows()`; negative: not known.
    pub num_output_rows: f64,
    pub cost: f64,
    pub init_cost: f64,
}

/// `AccessPath::Type`, with what each has of its own.
#[derive(Clone, Debug)]
pub enum AccessPathKind {
    /// No row at all, for the reason that EXPLAIN shows.
    ZeroRows {
        cause: &'static str,
    },
    /// One row that reads nothing: a query without tables.
    FakeSingleRow,
    Filter {
        child: Box<AccessPath>,
        condition: ItemId,
    },
    LimitOffset {
        child: Box<AccessPath>,
        limit: u64,
        offset: u64,
        /// SQL_CALC_FOUND_ROWS: rows beyond the limit are read to be counted.
        count_all_rows: bool,
        reject_multiple_rows: bool,
    },
}

impl AccessPath {
    fn new(kind: AccessPathKind, num_output_rows: f64) -> AccessPath {
        AccessPath {
            kind,
            num_output_rows,
            cost: 0.0,
            init_cost: 0.0,
        }
    }

    /// `NewZeroRowsAccessPath`
    pub fn zero_rows(cause: &'static str) -> AccessPath {
        AccessPath::new(AccessPathKind::ZeroRows { cause }, 0.0)
    }

    /// `NewFakeSingleRowAccessPath`
    pub fn fake_single_row() -> AccessPath {
        AccessPath::new(AccessPathKind::FakeSingleRow, 1.0)
    }

    /// `NewFilterAccessPath`, `CopyBasicProperties`
    pub fn filter(self, condition: ItemId) -> AccessPath {
        AccessPath {
            num_output_rows: self.num_output_rows,
            cost: self.cost,
            init_cost: self.init_cost,
            kind: AccessPathKind::Filter {
                child: Box::new(self),
                condition,
            },
        }
    }

    /// `NewLimitOffsetAccessPath`, `EstimateLimitOffsetCost`
    pub fn limit_offset(self, limit: u64, offset: u64, count_all_rows: bool, reject_multiple_rows: bool) -> AccessPath {
        let (rows, cost, init_cost) = (self.num_output_rows, self.cost, self.init_cost);
        let mut path = AccessPath::new(
            AccessPathKind::LimitOffset {
                child: Box::new(self),
                limit,
                offset,
                count_all_rows,
                reject_multiple_rows,
            },
            rows,
        );
        (path.cost, path.init_cost) = (cost, init_cost);
        if rows >= 0.0 {
            path.num_output_rows = if offset as f64 >= rows {
                0.0
            } else {
                rows.min(limit as f64) - offset as f64
            };
            if rows > 0.0 {
                let part = |n: f64| init_cost + n.min(rows) / rows * (cost - init_cost);
                path.init_cost = part(offset as f64);
                path.cost = if count_all_rows { cost } else { part(limit as f64) };
            }
        }
        path
    }

    /// `CreateIteratorFromAccessPath`
    pub fn create_iterator(&self) -> Box<dyn RowIterator> {
        match &self.kind {
            AccessPathKind::ZeroRows { .. } => Box::new(ZeroRowsIterator),
            AccessPathKind::FakeSingleRow => Box::new(FakeSingleRowIterator::default()),
            AccessPathKind::Filter { child, condition } => {
                Box::new(FilterIterator::new(child.create_iterator(), *condition))
            }
            AccessPathKind::LimitOffset {
                child,
                limit,
                offset,
                count_all_rows,
                reject_multiple_rows,
            } => Box::new(LimitOffsetIterator::new(
                child.create_iterator(),
                *limit,
                *offset,
                *count_all_rows,
                *reject_multiple_rows,
            )),
        }
    }
}
