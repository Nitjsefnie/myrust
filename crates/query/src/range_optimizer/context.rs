// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/range_optimizer/range_optimizer.cc (what test_quick_select is given).

//! What the range optimizer works on: a query that is being optimized, or one that runs and looks for a range anew for each row.

use crate::sql_optimizer::{Conditions, Join, Optimizer};
use crate::{Lex, QuickStats, Resolver};
use item::{EvalContext, ItemId, Items, OpenTables, QueryBlockId, TableId};
use session::{Reported, Thd};

/// The statement around the table.
pub(crate) enum RangeContext<'x, 'a> {
    /// Subqueries in the condition are optimized when their value is asked for.
    Optimizing(&'x mut Resolver<'a>),
    Running {
        cx: &'x mut EvalContext<'a>,
        lex: &'x Lex,
    },
}

impl RangeContext<'_, '_> {
    pub fn lex(&self) -> &Lex {
        match self {
            RangeContext::Optimizing(r) => r.lex,
            RangeContext::Running { lex, .. } => lex,
        }
    }
    pub fn items(&self) -> &Items {
        match self {
            RangeContext::Optimizing(r) => r.items,
            RangeContext::Running { cx, .. } => cx.items,
        }
    }
    pub fn thd(&self) -> &Thd {
        match self {
            RangeContext::Optimizing(r) => r.thd,
            RangeContext::Running { cx, .. } => cx.thd,
        }
    }
    pub fn tables(&self) -> &OpenTables {
        match self {
            RangeContext::Optimizing(r) => r.tables,
            RangeContext::Running { cx, .. } => cx.tables,
        }
    }
    pub fn thd_and_tables(&mut self) -> (&mut Thd, &mut OpenTables) {
        match self {
            RangeContext::Optimizing(r) => (r.thd, r.tables),
            RangeContext::Running { cx, .. } => (cx.thd, cx.tables),
        }
    }
    /// Whether a value may be asked for now, whose tables are all known: while the plan is made it may be too early (`may_evaluate_const`).
    pub fn may_evaluate(&self, value: ItemId, block: QueryBlockId) -> bool {
        match self {
            RangeContext::Optimizing(r) => {
                r.items[value].base.const_for_execution() && r.evaluate_during_optimization(value, block)
            }
            RangeContext::Running { .. } => true,
        }
    }
    pub fn warn_index_not_applicable(&mut self, field: (TableId, u16), keys: u64) {
        let (lex, thd, tables) = match self {
            RangeContext::Optimizing(r) => (&*r.lex, &mut *r.thd, &*r.tables),
            RangeContext::Running { cx, lex } => (*lex, &mut *cx.thd, &*cx.tables),
        };
        lex.warn_index_not_applicable((thd, tables), "range", field, keys);
    }
    pub fn eval_item<T>(&mut self, item: ItemId, f: impl FnOnce(&mut EvalContext) -> T) -> Result<T, Reported> {
        match self {
            RangeContext::Optimizing(r) => r.eval_item(item, f),
            RangeContext::Running { cx, .. } => Ok(f(cx)),
        }
    }
}

/// `test_quick_select` and what it calls, for one table of a query block.
pub(crate) struct RangeOptimizer<'x, 'a> {
    pub r: RangeContext<'x, 'a>,
    pub j: &'x Join,
    pub block: QueryBlockId,
    pub quick: QuickStats,
    /// The keys for whose ranges the rows of other tables are needed.
    pub needed_reg: u64,
}

impl Conditions for RangeOptimizer<'_, '_> {
    fn items(&self) -> &Items {
        self.r.items()
    }
    fn block(&self) -> QueryBlockId {
        self.block
    }
}

impl<'a> Optimizer<'_, 'a> {
    /// Runs the range optimizer. A table of the plan learns what was found out about its keys.
    pub(crate) fn with_ranges<T>(
        &mut self,
        tab: Option<usize>,
        run: impl FnOnce(&mut RangeOptimizer<'_, 'a>) -> T,
    ) -> T {
        let quick = tab.map(|tab| std::mem::take(&mut self.j.tabs[tab].quick));
        let mut ranges = RangeOptimizer {
            needed_reg: 0,
            r: RangeContext::Optimizing(self.r),
            j: &self.j,
            block: self.block,
            quick: quick.unwrap_or_default(),
        };
        let result = run(&mut ranges);
        let (quick, needed_reg) = (ranges.quick, ranges.needed_reg);
        if let Some(tab) = tab {
            let t = &mut self.j.tabs[tab];
            (t.quick, t.needed_reg) = (quick, needed_reg);
        }
        result
    }
}
