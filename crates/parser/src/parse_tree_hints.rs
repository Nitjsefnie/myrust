// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/parse_tree_hints.h and `opt_hints_enum` of sql/opt_hints.h.

//! The tree of the optimizer hints after a keyword: `SELECT /*+ ... */`.

use crate::lex_string::LexString;

/// `opt_hints_enum`
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OptHints {
    Bka,
    Bnl,
    Icp,
    Mrr,
    NoRange,
    MaxExecTime,
    QbName,
    Semijoin,
    Subquery,
    DerivedMerge,
    JoinPrefix,
    JoinSuffix,
    JoinOrder,
    JoinFixedOrder,
    IndexMerge,
    ResourceGroup,
    SkipScan,
    HashJoin,
    Index,
    JoinIndex,
    GroupIndex,
    OrderIndex,
    DerivedConditionPushdown,
    Max,
}

// The arguments of SEMIJOIN: bits of `optimizer_switch`.
pub const OPTIMIZER_SWITCH_MATERIALIZATION: u32 = 1 << 10;
pub const OPTIMIZER_SWITCH_LOOSE_SCAN: u32 = 1 << 12;
pub const OPTIMIZER_SWITCH_FIRSTMATCH: u32 = 1 << 13;
pub const OPTIMIZER_SWITCH_DUPSWEEDOUT: u32 = 1 << 14;

// The arguments of SUBQUERY: values of `Subquery_strategy`.
pub const SUBQ_EXISTS: u32 = 6;
pub const SUBQ_MATERIALIZATION: u32 = 7;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HintParamTable {
    pub table: LexString,
    pub opt_query_block: Option<LexString>,
}

/// The value in SET_VAR: MySQL makes an `Item_int`, `Item_float` or `Item_string` of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HintValue {
    Int(u64),
    Float(LexString),
    String(LexString),
}

/// `PT_hint` and the classes made from it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PtHint {
    QbLevel {
        qb_name: Option<LexString>,
        switch_on: bool,
        hint_type: OptHints,
        args: u32,
        table_list: Vec<HintParamTable>,
    },
    TableLevel {
        qb_name: Option<LexString>,
        table_list: Vec<HintParamTable>,
        switch_on: bool,
        hint_type: OptHints,
    },
    KeyLevel {
        table_name: HintParamTable,
        key_list: Vec<LexString>,
        switch_on: bool,
        hint_type: OptHints,
    },
    QbName {
        qb_name: LexString,
    },
    MaxExecutionTime {
        milliseconds: u64,
    },
    /// `None`: a value that is no number; a warning says so.
    SysVar {
        sys_var_name: LexString,
        sys_var_value: Option<HintValue>,
    },
    ResourceGroup {
        resource_group_name: LexString,
    },
}

impl PtHint {
    pub(crate) fn qb_level(
        qb_name: Option<LexString>,
        switch_on: bool,
        hint_type: OptHints,
        args: u32,
        table_list: Vec<HintParamTable>,
    ) -> Option<PtHint> {
        Some(PtHint::QbLevel {
            qb_name,
            switch_on,
            hint_type,
            args,
            table_list,
        })
    }

    pub(crate) fn table_level(
        qb_name: Option<LexString>,
        table_list: Vec<HintParamTable>,
        switch_on: bool,
        hint_type: OptHints,
    ) -> Option<PtHint> {
        Some(PtHint::TableLevel {
            qb_name,
            table_list,
            switch_on,
            hint_type,
        })
    }

    pub(crate) fn key_level(
        table_name: HintParamTable,
        key_list: Vec<LexString>,
        switch_on: bool,
        hint_type: OptHints,
    ) -> Option<PtHint> {
        Some(PtHint::KeyLevel {
            table_name,
            key_list,
            switch_on,
            hint_type,
        })
    }
}

/// `PT_hint_list`
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PtHintList {
    pub hints: Vec<PtHint>,
}

/// `parse_int` of `sql_hints.yy`: all of the text must be a number of 64 bits.
pub(crate) fn parse_int(digits: &[u8]) -> Option<u64> {
    std::str::from_utf8(digits).ok()?.parse().ok()
}

/// A number with a K, M or G behind it.
pub(crate) fn parse_scaled_int(text: &[u8]) -> Option<u64> {
    let (scale, digits) = text.split_last()?;
    let n = parse_int(digits)?;
    let multiplier = match scale {
        b'K' => 1u64 << 10,
        b'M' => 1 << 20,
        _ => 1 << 30,
    };
    // MySQL compares as signed numbers: what is negative then wraps.
    (n as i64 as i128 * (multiplier as i128) < 1 << 63).then(|| n.wrapping_mul(multiplier))
}
