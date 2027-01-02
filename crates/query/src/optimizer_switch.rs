// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_const.h.

//! The bits of `@@optimizer_switch` that the optimizer asks for.

use session::Thd;

pub const OPTIMIZER_SWITCH_INDEX_MERGE: u64 = 1;
pub const OPTIMIZER_SWITCH_INDEX_MERGE_UNION: u64 = 1 << 1;
pub const OPTIMIZER_SWITCH_INDEX_MERGE_SORT_UNION: u64 = 1 << 2;
pub const OPTIMIZER_SWITCH_INDEX_MERGE_INTERSECT: u64 = 1 << 3;
pub const OPTIMIZER_SWITCH_INDEX_CONDITION_PUSHDOWN: u64 = 1 << 5;
pub const OPTIMIZER_SWITCH_MRR: u64 = 1 << 6;
pub const OPTIMIZER_SWITCH_MRR_COST_BASED: u64 = 1 << 7;
pub const OPTIMIZER_SWITCH_BKA: u64 = 1 << 9;
pub const OPTIMIZER_SWITCH_MATERIALIZATION: u64 = 1 << 10;
pub const OPTIMIZER_SWITCH_SEMIJOIN: u64 = 1 << 11;
pub const OPTIMIZER_SWITCH_LOOSE_SCAN: u64 = 1 << 12;
pub const OPTIMIZER_SWITCH_FIRSTMATCH: u64 = 1 << 13;
pub const OPTIMIZER_SWITCH_DUPSWEEDOUT: u64 = 1 << 14;
pub const OPTIMIZER_SWITCH_SUBQ_MAT_COST_BASED: u64 = 1 << 15;
pub const OPTIMIZER_SWITCH_BNL: u64 = 1 << 8;
pub const OPTIMIZER_SWITCH_DERIVED_MERGE: u64 = 1 << 18;
pub const OPTIMIZER_SWITCH_DERIVED_CONDITION_PUSHDOWN: u64 = 1 << 25;
pub const OPTIMIZER_SWITCH_USE_INDEX_EXTENSIONS: u64 = 1 << 16;
pub const OPTIMIZER_SWITCH_COND_FANOUT_FILTER: u64 = 1 << 17;
pub const OPTIMIZER_SWITCH_PREFER_ORDERING_INDEX: u64 = 1 << 23;
pub const OPTIMIZER_SWITCH_HYPERGRAPH_OPTIMIZER: u64 = 1 << 24;
pub const OPTIMIZER_SWITCH_USE_INVISIBLE_INDEXES: u64 = 1 << 19;
pub const OPTIMIZER_SKIP_SCAN: u64 = 1 << 20;

pub trait OptimizerSwitch {
    /// `optimizer_switch_flag`
    fn optimizer_switch(&self, flag: u64) -> bool;
}

impl OptimizerSwitch for Thd {
    fn optimizer_switch(&self, flag: u64) -> bool {
        self.variables.optimizer_switch & flag != 0
    }
}
