// Copyright (c) 2020, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/join_optimizer/access_path.cc (CollectStatusVariables).

//! `Select_scan` and its like: how the tables of each query are read.

use crate::{AccessPath, AccessPathKind, Lex};
use item::{QueryBlockId, TableId};
use session::{SERVER_QUERY_NO_GOOD_INDEX_USED, SERVER_QUERY_NO_INDEX_USED, Thd};

struct Collector<'a> {
    lex: &'a Lex,
    thd: &'a mut Thd,
    /// The query blocks that have read a table: the first one of each is counted elsewhere than the others.
    seen: Vec<QueryBlockId>,
}

/// `CollectStatusVariables`: counts the plan `path` of `block`, before it runs for the first time.
pub(crate) fn collect_status_variables(lex: &Lex, thd: &mut Thd, path: &AccessPath, block: QueryBlockId) {
    let seen = Vec::new();
    Collector { lex, thd, seen }.walk(path, block);
}

impl Collector<'_> {
    /// `WalkAccessPaths` of the entire tree, in its order: that says which table is the first.
    fn walk(&mut self, path: &AccessPath, block: QueryBlockId) {
        use AccessPathKind::*;
        match &path.kind {
            TableScan { table } => self.scan(*table, block, true),
            IndexScan { table, .. } => self.scan(*table, block, false),
            IndexRangeScan(p) => self.range(p.table, block),
            IndexSkipScan(p) => self.range(p.table, block),
            GroupIndexSkipScan(p) => self.range(p.table, block),
            IndexMerge(p) => self.range(p.table, block),
            RowIdIntersection(p) => self.range(p.table, block),
            RowIdUnion(p) => self.range(p.table, block),
            DynamicIndexRangeScan { table, .. } => {
                if self.is_first(*table, block).is_some() {
                    self.thd.server_status |= SERVER_QUERY_NO_INDEX_USED | SERVER_QUERY_NO_GOOD_INDEX_USED;
                    self.thd.shared.status.select_range_check_count.add(1);
                }
            }
            IndexLookup { table, .. } | Mrr { table, .. } | ConstTable { table } | FollowTail { table, .. } => {
                self.is_first(*table, block);
            }
            ZeroRows { .. }
            | ZeroRowsAggregated { .. }
            | TableValueConstructor { .. }
            | FakeSingleRow
            | UnqualifiedCount { .. }
            | MaterializedTableFunction(_) => (),
            Filter { child, .. }
            | LimitOffset { child, .. }
            | CacheInvalidator { child, .. }
            | Weedout { child, .. }
            | Alternative { child, .. }
            | Sort { child, .. } => self.walk(child, block),
            Aggregate(p) => self.walk(&p.child, block),
            Window(p) => self.walk(&p.child, block),
            TemptableAggregate(p) => {
                self.walk(&p.child, block);
                self.walk(&p.table_path, block);
            }
            Stream(p) => self.walk(&p.child, p.block),
            Materialize(p) => {
                self.walk(&p.table_path, block);
                p.operands.iter().for_each(|o| self.walk(&o.path, o.block));
            }
            Append { children } => children.iter().for_each(|(child, block)| self.walk(child, *block)),
            RemoveDuplicatesOnIndex { child, inner, .. } => {
                self.walk(child, block);
                inner.iter().for_each(|inner| self.walk(inner, block));
            }
            NestedLoopJoin { outer, inner, .. } => {
                self.walk(outer, block);
                self.walk(inner, block);
            }
            BkaJoin(p) => {
                self.walk(&p.outer, block);
                self.walk(&p.inner, block);
            }
            HashJoin { outer, inner, .. } => {
                self.walk(inner, block);
                self.walk(outer, block);
            }
        }
    }

    /// Whether no other table of the block was met before. `None`: the table is none of FROM, and not counted.
    fn is_first(&mut self, table: TableId, block: QueryBlockId) -> Option<bool> {
        let t = &self.lex[table];
        if self.lex[block].join.is_none() || t.is_between_steps() {
            return None;
        }
        let is_first = !self.seen.contains(&block);
        if is_first {
            self.seen.push(block);
        }
        Some(is_first)
    }

    fn scan(&mut self, table: TableId, block: QueryBlockId, no_index: bool) {
        let Some(is_first) = self.is_first(table, block) else {
            return;
        };
        if no_index {
            self.thd.server_status |= SERVER_QUERY_NO_INDEX_USED;
        }
        let status = &self.thd.shared.status;
        match is_first {
            true => status.select_scan_count.add(1),
            false => status.select_full_join_count.add(1),
        }
    }

    fn range(&mut self, table: TableId, block: QueryBlockId) {
        let Some(is_first) = self.is_first(table, block) else {
            return;
        };
        let status = &self.thd.shared.status;
        match is_first {
            true => status.select_range_count.add(1),
            false => status.select_full_range_join_count.add(1),
        }
    }
}
