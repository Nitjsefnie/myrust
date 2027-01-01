// Copyright (c) 2019, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/iterators/hash_join_iterator.h, sql/iterators/hash_join_iterator.cc, sql/iterators/hash_join_buffer.cc.

//! A join through a table of hash values in memory.
//! shortcut: the build side stays in memory however large it is; MySQL writes it to files beyond `join_buffer_size`, which also gives
//! rows in another order. Port hash_join_chunk.cc for that.

use super::{JoinKind, RowIterator, SingleRowLookups};
use crate::pack_rows::TableCollection;
use item::item_cmpfunc::ItemFuncComparison;
use item::{EvalContext, ItemId, ItemKind};
use session::Reported;
use std::collections::HashMap;

/// `HashJoinCondition`: an equality, and whether its left operand is of the build side.
#[derive(Clone, Copy, Debug)]
pub struct HashJoinCondition {
    pub condition: ItemId,
    pub left_is_build: bool,
    /// `store_full_sort_key()`: otherwise a hash of a long text stands for it, and the condition is tested again.
    pub store_full_sort_key: bool,
}

/// `HashJoinIterator`
pub struct HashJoinIterator {
    build: Box<dyn RowIterator>,
    probe: Box<dyn RowIterator>,
    build_tables: TableCollection,
    kind: JoinKind,
    conditions: Vec<HashJoinCondition>,
    /// What has to hold beside the equalities (`m_extra_condition`).
    extra_conditions: Vec<ItemId>,
    single_row_lookups: SingleRowLookups,
    /// `HashJoinRowBuffer`: the rows, and for each the one before it with the same key.
    rows: Vec<(Vec<u8>, usize)>,
    last_of_key: HashMap<Vec<u8>, usize>,
    /// The next row that matches the probe row; `NONE`: there is no more.
    next: usize,
    has_probe_row: bool,
    matched: bool,
    key: Vec<u8>,
}

const NONE: usize = usize::MAX;

impl HashJoinIterator {
    pub fn new(
        build: Box<dyn RowIterator>,
        probe: Box<dyn RowIterator>,
        build_tables: TableCollection,
        kind: JoinKind,
        conditions: Vec<HashJoinCondition>,
        extra_conditions: Vec<ItemId>,
        single_row_lookups: SingleRowLookups,
    ) -> HashJoinIterator {
        HashJoinIterator {
            build,
            probe,
            build_tables,
            kind,
            conditions,
            extra_conditions,
            single_row_lookups,
            rows: Vec::new(),
            last_of_key: HashMap::new(),
            next: NONE,
            has_probe_row: false,
            matched: false,
            key: Vec::new(),
        }
    }

    /// `ConstructJoinKey`: `false` where a value is NULL, which nothing is equal to.
    fn construct_key(&mut self, cx: &mut EvalContext, of_build: bool) -> Result<bool, Reported> {
        self.key.clear();
        let items = cx.items;
        for c in &self.conditions {
            let ItemKind::Func(f) = &items[c.condition].kind else {
                unreachable!("an equality is a function");
            };
            let comparison = f.imp.as_any().downcast_ref::<ItemFuncComparison>();
            let cmp = comparison.and_then(ItemFuncComparison::comparator).unwrap();
            let of_left = c.left_is_build == of_build;
            if cmp
                .append_join_key(cx, (f.args[0], f.args[1]), of_left, &mut self.key)?
                .is_none()
            {
                cx.thd.check_error()?;
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn build_hash_table(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        self.rows.clear();
        self.last_of_key.clear();
        self.build.set_null_row_flag(cx, false);
        self.build.init(cx)?;
        while self.build.read(cx)? {
            cx.thd.check_killed()?;
            if !self.construct_key(cx, true)? {
                continue;
            }
            // `reject_duplicate_keys`: one row is enough where only a match is asked for.
            let once = matches!(self.kind, JoinKind::Semi | JoinKind::Anti) && self.extra_conditions.is_empty();
            let before = self.last_of_key.get(&self.key).copied().unwrap_or(NONE);
            if once && self.conditions.is_empty() && before != NONE {
                continue;
            }
            let mut row = Vec::new();
            self.build_tables.request_row_id(cx.tables);
            self.build_tables.store(cx.tables, &mut row);
            self.rows.push((row, before));
            self.last_of_key.insert(self.key.clone(), self.rows.len() - 1);
        }
        Ok(())
    }

    fn holds(&self, cx: &mut EvalContext) -> Result<bool, Reported> {
        for &condition in &self.extra_conditions {
            let holds = cx.val_bool(condition)?.unwrap_or(false);
            cx.thd.check_error()?;
            if !holds {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl RowIterator for HashJoinIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        self.has_probe_row = false;
        self.next = NONE;
        self.single_row_lookups.invalidate();
        self.build_hash_table(cx)?;
        self.probe.init(cx)
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        if self.rows.is_empty() && matches!(self.kind, JoinKind::Inner | JoinKind::Semi) {
            return Ok(false);
        }
        loop {
            if !self.has_probe_row {
                if !self.probe.read(cx)? {
                    return Ok(false);
                }
                cx.thd.check_killed()?;
                self.has_probe_row = true;
                self.matched = false;
                let found = self.construct_key(cx, false)?;
                let last = self.last_of_key.get(&self.key).filter(|_| found);
                self.next = last.copied().unwrap_or(NONE);
            }
            while self.next != NONE {
                let (row, before) = &self.rows[self.next];
                self.next = *before;
                self.build_tables.load(cx.thd, cx.tables, row);
                if !self.holds(cx)? {
                    continue;
                }
                self.matched = true;
                match self.kind {
                    JoinKind::Inner | JoinKind::Outer => return Ok(true),
                    JoinKind::Semi => {
                        self.has_probe_row = false;
                        return Ok(true);
                    }
                    JoinKind::Anti => self.next = NONE,
                }
            }
            self.has_probe_row = false;
            if !self.matched && matches!(self.kind, JoinKind::Outer | JoinKind::Anti) {
                self.build.set_null_row_flag(cx, true);
                return Ok(true);
            }
        }
    }

    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        self.build.set_null_row_flag(cx, null_row);
        self.probe.set_null_row_flag(cx, null_row);
    }
    fn unlock_row(&mut self, _: &mut EvalContext) {}
}
