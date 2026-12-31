// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, include/thr_lock.h, sql/mdl.h, sql/table.h (mdl_type_for_dml).

/// `thr_lock_type`: what a statement does with a table, in the order of strength.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum ThrLockType {
    Ignore,
    #[default]
    Unlock,
    /// Read by a statement: when the table is opened, `Read` or `ReadNoInsert`.
    ReadDefault,
    Read,
    ReadWithSharedLocks,
    ReadHighPriority,
    ReadNoInsert,
    WriteAllowWrite,
    /// Written by INSERT: as `low_priority_updates` says when the table is opened.
    WriteConcurrentDefault,
    WriteConcurrentInsert,
    /// Written by UPDATE and DELETE: as `low_priority_updates` says when the table is opened.
    WriteDefault,
    WriteLowPriority,
    Write,
    WriteOnly,
}

/// `thr_locked_row_action`: what a locking read does with a row another transaction has locked.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThrLockedRowAction {
    #[default]
    Default,
    Wait,
    Nowait,
    Skip,
}

/// `enum_mdl_type`: the kinds of a lock on a name.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum MdlType {
    IntentionExclusive,
    Shared,
    SharedHighPrio,
    #[default]
    SharedRead,
    SharedWrite,
    SharedWriteLowPrio,
    SharedUpgradable,
    SharedReadOnly,
    SharedNoWrite,
    SharedNoReadWrite,
    Exclusive,
}

/// `mdl_type_for_dml`
pub fn mdl_type_for_dml(lock_type: ThrLockType) -> MdlType {
    match lock_type {
        ThrLockType::WriteLowPriority => MdlType::SharedWriteLowPrio,
        t if t >= ThrLockType::WriteAllowWrite => MdlType::SharedWrite,
        _ => MdlType::SharedRead,
    }
}
