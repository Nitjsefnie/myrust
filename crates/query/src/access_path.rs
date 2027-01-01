// Copyright (c) 2020, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/join_optimizer/access_path.h, sql/join_optimizer/access_path.cc.

//! The plan of a query: a tree in which each node says how rows are made from those of its children.

use crate::Lex;
use crate::iterators::*;
use crate::pack_rows::TableCollection;
use crate::range_optimizer::IndexRangeScan;
use crate::sql_opt_exec_shared::{IndexLookup, JoinType};
use crate::sql_tmp_table::TempTableParam;
use crate::table_function::{TableFunctionIterator, TableFunctionJson};
use item::{ItemId, OpenTables, QueryBlockId, QueryExpressionId, TableId};
use std::sync::atomic::Ordering::Relaxed;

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
    IndexRangeScan(Box<IndexRangeScan>),
    /// The rows of `VALUES`, of this block.
    TableValueConstructor {
        block: QueryBlockId,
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
    Aggregate(Box<AggregatePath>),
    /// Groups in the order in which their first rows come: they are rows of a table.
    TemptableAggregate(Box<TemptableAggregatePath>),
    Materialize(Box<MaterializePath>),
    /// Each row is put into the record of a table, but not written.
    Stream(Box<StreamPath>),
    /// The rows of several queries one after the other, each with the block its path belongs to.
    Append {
        children: Vec<(AccessPath, QueryBlockId)>,
    },
    /// `MATERIALIZED_TABLE_FUNCTION`
    MaterializedTableFunction(Box<TableFunctionPath>),
    /// The rows that a recursive reference has not seen yet.
    FollowTail {
        table: TableId,
        stored_rows: Generation,
    },
    /// Tells those that depend on the rows of `child` that there is another one.
    CacheInvalidator {
        child: Box<AccessPath>,
        name: Box<[u8]>,
        generation: Generation,
    },
    Sort {
        child: Box<AccessPath>,
        filesort: Filesort,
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

#[derive(Clone, Debug)]
pub struct TableFunctionPath {
    pub table: TableId,
    pub function: TableFunctionJson,
    pub table_path: AccessPath,
}

#[derive(Clone, Debug)]
pub struct AggregatePath {
    pub child: AccessPath,
    pub group_fields: Vec<ItemId>,
    pub sum_funcs: Vec<ItemId>,
    /// `get_current_fields`
    pub fields: Vec<ItemId>,
}

#[derive(Clone, Debug)]
pub struct TemptableAggregatePath {
    pub child: AccessPath,
    pub param: TempTableParam,
    pub table: TableId,
    pub table_path: AccessPath,
    pub ref_slice: usize,
    /// The aggregates, each with an item that reads its column.
    pub sums: Vec<(ItemId, ItemId)>,
}

/// `MaterializePathParameters`
#[derive(Clone, Debug)]
pub struct MaterializePath {
    pub operands: Vec<MaterializeOperand>,
    pub table: TableId,
    pub table_path: AccessPath,
    pub cte: Option<(u32, u32)>,
    pub unit: Option<QueryExpressionId>,
    pub ref_slice: Option<usize>,
    pub rematerialize: bool,
    pub limit_rows: u64,
    pub reject_multiple_rows: bool,
    pub invalidators: Vec<Generation>,
}

/// `MaterializePathParameters::Operand`: `path` belongs to the JOIN of `block`.
#[derive(Clone, Debug)]
pub struct MaterializeOperand {
    pub path: AccessPath,
    pub block: QueryBlockId,
    pub items_to_copy: Option<Vec<(ItemId, u16)>>,
    pub disable_deduplication_by_hash_field: bool,
    pub is_recursive_reference: bool,
    pub first_distinct: usize,
    pub operand_idx: usize,
    pub total_operands: usize,
}

impl MaterializeOperand {
    /// `SingleMaterializeQueryBlock`
    pub fn single(
        path: AccessPath,
        block: QueryBlockId,
        items_to_copy: Option<Vec<(ItemId, u16)>>,
    ) -> MaterializeOperand {
        MaterializeOperand {
            path,
            block,
            items_to_copy,
            disable_deduplication_by_hash_field: false,
            is_recursive_reference: false,
            first_distinct: 0,
            operand_idx: 0,
            total_operands: 1,
        }
    }
}

#[derive(Clone, Debug)]
pub struct StreamPath {
    pub child: AccessPath,
    /// The query the rows come from.
    pub block: QueryBlockId,
    pub table: TableId,
    pub items_to_copy: Vec<(ItemId, u16)>,
    pub ref_slice: Option<usize>,
}

impl AccessPath {
    pub(crate) fn new(kind: AccessPathKind, num_output_rows: f64) -> AccessPath {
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

    pub fn index_range_scan(scan: IndexRangeScan) -> AccessPath {
        AccessPath::new(AccessPathKind::IndexRangeScan(Box::new(scan)), -1.0)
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

    /// `NewSortAccessPath`
    pub fn sort(self, filesort: Filesort) -> AccessPath {
        let rows = self.num_output_rows;
        let limited = if filesort.limit == u64::MAX {
            rows
        } else {
            rows.min(filesort.limit as f64)
        };
        let child = Box::new(self);
        AccessPath::new(AccessPathKind::Sort { child, filesort }, limited)
    }

    /// `NewMaterializeAccessPath`
    pub fn materialize(path: MaterializePath) -> AccessPath {
        let rows = path.table_path.num_output_rows;
        AccessPath::new(AccessPathKind::Materialize(Box::new(path)), rows)
    }

    /// `NewStreamingAccessPath`, `CopyBasicProperties`
    pub fn stream(path: StreamPath) -> AccessPath {
        let (rows, cost, init_cost) = (path.child.num_output_rows, path.child.cost, path.child.init_cost);
        AccessPath {
            kind: AccessPathKind::Stream(Box::new(path)),
            num_output_rows: rows,
            cost,
            init_cost,
        }
    }

    /// The path that gives the rows of this one, if there is just one and it is not a table filled before.
    pub fn child_mut(&mut self) -> Option<&mut AccessPath> {
        match &mut self.kind {
            AccessPathKind::Filter { child, .. }
            | AccessPathKind::LimitOffset { child, .. }
            | AccessPathKind::CacheInvalidator { child, .. }
            | AccessPathKind::Sort { child, .. } => Some(child),
            AccessPathKind::Aggregate(a) => Some(&mut a.child),
            AccessPathKind::TemptableAggregate(a) => Some(&mut a.child),
            AccessPathKind::Stream(s) => Some(&mut s.child),
            AccessPathKind::Materialize(m) => m.operands.first_mut().map(|o| &mut o.path),
            _ => None,
        }
    }

    /// `MoveCompositeIteratorsFromTablePath`: filters, sorts and limits that belong to the reading of the table stand above the materialization, not
    /// in it.
    pub fn move_composites_from_table_path(self) -> AccessPath {
        let AccessPath {
            kind: AccessPathKind::Materialize(mut materialize),
            num_output_rows,
            cost,
            init_cost,
        } = self
        else {
            return self;
        };
        let nothing = AccessPath::zero_rows("");
        let mut table_path = std::mem::replace(&mut materialize.table_path, nothing);
        let mut bottom = &mut table_path;
        while bottom.child_mut().is_some() {
            bottom = bottom.child_mut().expect("just asked");
        }
        if matches!(bottom.kind, AccessPathKind::ZeroRows { .. }) {
            return table_path;
        }
        materialize.table_path = bottom.clone();
        *bottom = AccessPath {
            kind: AccessPathKind::Materialize(materialize),
            num_output_rows,
            cost,
            init_cost,
        };
        table_path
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
            AccessPathKind::TableScan { table } => Box::new(TableScanIterator::new(*table)),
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
            AccessPathKind::IndexRangeScan(scan) => {
                let is_covering = lex[scan.table].covering_keys >> scan.index & 1 != 0;
                Box::new(IndexRangeScanIterator::new((**scan).clone(), is_covering))
            }
            AccessPathKind::TableValueConstructor { block } => Box::new(TableValueConstructorIterator {
                rows: lex[*block].row_value_list.clone().unwrap_or_default(),
                slots: lex[*block].values_slots.clone(),
                next: 0,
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
            AccessPathKind::Sort { child, filesort } => Box::new(SortingIterator::new(
                make(child),
                filesort.clone(),
                child.num_output_rows,
            )),
            AccessPathKind::Aggregate(a) => {
                let join = lex[block].join.as_ref().expect("the query was optimized");
                Box::new(AggregateIterator::new(
                    make(&a.child),
                    !join.grouped && !join.group_optimized_away,
                    a.sum_funcs.clone(),
                    &a.group_fields,
                    a.fields.clone(),
                    lex[block].leaf_tables.clone(),
                    a.child.collect_tables(lex, tables),
                    join.slices.clone(),
                ))
            }
            AccessPathKind::TemptableAggregate(a) => {
                let join = lex[block].join.as_ref().expect("the query was optimized");
                Box::new(TemptableAggregateIterator {
                    source: make(&a.child),
                    table: a.table,
                    table_iterator: make(&a.table_path),
                    param: a.param.clone(),
                    sums: a.sums.clone(),
                    slices: join.slices.clone(),
                    ref_slice: a.ref_slice,
                })
            }
            AccessPathKind::Materialize(m) => {
                let operand = |o: &MaterializeOperand| Operand {
                    source: o.path.create_iterator(lex, tables, o.block),
                    items_to_copy: o.items_to_copy.clone(),
                    disable_deduplication_by_hash_field: o.disable_deduplication_by_hash_field,
                    is_recursive_reference: o.is_recursive_reference,
                    first_distinct: o.first_distinct,
                    operand_idx: o.operand_idx,
                    total_operands: o.total_operands,
                };
                let operands = m.operands.iter().map(operand).collect();
                let mut iterator = MaterializeIterator::new(m.table, operands, make(&m.table_path));
                if let Some((clause, element)) = m.cte {
                    let cte = &lex.with_clauses[clause as usize].list[element as usize];
                    iterator.clones = cte.tmp_tables.iter().copied().filter(|&t| t != m.table).collect();
                }
                let slices = || {
                    lex[block]
                        .join
                        .as_ref()
                        .expect("the query was optimized")
                        .slices
                        .clone()
                };
                iterator.ref_slice = m.ref_slice.map(|slice| (slices(), slice));
                iterator.rematerialize = m.rematerialize;
                iterator.limit_rows = m.limit_rows;
                iterator.reject_multiple_rows = m.reject_multiple_rows;
                iterator.invalidators = m.invalidators.iter().map(|g| (g.clone(), g.load(Relaxed))).collect();
                if let Some(unit) = m.unit {
                    iterator.correlated_tables = lex.correlated_tables(unit);
                    let is_recursive = lex[unit].first_recursive.is_some() && lex[unit].derived_table.is_some();
                    iterator.recursive_rows = is_recursive.then(|| lex[unit].stored_rows.clone());
                }
                Box::new(iterator)
            }
            AccessPathKind::Stream(s) => {
                let slices = lex[s.block]
                    .join
                    .as_ref()
                    .expect("the query was optimized")
                    .slices
                    .clone();
                Box::new(StreamingIterator {
                    source: s.child.create_iterator(lex, tables, s.block),
                    table: s.table,
                    items_to_copy: s.items_to_copy.clone(),
                    slices,
                    output_slice: s.ref_slice,
                    input_slice: 0,
                    correlated_tables: lex[s.block]
                        .master
                        .map(|e| lex.correlated_tables(e))
                        .unwrap_or_default(),
                })
            }
            AccessPathKind::Append { children } => Box::new(AppendIterator {
                children: (children.iter())
                    .map(|(child, block)| child.create_iterator(lex, tables, *block))
                    .collect(),
                current: 0,
            }),
            AccessPathKind::MaterializedTableFunction(f) => Box::new(TableFunctionIterator {
                table: f.table,
                function: f.function.clone(),
                table_iterator: make(&f.table_path),
            }),
            AccessPathKind::FollowTail { table, stored_rows } => Box::new(FollowTailIterator {
                table: *table,
                stored_rows: stored_rows.clone(),
                read_rows: 0,
                end_of_current_iteration: 0,
                recursive_iteration_count: 0,
                scanned: None,
            }),
            AccessPathKind::CacheInvalidator { child, generation, .. } => Box::new(CacheInvalidatorIterator {
                source: make(child),
                generation: generation.clone(),
            }),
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
            AccessPathKind::IndexRangeScan(scan) => out.push(scan.table),
            AccessPathKind::ZeroRows { pruned_tables, .. } => out.extend(pruned_tables),
            AccessPathKind::FakeSingleRow
            | AccessPathKind::TableValueConstructor { .. }
            | AccessPathKind::ZeroRowsAggregated { .. } => {}
            AccessPathKind::Filter { child, .. }
            | AccessPathKind::LimitOffset { child, .. }
            | AccessPathKind::CacheInvalidator { child, .. }
            | AccessPathKind::Sort { child, .. } => child.used_tables(out),
            AccessPathKind::Aggregate(a) => a.child.used_tables(out),
            AccessPathKind::TemptableAggregate(a) => out.push(a.table),
            AccessPathKind::Materialize(m) => m.table_path.used_tables(out),
            AccessPathKind::Stream(s) => out.push(s.table),
            AccessPathKind::MaterializedTableFunction(f) => out.push(f.table),
            AccessPathKind::FollowTail { table, .. } => out.push(*table),
            AccessPathKind::Append { children } => children.iter().for_each(|(c, _)| c.used_tables(out)),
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
