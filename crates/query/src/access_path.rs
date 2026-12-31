// Copyright (c) 2020, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/join_optimizer/access_path.h, sql/join_optimizer/access_path.cc.

//! The plan of a query: a tree in which each node says how rows are made from those of its children.

use crate::iterators::*;
use crate::pack_rows::TableCollection;
use crate::query_term::MaterializeIterator;
use crate::sql_opt_exec_shared::{IndexLookup, JoinType};
use crate::{Filesort, Lex};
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
    /// Groups in the order in which their first rows come.
    TemptableAggregate {
        child: Box<AccessPath>,
    },
    /// Without the rows that have the same values in the select list as one before.
    MaterializeDistinct {
        child: Box<AccessPath>,
    },
    Sort {
        child: Box<AccessPath>,
        filesort: Filesort,
        /// The rows are groups, whose aggregates are kept with them.
        after_groups: bool,
    },
    /// `REF`, `REF_OR_NULL`, `EQ_REF`
    IndexLookup {
        table: TableId,
        lookup: Box<IndexLookup>,
        join_type: JoinType,
        use_order: bool,
        reverse: bool,
    },
    ConstTable {
        table: TableId,
    },
    NestedLoopJoin {
        outer: Box<AccessPath>,
        inner: Box<AccessPath>,
        kind: JoinKind,
    },
    /// The rows of `inner` are put into the hash table.
    HashJoin {
        outer: Box<AccessPath>,
        inner: Box<AccessPath>,
        kind: JoinKind,
        equalities: Vec<HashJoinCondition>,
        extra_conditions: Vec<ItemId>,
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

    /// `NewIndexScanAccessPath`
    pub fn index_scan(table: TableId, idx: u32, use_order: bool, reverse: bool) -> AccessPath {
        let kind = AccessPathKind::IndexScan {
            table,
            idx,
            use_order,
            reverse,
        };
        AccessPath::new(kind, -1.0)
    }

    /// `NewRefAccessPath`, `NewRefOrNullAccessPath`, `NewEQRefAccessPath`
    pub fn index_lookup(
        table: TableId,
        lookup: IndexLookup,
        join_type: JoinType,
        use_order: bool,
        reverse: bool,
    ) -> AccessPath {
        let kind = AccessPathKind::IndexLookup {
            table,
            lookup: Box::new(lookup),
            join_type,
            use_order,
            reverse,
        };
        AccessPath::new(kind, -1.0)
    }

    /// `NewConstTableAccessPath`
    pub fn const_table(table: TableId) -> AccessPath {
        AccessPath::new(AccessPathKind::ConstTable { table }, 1.0)
    }

    /// `CreateNestedLoopAccessPath`
    pub fn nested_loop_join(outer: AccessPath, inner: AccessPath, kind: JoinKind) -> AccessPath {
        let (outer, inner) = (Box::new(outer), Box::new(inner));
        AccessPath::new(AccessPathKind::NestedLoopJoin { outer, inner, kind }, -1.0)
    }

    pub fn hash_join(
        outer: AccessPath,
        inner: AccessPath,
        kind: JoinKind,
        equalities: Vec<HashJoinCondition>,
        extra_conditions: Vec<ItemId>,
    ) -> AccessPath {
        let kind = AccessPathKind::HashJoin {
            outer: Box::new(outer),
            inner: Box::new(inner),
            kind,
            equalities,
            extra_conditions,
        };
        AccessPath::new(kind, -1.0)
    }

    /// `NewAggregateAccessPath`
    pub fn sort(self, filesort: Filesort, after_groups: bool) -> AccessPath {
        let rows = self.num_output_rows;
        let limited = if filesort.limit == u64::MAX {
            rows
        } else {
            rows.min(filesort.limit as f64)
        };
        let kind = AccessPathKind::Sort {
            child: Box::new(self),
            filesort,
            after_groups,
        };
        AccessPath::new(kind, limited)
    }

    pub fn temptable_aggregate(self) -> AccessPath {
        AccessPath::new(AccessPathKind::TemptableAggregate { child: Box::new(self) }, -1.0)
    }

    pub fn distinct(self) -> AccessPath {
        AccessPath::new(AccessPathKind::MaterializeDistinct { child: Box::new(self) }, -1.0)
    }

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
            AccessPathKind::TableScan { table } => {
                let columns = lex[*table].set_operation.map(|_| lex[block].fields.clone());
                match MaterializeIterator::new(lex, tables, *table, &columns.unwrap_or_default()) {
                    Some(materialize) => Box::new(materialize),
                    None => Box::new(TableScanIterator { table: *table }),
                }
            }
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
            AccessPathKind::IndexLookup {
                table,
                lookup,
                join_type,
                use_order,
                reverse,
            } => {
                let inner = RefIterator {
                    table: *table,
                    is_covering: lex[*table].covering_keys >> lookup.key.unwrap() & 1 != 0,
                    lookup: (**lookup).clone(),
                    use_order: *use_order,
                    reverse: *reverse,
                    is_unique: false,
                    state: RefState::First,
                    last_key: Vec::new(),
                };
                if *join_type == JoinType::EqRef {
                    return Box::new(EqRefIterator {
                        inner,
                        key_err: true,
                        first: true,
                    });
                }
                Box::new(inner)
            }
            AccessPathKind::ConstTable { table } => Box::new(ConstIterator {
                table: *table,
                first: true,
            }),
            AccessPathKind::NestedLoopJoin { outer, inner, kind } => {
                Box::new(NestedLoopIterator::new(make(outer), make(inner), *kind))
            }
            AccessPathKind::HashJoin {
                outer,
                inner,
                kind,
                equalities,
                extra_conditions,
            } => Box::new(HashJoinIterator::new(
                make(inner),
                make(outer),
                inner.collect_tables(lex, tables),
                *kind,
                equalities.clone(),
                extra_conditions.clone(),
            )),
            AccessPathKind::Sort {
                child,
                filesort,
                after_groups,
            } => {
                let join = lex[block].join.as_ref().expect("the query was optimized");
                let sums = if *after_groups {
                    join.sum_funcs.clone()
                } else {
                    Vec::new()
                };
                let rows = SavedRows::new(child.collect_tables(lex, tables), sums);
                Box::new(SortingIterator::new(
                    make(child),
                    filesort.clone(),
                    rows,
                    child.num_output_rows,
                ))
            }
            AccessPathKind::MaterializeDistinct { child } => {
                let join = lex[block].join.as_ref().expect("the query was optimized");
                Box::new(DistinctIterator::new(make(child), join.fields.clone()))
            }
            AccessPathKind::Aggregate { child } | AccessPathKind::TemptableAggregate { child } => {
                let join = lex[block].join.as_ref().expect("the query was optimized");
                let mut source = make(child);
                if matches!(self.kind, AccessPathKind::TemptableAggregate { .. }) {
                    let rows = SavedRows::new(child.collect_tables(lex, tables), Vec::new());
                    source = Box::new(GroupingIterator::new(source, join.group_fields.clone(), rows));
                }
                Box::new(AggregateIterator::new(
                    source,
                    !join.grouped && !join.group_optimized_away,
                    join.sum_funcs.clone(),
                    &join.group_fields,
                    join.fields.clone(),
                    lex[block].leaf_tables.clone(),
                    child.collect_tables(lex, tables),
                ))
            }
        }
    }

    /// `GetUsedTables`: the tables whose rows it gives, in the order of the plan.
    pub fn used_tables(&self, out: &mut Vec<TableId>) {
        match &self.kind {
            AccessPathKind::TableScan { table }
            | AccessPathKind::IndexScan { table, .. }
            | AccessPathKind::IndexLookup { table, .. }
            | AccessPathKind::ConstTable { table } => out.push(*table),
            AccessPathKind::NestedLoopJoin { outer, inner, .. } | AccessPathKind::HashJoin { outer, inner, .. } => {
                outer.used_tables(out);
                inner.used_tables(out);
            }
            AccessPathKind::ZeroRows { pruned_tables, .. } => out.extend(pruned_tables),
            AccessPathKind::FakeSingleRow | AccessPathKind::ZeroRowsAggregated { .. } => {}
            AccessPathKind::Filter { child, .. }
            | AccessPathKind::LimitOffset { child, .. }
            | AccessPathKind::Sort { child, .. }
            | AccessPathKind::MaterializeDistinct { child }
            | AccessPathKind::TemptableAggregate { child }
            | AccessPathKind::Aggregate { child } => child.used_tables(out),
        }
    }

    pub(crate) fn collect_tables(&self, lex: &Lex, tables: &OpenTables) -> TableCollection {
        let mut used = Vec::new();
        self.used_tables(&mut used);
        let first = lex.unit.map(|unit| lex[unit].query_blocks[0]);
        let row_ids = lex.needs_row_ids && used.iter().all(|&t| lex[t].query_block == first);
        let used: Vec<_> = used.into_iter().map(|t| (t, lex[t].map, false)).collect();
        TableCollection::new(tables, &used, row_ids, if row_ids { !0 } else { 0 })
    }
}
