// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_subselect.h, sql/item_subselect.cc.

use crate::{BoolTest, CachedValue, ItemId, QueryExpressionId, SlotId, TableMap};
use std::cell::{Cell, RefCell};

/// `Item_subselect` and its subclasses. The query itself belongs to the crate above.
pub struct ItemSubselect {
    pub query: QueryExpressionId,
    pub kind: SubselectKind,
    /// `value_transform`: what the predicate says about the value it finds.
    pub value_transform: BoolTest,
    /// IS TRUE need not be written.
    pub implicit_is_op: bool,
    /// A comparison with its one column may take its place.
    pub is_one_value: bool,
    pub strategy: SubqueryStrategy,
    /// `m_subquery_used_tables`, without those of the left operand.
    pub query_tables: TableMap,
    /// The columns of the left operand (`Item_in_optimizer::cache`).
    pub left_caches: Vec<SlotId>,
    /// `m_pushed_cond_guards`: off for a column of the left operand that is NULL.
    pub guards: Vec<Cell<bool>>,
    pub dependent_before: bool,
    pub added_to_where: bool,
    /// Whether `NULL IN (...)` is unknown, once that is known.
    pub result_for_null: Cell<Option<bool>>,
    /// `Item_maxmin_subselect`
    pub max_min: Option<MaxMin>,
    pub has_rows: Cell<bool>,
    pub columns: u32,
    pub row: RefCell<Vec<CachedValue>>,
    /// It need not be executed again.
    pub assigned: Cell<bool>,
    /// `was_null`: a NULL stood among the rows compared.
    pub was_null: Cell<bool>,
    /// The columns of a query that gives a row.
    pub columns_of_row: Vec<ItemId>,
}

impl ItemSubselect {
    pub fn new(query: QueryExpressionId, kind: SubselectKind) -> ItemSubselect {
        ItemSubselect {
            query,
            kind,
            value_transform: BoolTest::Identity,
            implicit_is_op: false,
            is_one_value: false,
            strategy: SubqueryStrategy::Unspecified,
            query_tables: 0,
            left_caches: Vec::new(),
            guards: Vec::new(),
            dependent_before: false,
            added_to_where: false,
            result_for_null: Cell::new(None),
            max_min: None,
            has_rows: Cell::new(false),
            columns: 0,
            row: RefCell::default(),
            assigned: Cell::new(false),
            was_null: Cell::new(false),
            columns_of_row: Vec::new(),
        }
    }

    pub fn ignore_unknown(&self) -> bool {
        !matches!(self.value_transform, BoolTest::Identity | BoolTest::Negated)
    }

    /// Unknown has to be told from false while the value is found.
    pub fn process_nulls(&self) -> bool {
        match self.kind {
            SubselectKind::AllAny { all, .. } => !self.ignore_unknown() || all,
            _ => self.value_transform != BoolTest::IsTrue,
        }
    }

    /// `return_value`: what the predicate says when the comparison gives `v`.
    pub fn return_value(&self, v: Option<bool>) -> Option<bool> {
        use BoolTest::*;
        match (v, self.value_transform) {
            // The `<not>` or `<nop>` around it has to see that it is unknown.
            (None, _) if matches!(self.kind, SubselectKind::AllAny { .. }) => None,
            (None, Identity | Negated) => None,
            (None, IsTrue | IsFalse) => Some(false),
            (None, NotTrue | NotFalse) => Some(true),
            (Some(v), Identity | IsTrue | NotFalse) => Some(v),
            (Some(v), Negated | NotTrue | IsFalse) => Some(!v),
        }
    }

    /// `truth_transformer` of EXISTS and IN
    pub(crate) fn transform(&mut self, test: BoolTest) {
        self.value_transform = self.value_transform.then(test);
    }

    pub fn apply_is_true(&mut self) {
        if matches!(self.kind, SubselectKind::AllAny { .. }) {
            self.implicit_is_op = true;
            self.value_transform = match self.value_transform {
                BoolTest::Identity => BoolTest::IsTrue,
                BoolTest::Negated => BoolTest::IsFalse,
                other => other,
            };
            return;
        }
        let had_is = self.ignore_unknown();
        self.transform(BoolTest::IsTrue);
        self.implicit_is_op |= !had_is && self.value_transform == BoolTest::IsTrue;
    }
}

/// `Subquery_strategy`: how the value of a subquery is found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SubqueryStrategy {
    #[default]
    Unspecified,
    Semijoin,
    /// `CANDIDATE_FOR_IN2EXISTS_OR_MAT`
    In2ExistsOrMat,
    Exists,
    Materialization,
}

#[derive(Clone, Copy, Debug)]
pub struct MaxMin {
    pub is_max: bool,
    pub ignore_nulls: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubselectKind {
    /// `Item_singlerow_subselect`
    SingleRow,
    /// `Item_exists_subselect`
    Exists,
    /// `Item_in_subselect`
    In { left: ItemId },
    /// `Item_allany_subselect`: `op` is a comparison.
    AllAny {
        left: ItemId,
        op: crate::Functype,
        all: bool,
    },
}
