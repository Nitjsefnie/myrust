// Copyright (c) 2020, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/join_optimizer/access_path.h, sql/join_optimizer/access_path.cc.

//! The plan of a query: a tree in which each node says how rows are made from those of its children.

use crate::Lex;
use crate::iterators::*;
use crate::pack_rows::TableCollection;
use item::{ItemId, OpenTables, QueryBlockId, TableId};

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
        /// The tables that need not be read therefore (`child`).
        pruned_tables: Vec<TableId>,
    },
    /// One row all the same: the aggregates of no row.
    ZeroRowsAggregated {
        cause: &'static str,
    },
    TableScan {
        table: TableId,
    },
    IndexScan {
        table: TableId,
        idx: u32,
        use_order: bool,
        reverse: bool,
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
    Aggregate {
        child: Box<AccessPath>,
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
        let kind = AccessPathKind::ZeroRows {
            cause,
            pruned_tables: Vec::new(),
        };
        AccessPath::new(kind, 0.0)
    }

    /// `NewZeroRowsAggregatedAccessPath`
    pub fn zero_rows_aggregated(cause: &'static str) -> AccessPath {
        AccessPath::new(AccessPathKind::ZeroRowsAggregated { cause }, 1.0)
    }

    /// `NewTableScanAccessPath`
    pub fn table_scan(table: TableId) -> AccessPath {
        AccessPath::new(AccessPathKind::TableScan { table }, -1.0)
    }

    /// `NewAggregateAccessPath`
    pub fn aggregate(self) -> AccessPath {
        AccessPath::new(AccessPathKind::Aggregate { child: Box::new(self) }, -1.0)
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

    /// `CreateIteratorFromAccessPath`; `block` is the query whose JOIN it belongs to.
    pub fn create_iterator(&self, lex: &Lex, tables: &OpenTables, block: QueryBlockId) -> Box<dyn RowIterator> {
        let make = |child: &AccessPath| child.create_iterator(lex, tables, block);
        match &self.kind {
            AccessPathKind::ZeroRows { pruned_tables, .. } => Box::new(ZeroRowsIterator {
                pruned_tables: pruned_tables.clone(),
            }),
            AccessPathKind::ZeroRowsAggregated { .. } => Box::new(ZeroRowsAggregatedIterator {
                tables: lex[block].leaf_tables.clone(),
                fields: lex[block].fields.clone(),
                has_row: false,
            }),
            AccessPathKind::TableScan { table } => Box::new(TableScanIterator { table: *table }),
            AccessPathKind::IndexScan {
                table,
                idx,
                use_order,
                reverse,
            } => Box::new(IndexScanIterator {
                table: *table,
                idx: *idx,
                use_order: *use_order,
                reverse: *reverse,
                is_covering: lex[*table].covering_keys >> idx & 1 != 0,
                first: true,
            }),
            AccessPathKind::FakeSingleRow => Box::new(FakeSingleRowIterator::default()),
            AccessPathKind::Filter { child, condition } => Box::new(FilterIterator::new(make(child), *condition)),
            AccessPathKind::LimitOffset {
                child,
                limit,
                offset,
                count_all_rows,
                reject_multiple_rows,
            } => Box::new(LimitOffsetIterator::new(
                make(child),
                *limit,
                *offset,
                *count_all_rows,
                *reject_multiple_rows,
            )),
            AccessPathKind::Aggregate { child } => {
                let join = lex[block].join.as_ref().expect("the query was optimized");
                Box::new(AggregateIterator::new(
                    make(child),
                    join.implicit_grouping,
                    join.sum_funcs.clone(),
                    &join.group_fields,
                    lex[block].fields.clone(),
                    lex[block].leaf_tables.clone(),
                    child.collect_tables(lex, tables),
                ))
            }
        }
    }

    /// `GetUsedTables`: the tables whose rows it gives, in the order of the plan.
    pub fn used_tables(&self, out: &mut Vec<TableId>) {
        match &self.kind {
            AccessPathKind::TableScan { table } | AccessPathKind::IndexScan { table, .. } => out.push(*table),
            AccessPathKind::ZeroRows { pruned_tables, .. } => out.extend(pruned_tables),
            AccessPathKind::FakeSingleRow | AccessPathKind::ZeroRowsAggregated { .. } => {}
            AccessPathKind::Filter { child, .. }
            | AccessPathKind::LimitOffset { child, .. }
            | AccessPathKind::Aggregate { child } => child.used_tables(out),
        }
    }

    fn collect_tables(&self, lex: &Lex, tables: &OpenTables) -> TableCollection {
        let mut used = Vec::new();
        self.used_tables(&mut used);
        let used: Vec<_> = used.into_iter().map(|t| (t, lex[t].map, false)).collect();
        TableCollection::new(tables, &used, false, 0)
    }
}
