// Copyright (c) 2020, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/join_optimizer/access_path.h, sql/join_optimizer/access_path.cc.

//! The plan of a query: a tree in which each node says how rows are made from those of its children.

use crate::Lex;
use crate::iterators::*;
use crate::pack_rows::TableCollection;
use crate::range_optimizer::{
    GroupIndexSkipScan, IndexMerge, IndexRangeScan, IndexSkipScan, RowIdIntersection, RowIdUnion,
};
use crate::sql_opt_exec_shared::{IndexLookup, JoinType};
use crate::sql_tmp_table::TempTableParam;
use crate::table_function::{TableFunctionIterator, TableFunctionJson};
use item::{ItemId, OpenTables, QueryBlockId, QueryExpressionId, TableId};
use std::cell::{OnceCell, RefCell};
use std::rc::Rc;
use std::sync::atomic::Ordering::Relaxed;

#[derive(Clone, Debug)]
pub struct AccessPath {
    pub kind: AccessPathKind,
    /// `num_output_rows()`; negative: not known.
    pub num_output_rows: f64,
    pub cost: f64,
    pub init_cost: f64,
    /// `iterator->GetProfiler()`: for EXPLAIN ANALYZE.
    pub profile: OnceCell<Rc<IteratorProfiler>>,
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
    IndexSkipScan(Box<IndexSkipScan>),
    GroupIndexSkipScan(Box<GroupIndexSkipScan>),
    IndexMerge(Box<IndexMerge>),
    /// The best range for each row of the tables before, which `tab` of the plan of `block` tells.
    DynamicIndexRangeScan {
        table: TableId,
        block: QueryBlockId,
        tab: usize,
    },
    RowIdIntersection(Box<RowIdIntersection>),
    RowIdUnion(Box<RowIdUnion>),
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
    /// `WINDOW`: the functions over a window.
    Window(Box<WindowPath>),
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
    /// Of the rows with the same positions in these tables only the first.
    Weedout {
        child: Box<AccessPath>,
        tables: Vec<TableId>,
    },
    /// `ALTERNATIVE`: the lookup `child`, or all rows when one of these columns of a left operand is NULL.
    Alternative {
        child: Box<AccessPath>,
        table_scan: Box<AccessPath>,
        table: TableId,
        guards: Vec<(ItemId, usize)>,
    },
    /// `REMOVE_DUPLICATES_ON_INDEX`, and with `inner` `NESTED_LOOP_SEMIJOIN_WITH_DUPLICATE_REMOVAL`: of the rows with the same first bytes of
    /// the key only the first, or the first for which `inner` has a row.
    RemoveDuplicatesOnIndex {
        child: Box<AccessPath>,
        inner: Option<Box<AccessPath>>,
        table: TableId,
        key: u32,
        key_length: u32,
    },
    /// `REF`, `REF_OR_NULL`, `EQ_REF`
    IndexLookup {
        table: TableId,
        lookup: Box<IndexLookup>,
        join_type: JoinType,
        use_order: bool,
        reverse: bool,
    },
    /// `FULL_TEXT_SEARCH`: the rows that `ft_func` finds in its index
    FullTextSearch {
        table: TableId,
        lookup: Box<IndexLookup>,
        ft_func: ItemId,
        use_order: bool,
    },
    ConstTable {
        table: TableId,
        /// The row has not been read while the plan was made.
        lookup: Option<Box<IndexLookup>>,
    },
    /// COUNT(*) of the whole table, by an engine that has to count.
    UnqualifiedCount {
        table: TableId,
    },
    NestedLoopJoin {
        outer: Box<AccessPath>,
        inner: Box<AccessPath>,
        kind: JoinKind,
    },
    /// `BKA_JOIN`: batched key access.
    BkaJoin(Box<BkaJoinPath>),
    /// `MRR`: the inner table of a batched join.
    Mrr {
        table: TableId,
        lookup: Box<IndexLookup>,
        batch: Rc<RefCell<BkaBatch>>,
        /// As in `IndexRangeScan`.
        mrr_is_on: bool,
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
pub struct BkaJoinPath {
    pub outer: AccessPath,
    pub inner: AccessPath,
    pub kind: JoinKind,
    pub mrr_length_per_rec: usize,
    pub rec_per_key: f64,
    /// What the two iterators share.
    pub batch: Rc<RefCell<BkaBatch>>,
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
    /// `rollup_group_items`, `rollup_sums`, for GROUP BY ... WITH ROLLUP.
    pub rollup: Option<Vec<ItemId>>,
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
    /// `JOIN::reset` empties it: it belongs to a query that depends on the row around it.
    pub reset_with_join: bool,
    pub limit_rows: u64,
    pub reject_multiple_rows: bool,
    pub invalidators: Vec<Generation>,
    /// The tables whose rows tell them.
    pub invalidator_names: Vec<String>,
    /// `subquery_cost`, `subquery_rows`: of what fills the table alone.
    pub subquery_cost: f64,
    pub subquery_rows: f64,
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
pub struct WindowPath {
    pub child: AccessPath,
    /// The query block, and the number of the window in `Lex::windows`.
    pub block: QueryBlockId,
    pub window: u32,
    /// Where its rows go; `None`: there is one row at most, which stays where it is.
    pub table: Option<TableId>,
    pub items_to_copy: Vec<(ItemId, u16)>,
    pub output_slice: Option<usize>,
    pub needs_buffering: bool,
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
            cost: -1.0,
            init_cost: -1.0,
            profile: OnceCell::new(),
        }
    }

    /// Of a path that reads nothing.
    fn without_cost(kind: AccessPathKind, num_output_rows: f64) -> AccessPath {
        AccessPath {
            cost: 0.0,
            init_cost: 0.0,
            ..AccessPath::new(kind, num_output_rows)
        }
    }

    /// `CopyBasicProperties`
    fn with_properties_of(kind: AccessPathKind, (rows, cost, init_cost): (f64, f64, f64)) -> AccessPath {
        AccessPath {
            cost,
            init_cost,
            ..AccessPath::new(kind, rows)
        }
    }

    fn properties(&self) -> (f64, f64, f64) {
        (self.num_output_rows, self.cost, self.init_cost)
    }

    /// `NewZeroRowsAccessPath`
    pub fn zero_rows(cause: &'static str) -> AccessPath {
        let kind = AccessPathKind::ZeroRows {
            cause,
            pruned_tables: Vec::new(),
        };
        AccessPath::without_cost(kind, 0.0)
    }

    /// `NewZeroRowsAccessPath` in place of `child`.
    pub fn pruned(child: AccessPath, cause: &'static str) -> AccessPath {
        let mut pruned_tables = Vec::new();
        child.used_tables(&mut pruned_tables);
        AccessPath::without_cost(AccessPathKind::ZeroRows { cause, pruned_tables }, 0.0)
    }

    /// `NewMRRAccessPath`
    pub fn mrr(table: TableId, lookup: IndexLookup, mrr_is_on: bool) -> AccessPath {
        let (lookup, batch) = (Box::new(lookup), Default::default());
        AccessPath::new(
            AccessPathKind::Mrr {
                table,
                lookup,
                batch,
                mrr_is_on,
            },
            -1.0,
        )
    }

    /// `NewZeroRowsAggregatedAccessPath`
    pub fn zero_rows_aggregated(cause: &'static str) -> AccessPath {
        AccessPath::without_cost(AccessPathKind::ZeroRowsAggregated { cause }, 1.0)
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

    /// What a path that merges indexes consists of.
    pub(crate) fn range(&self) -> &IndexRangeScan {
        match &self.kind {
            AccessPathKind::IndexRangeScan(scan) => scan,
            _ => unreachable!("indexes are merged by their ranges"),
        }
    }

    /// `get_forced_by_hint`
    pub fn is_forced_by_hint(&self) -> bool {
        match &self.kind {
            AccessPathKind::IndexSkipScan(scan) => scan.forced_by_hint,
            AccessPathKind::IndexMerge(scan) => scan.forced_by_hint,
            AccessPathKind::RowIdIntersection(scan) => scan.forced_by_hint,
            AccessPathKind::RowIdUnion(scan) => scan.forced_by_hint,
            _ => false,
        }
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

    /// `NewFullTextSearchAccessPath`
    pub fn full_text_search(table: TableId, lookup: IndexLookup, ft_func: ItemId, use_order: bool) -> AccessPath {
        let kind = AccessPathKind::FullTextSearch {
            table,
            lookup: Box::new(lookup),
            ft_func,
            use_order,
        };
        AccessPath::new(kind, -1.0)
    }

    /// `NewConstTableAccessPath`
    pub fn const_table(table: TableId, lookup: Option<IndexLookup>) -> AccessPath {
        let lookup = lookup.map(Box::new);
        AccessPath::without_cost(AccessPathKind::ConstTable { table, lookup }, 1.0)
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
        let child = Box::new(self);
        AccessPath::new(AccessPathKind::Sort { child, filesort }, -1.0)
    }

    /// `NewMaterializeAccessPath`
    pub fn materialize(path: MaterializePath) -> AccessPath {
        AccessPath::new(AccessPathKind::Materialize(Box::new(path)), -1.0)
    }

    /// `NewStreamingAccessPath`, `CopyBasicProperties`
    pub fn stream(path: StreamPath) -> AccessPath {
        let properties = path.child.properties();
        AccessPath::with_properties_of(AccessPathKind::Stream(Box::new(path)), properties)
    }

    /// `child_mut` to look at
    pub fn child(&self) -> Option<&AccessPath> {
        match &self.kind {
            AccessPathKind::Filter { child, .. }
            | AccessPathKind::LimitOffset { child, .. }
            | AccessPathKind::Alternative { child, .. }
            | AccessPathKind::CacheInvalidator { child, .. }
            | AccessPathKind::Weedout { child, .. }
            | AccessPathKind::Sort { child, .. } => Some(child),
            AccessPathKind::Aggregate(a) => Some(&a.child),
            AccessPathKind::TemptableAggregate(a) => Some(&a.child),
            AccessPathKind::Stream(s) => Some(&s.child),
            AccessPathKind::Window(w) => Some(&w.child),
            AccessPathKind::Materialize(m) => m.operands.first().map(|o| &o.path),
            _ => None,
        }
    }

    /// The path that gives the rows of this one, if there is just one and it is not a table filled before.
    pub fn child_mut(&mut self) -> Option<&mut AccessPath> {
        match &mut self.kind {
            AccessPathKind::Filter { child, .. }
            | AccessPathKind::LimitOffset { child, .. }
            | AccessPathKind::Alternative { child, .. }
            | AccessPathKind::CacheInvalidator { child, .. }
            | AccessPathKind::Weedout { child, .. }
            | AccessPathKind::Sort { child, .. } => Some(child),
            AccessPathKind::Aggregate(a) => Some(&mut a.child),
            AccessPathKind::TemptableAggregate(a) => Some(&mut a.child),
            AccessPathKind::Stream(s) => Some(&mut s.child),
            AccessPathKind::Window(w) => Some(&mut w.child),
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
            ..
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
        let properties = (num_output_rows, cost, init_cost);
        *bottom = AccessPath::with_properties_of(AccessPathKind::Materialize(materialize), properties);
        table_path
    }

    /// `NewFakeSingleRowAccessPath`
    pub fn fake_single_row() -> AccessPath {
        AccessPath::without_cost(AccessPathKind::FakeSingleRow, 1.0)
    }

    /// `NewFilterAccessPath`, `CopyBasicProperties`
    pub fn filter(self, condition: ItemId) -> AccessPath {
        let properties = self.properties();
        let child = Box::new(self);
        AccessPath::with_properties_of(AccessPathKind::Filter { child, condition }, properties)
    }

    /// `NewFilterAccessPath` alone: nobody estimates the filter of a temporary table.
    pub fn uncosted_filter(self, condition: ItemId) -> AccessPath {
        let child = Box::new(self);
        AccessPath::new(AccessPathKind::Filter { child, condition }, -1.0)
    }

    /// `NewLimitOffsetAccessPath`, `EstimateLimitOffsetCost`
    pub fn limit_offset(self, limit: u64, offset: u64, count_all_rows: bool, reject_multiple_rows: bool) -> AccessPath {
        let mut path = AccessPath::new(
            AccessPathKind::LimitOffset {
                child: Box::new(self),
                limit,
                offset,
                count_all_rows,
                reject_multiple_rows,
            },
            -1.0,
        );
        path.estimate_limit_offset();
        path
    }

    /// `EstimateLimitOffsetCost`
    pub(crate) fn estimate_limit_offset(&mut self) {
        let AccessPathKind::LimitOffset {
            child, limit, offset, ..
        } = &self.kind
        else {
            unreachable!("the caller looked");
        };
        let (limit, offset) = (*limit as f64, *offset as f64);
        let (rows, cost, init_cost) = child.properties();
        let limited = if offset >= rows { 0.0 } else { rows.min(limit) - offset };
        self.num_output_rows = if rows >= 0.0 { limited } else { -1.0 };
        (self.cost, self.init_cost) = if init_cost < 0.0 {
            (cost, -1.0)
        } else if rows < 1e-6 {
            (init_cost, init_cost)
        } else {
            let part = |n: f64| init_cost + (n / rows).min(1.0) * (cost - init_cost);
            (part(limit), part(offset))
        };
    }

    /// `CreateIteratorFromAccessPath`; `block` is the query whose JOIN it belongs to.
    pub fn create_iterator(&self, lex: &Lex, tables: &OpenTables, block: QueryBlockId) -> Box<dyn RowIterator> {
        let iterator = self.make_iterator(lex, tables, block);
        if !lex.is_explain_analyze {
            return iterator;
        }
        let profile = self.profile.get_or_init(Default::default).clone();
        Box::new(TimingIterator { iterator, profile })
    }

    fn make_iterator(&self, lex: &Lex, tables: &OpenTables, block: QueryBlockId) -> Box<dyn RowIterator> {
        let make = |child: &AccessPath| child.create_iterator(lex, tables, block);
        match &self.kind {
            AccessPathKind::ZeroRows { pruned_tables, .. } => Box::new(ZeroRowsIterator {
                pruned_tables: pruned_tables.clone(),
            }),
            AccessPathKind::ZeroRowsAggregated { .. } => Box::new(ZeroRowsAggregatedIterator {
                tables: lex[block].leaf_tables.clone(),
                fields: lex[block].fields.clone(),
                functions: (lex[block].windows.iter())
                    .flat_map(|&w| lex.windows[w as usize].functions.clone())
                    .collect(),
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
            AccessPathKind::IndexRangeScan(scan) if scan.need_rows_in_rowid_order => {
                Box::new(RowIdScanIterator::new((**scan).clone()))
            }
            AccessPathKind::IndexRangeScan(scan) => {
                let is_covering = lex[scan.table].covering_keys >> scan.index & 1 != 0;
                Box::new(IndexRangeScanIterator::new((**scan).clone(), is_covering))
            }
            AccessPathKind::IndexSkipScan(scan) => Box::new(IndexSkipScanIterator::new((**scan).clone())),
            AccessPathKind::GroupIndexSkipScan(scan) => Box::new(GroupIndexSkipScanIterator::new((**scan).clone())),
            AccessPathKind::IndexMerge(merge) => {
                let open = &tables[merge.table];
                let is_clustered = open.file.primary_key_is_clustered();
                let primary_key = is_clustered.then_some(open.share.primary_key);
                let (mut children, mut primary) = (Vec::new(), None);
                for child in &merge.children {
                    let scan = child.range();
                    match Some(scan.index) == primary_key {
                        true => primary = Some((make(child), scan.clone())),
                        false => children.push(make(child)),
                    }
                }
                Box::new(IndexMergeIterator::new(merge.table, children, primary))
            }
            AccessPathKind::DynamicIndexRangeScan { table, block, tab } => {
                Box::new(DynamicRangeIterator::new(*table, *block, *tab))
            }
            AccessPathKind::RowIdIntersection(merge) => Box::new(RowIdIntersectionIterator::new(
                merge.table,
                merge.children.iter().map(make).collect(),
                merge.cpk_child.as_ref().map(|child| child.range().clone()),
                merge.retrieve_full_rows,
            )),
            AccessPathKind::RowIdUnion(merge) => {
                let children = merge.children.iter().map(make).collect();
                Box::new(RowIdUnionIterator::new(merge.table, children))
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
                    pushed: PushedCondition::new(lookup.index_condition),
                };
                if *join_type == JoinType::EqRef {
                    return Box::new(EqRefIterator {
                        inner,
                        first: true,
                        null_flags: Vec::new(),
                    });
                }
                Box::new(inner)
            }
            AccessPathKind::Alternative {
                child,
                table_scan,
                table,
                guards,
            } => Box::new(AlternativeIterator {
                table: *table,
                guards: guards.clone(),
                source: child.create_iterator(lex, tables, block),
                table_scan: table_scan.create_iterator(lex, tables, block),
                scans: false,
                last_scanned: None,
            }),
            AccessPathKind::RemoveDuplicatesOnIndex {
                child,
                inner,
                table,
                key,
                key_length,
            } => Box::new(RemoveDuplicatesOnIndexIterator {
                source: child.create_iterator(lex, tables, block),
                inner: inner.as_ref().map(|i| i.create_iterator(lex, tables, block)),
                table: *table,
                key: *key,
                last: vec![0; *key_length as usize],
                has_last: false,
            }),
            AccessPathKind::FullTextSearch {
                table,
                lookup,
                ft_func,
                use_order,
            } => Box::new(FullTextSearchIterator {
                table: *table,
                key: lookup.key.expect("it has an index"),
                ft_func: *ft_func,
                use_order: *use_order,
            }),
            AccessPathKind::ConstTable {
                table,
                lookup: Some(lookup),
            } => AccessPath::index_lookup(*table, (**lookup).clone(), JoinType::EqRef, false, false)
                .create_iterator(lex, tables, block),
            AccessPathKind::ConstTable { table, .. } => Box::new(ConstIterator {
                table: *table,
                first: true,
            }),
            AccessPathKind::UnqualifiedCount { .. } => Box::new(UnqualifiedCountIterator {
                tables: lex[block].leaf_tables.clone(),
                fields: lex[block].fields.clone(),
                has_row: false,
            }),
            AccessPathKind::NestedLoopJoin { outer, inner, kind } => {
                Box::new(NestedLoopIterator::new(make(outer), make(inner), *kind))
            }
            AccessPathKind::BkaJoin(b) => {
                let mut buffered = Vec::new();
                b.outer.buffered_tables(&mut buffered);
                let mut batch = b.batch.borrow_mut();
                batch.outer_tables = b.outer.collect_tables(lex, tables).except_buffered(&buffered);
                batch.kind = Some(b.kind);
                drop(batch);
                Box::new(BkaIterator::new(
                    make(&b.outer),
                    make(&b.inner),
                    b,
                    self.single_row_lookups(),
                ))
            }
            AccessPathKind::Mrr {
                table,
                lookup,
                batch,
                mrr_is_on,
            } => Box::new(MultiRangeRowIterator::new(
                *table,
                (**lookup).clone(),
                batch.clone(),
                *mrr_is_on,
            )),
            AccessPathKind::HashJoin {
                outer,
                inner,
                kind,
                equalities,
                extra_conditions,
            } => Box::new(HashJoinIterator::new(
                make(inner),
                make(outer),
                {
                    let mut buffered = Vec::new();
                    inner.buffered_tables(&mut buffered);
                    inner.collect_tables(lex, tables).except_buffered(&buffered)
                },
                *kind,
                equalities.clone(),
                extra_conditions.clone(),
                self.single_row_lookups(),
            )),
            AccessPathKind::Sort { child, filesort } => Box::new(SortingIterator::new(
                make(child),
                filesort.clone(),
                child.num_output_rows,
                self.single_row_lookups(),
            )),
            AccessPathKind::Weedout {
                child,
                tables: told_apart,
            } => {
                let mut from_buffer = Vec::new();
                child.buffered_tables(&mut from_buffer);
                let tables = told_apart.iter().map(|&t| (t, !from_buffer.contains(&t)));
                Box::new(WeedoutIterator {
                    source: make(child),
                    tables: tables.collect(),
                    seen: Default::default(),
                })
            }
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
                    a.rollup.clone(),
                    self.single_row_lookups(),
                ))
            }
            AccessPathKind::Window(w) => {
                let join = lex[w.block].join.as_ref().expect("the query was optimized");
                let table = self.collect_tables(lex, tables);
                let source = make(&w.child);
                Box::new(WindowIterator::new(source, w, lex, table, join.slices.clone()))
            }
            AccessPathKind::TemptableAggregate(a) => {
                let join = lex[block].join.as_ref().expect("the query was optimized");
                Box::new(TemptableAggregateIterator {
                    source: make(&a.child),
                    table: a.table,
                    table_iterator: make(&a.table_path),
                    param: a.param.clone(),
                    columns_to_copy: 0,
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
                iterator.rematerialize = m.rematerialize || m.reset_with_join;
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
            | AccessPathKind::Mrr { table, .. }
            | AccessPathKind::FullTextSearch { table, .. }
            | AccessPathKind::UnqualifiedCount { table }
            | AccessPathKind::DynamicIndexRangeScan { table, .. }
            | AccessPathKind::ConstTable { table, .. } => out.push(*table),
            AccessPathKind::RemoveDuplicatesOnIndex { child, inner, .. } => {
                child.used_tables(out);
                inner.iter().for_each(|i| i.used_tables(out));
            }
            AccessPathKind::NestedLoopJoin { outer, inner, .. } | AccessPathKind::HashJoin { outer, inner, .. } => {
                outer.used_tables(out);
                inner.used_tables(out);
            }
            AccessPathKind::BkaJoin(b) => {
                b.outer.used_tables(out);
                b.inner.used_tables(out);
            }
            AccessPathKind::IndexRangeScan(scan) => out.push(scan.table),
            AccessPathKind::IndexSkipScan(scan) => out.push(scan.table),
            AccessPathKind::GroupIndexSkipScan(scan) => out.push(scan.table),
            AccessPathKind::IndexMerge(merge) => out.push(merge.table),
            AccessPathKind::RowIdIntersection(merge) => out.push(merge.table),
            AccessPathKind::RowIdUnion(merge) => out.push(merge.table),
            AccessPathKind::ZeroRows { pruned_tables, .. } => out.extend(pruned_tables),
            AccessPathKind::FakeSingleRow
            | AccessPathKind::TableValueConstructor { .. }
            | AccessPathKind::ZeroRowsAggregated { .. } => {}
            AccessPathKind::Filter { child, .. }
            | AccessPathKind::LimitOffset { child, .. }
            | AccessPathKind::Alternative { child, .. }
            | AccessPathKind::CacheInvalidator { child, .. }
            | AccessPathKind::Weedout { child, .. }
            | AccessPathKind::Sort { child, .. } => child.used_tables(out),
            AccessPathKind::Aggregate(a) => a.child.used_tables(out),
            AccessPathKind::TemptableAggregate(a) => out.push(a.table),
            AccessPathKind::Materialize(m) => m.table_path.used_tables(out),
            AccessPathKind::Stream(s) => out.push(s.table),
            AccessPathKind::Window(w) => match w.table {
                Some(table) => out.push(table),
                None => w.child.used_tables(out),
            },
            AccessPathKind::MaterializedTableFunction(f) => out.push(f.table),
            AccessPathKind::FollowTail { table, .. } => out.push(*table),
            AccessPathKind::Append { children } => children.iter().for_each(|(c, _)| c.used_tables(out)),
        }
    }

    /// `WalkAccessPaths` down to what is materialized: `see` tells whether to go on below a path.
    fn walk<'a>(&'a self, see: &mut impl FnMut(&'a AccessPath) -> bool) {
        if !see(self) {
            return;
        }
        match &self.kind {
            AccessPathKind::Filter { child, .. }
            | AccessPathKind::LimitOffset { child, .. }
            | AccessPathKind::CacheInvalidator { child, .. }
            | AccessPathKind::Weedout { child, .. }
            | AccessPathKind::Sort { child, .. } => child.walk(see),
            AccessPathKind::Alternative { child, table_scan, .. } => {
                child.walk(see);
                table_scan.walk(see);
            }
            AccessPathKind::RemoveDuplicatesOnIndex { child, inner, .. } => {
                child.walk(see);
                inner.iter().for_each(|i| i.walk(see));
            }
            AccessPathKind::NestedLoopJoin { outer, inner, .. } | AccessPathKind::HashJoin { outer, inner, .. } => {
                outer.walk(see);
                inner.walk(see);
            }
            AccessPathKind::BkaJoin(b) => {
                b.outer.walk(see);
                b.inner.walk(see);
            }
            AccessPathKind::Aggregate(a) => a.child.walk(see),
            _ => {}
        }
    }

    /// `CollectSingleRowIndexLookups`
    fn single_row_lookups(&self) -> SingleRowLookups {
        let mut found = Vec::new();
        self.walk(&mut |path| {
            if let AccessPathKind::IndexLookup {
                table,
                lookup,
                join_type: JoinType::EqRef,
                ..
            } = &path.kind
                && !lookup.disable_cache
            {
                found.push((*table, lookup.key_err.clone()));
            }
            true
        });
        SingleRowLookups(found)
    }

    /// `GetPrunedTables`: the tables that are not read, since there is no row.
    pub(crate) fn pruned_tables(&self, out: &mut Vec<TableId>) {
        self.walk(&mut |path| {
            if let AccessPathKind::ZeroRows { pruned_tables, .. } = &path.kind {
                out.extend(pruned_tables);
            }
            true
        });
    }

    /// What the table read by many ranges below this path (`FindSingleAccessPathOfType`) shares with the join.
    pub(crate) fn mrr_batch(&self) -> Option<Rc<RefCell<BkaBatch>>> {
        let mut found = None;
        self.walk(&mut |path| {
            if let AccessPathKind::Mrr { batch, .. } = &path.kind {
                found = Some(batch.clone());
            }
            !matches!(path.kind, AccessPathKind::BkaJoin(_))
        });
        found
    }

    /// `ContainsAnyMRRPaths`
    pub(crate) fn contains_mrr(&self) -> bool {
        let mut found = false;
        self.walk(&mut |path| {
            found |= matches!(path.kind, AccessPathKind::Mrr { .. });
            true
        });
        found
    }

    /// The tables whose rows come out of a join buffer, with their positions.
    fn buffered_tables(&self, out: &mut Vec<TableId>) {
        match &self.kind {
            AccessPathKind::BkaJoin(b) => b.outer.used_tables(out),
            AccessPathKind::HashJoin { outer, inner, .. } => {
                inner.used_tables(out);
                outer.buffered_tables(out);
            }
            AccessPathKind::NestedLoopJoin { outer, inner, .. } => {
                outer.buffered_tables(out);
                inner.buffered_tables(out);
            }
            AccessPathKind::Filter { child, .. }
            | AccessPathKind::LimitOffset { child, .. }
            | AccessPathKind::Alternative { child, .. }
            | AccessPathKind::CacheInvalidator { child, .. }
            | AccessPathKind::Weedout { child, .. } => child.buffered_tables(out),
            AccessPathKind::Sort { child, .. } => child.used_tables(out),
            _ => {}
        }
    }

    pub(crate) fn collect_tables(&self, lex: &Lex, tables: &OpenTables) -> TableCollection {
        let mut used = Vec::new();
        self.used_tables(&mut used);
        let first = lex.unit.map(|unit| lex[unit].query_blocks[0]);
        let row_ids = lex.needs_row_ids && used.iter().all(|&t| lex[t].query_block == first);
        // `tables_to_get_rowid_for`: what a weedout tells rows apart by.
        let mut wanted = if row_ids { !0 } else { 0 };
        for &t in &used {
            let join = lex[t].query_block.and_then(|b| lex[b].join.as_ref());
            if let Some(join) = join.filter(|j| !j.weedouts.is_empty()) {
                let tabs = join.weedouts.iter().flat_map(|w| &w.tabs);
                let tables = tabs.map(|&i| join.tabs[join.best_ref[i]].table());
                wanted |= tables.fold(0, |all, t| all | lex[t].map);
            }
        }
        let used: Vec<_> = used.into_iter().map(|t| (t, lex[t].map, false)).collect();
        TableCollection::new(tables, &used, wanted != 0, wanted)
    }
}
