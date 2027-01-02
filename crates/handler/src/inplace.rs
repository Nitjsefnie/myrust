// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/handler.h (Alter_inplace_info, enum_alter_inplace_result).

//! What an ALTER TABLE changes, for an engine that is asked whether it can do that without copying the rows.

use crate::{CreateField, HaCreateInfo, TableShare};
use std::sync::Arc;

/// `Alter_inplace_info::HA_ALTER_FLAGS`
pub mod alter_flags {
    pub const ADD_INDEX: u64 = 1;
    pub const DROP_INDEX: u64 = 1 << 1;
    pub const ADD_UNIQUE_INDEX: u64 = 1 << 2;
    pub const DROP_UNIQUE_INDEX: u64 = 1 << 3;
    pub const ADD_PK_INDEX: u64 = 1 << 4;
    pub const DROP_PK_INDEX: u64 = 1 << 5;
    pub const ADD_VIRTUAL_COLUMN: u64 = 1 << 6;
    pub const ADD_STORED_BASE_COLUMN: u64 = 1 << 7;
    pub const ADD_STORED_GENERATED_COLUMN: u64 = 1 << 8;
    pub const DROP_VIRTUAL_COLUMN: u64 = 1 << 9;
    pub const DROP_STORED_COLUMN: u64 = 1 << 10;
    pub const ALTER_COLUMN_NAME: u64 = 1 << 11;
    pub const ALTER_VIRTUAL_COLUMN_TYPE: u64 = 1 << 12;
    pub const ALTER_STORED_COLUMN_TYPE: u64 = 1 << 13;
    pub const ALTER_COLUMN_EQUAL_PACK_LENGTH: u64 = 1 << 14;
    pub const ALTER_STORED_COLUMN_ORDER: u64 = 1 << 15;
    pub const ALTER_VIRTUAL_COLUMN_ORDER: u64 = 1 << 16;
    pub const ALTER_COLUMN_NULLABLE: u64 = 1 << 17;
    pub const ALTER_COLUMN_NOT_NULLABLE: u64 = 1 << 18;
    pub const ALTER_COLUMN_DEFAULT: u64 = 1 << 19;
    pub const ALTER_VIRTUAL_GCOL_EXPR: u64 = 1 << 20;
    pub const ALTER_STORED_GCOL_EXPR: u64 = 1 << 21;
    pub const ADD_FOREIGN_KEY: u64 = 1 << 22;
    pub const DROP_FOREIGN_KEY: u64 = 1 << 23;
    pub const CHANGE_CREATE_OPTION: u64 = 1 << 24;
    pub const ALTER_RENAME: u64 = 1 << 25;
    pub const RENAME_INDEX: u64 = 1 << 26;
    pub const CHANGE_INDEX_OPTION: u64 = 1 << 27;
    pub const RECREATE_TABLE: u64 = 1 << 28;
    pub const ADD_SPATIAL_INDEX: u64 = 1 << 29;
    pub const ALTER_COLUMN_VISIBILITY: u64 = 1 << 30;
    pub const VIRTUAL_GCOL_REEVAL: u64 = 1 << 31;
    pub const STORED_GCOL_REEVAL: u64 = 1 << 32;
    pub const ALTER_COLUMN_INDEX_LENGTH: u64 = 1 << 33;
    pub const VALIDATE_VIRTUAL_COLUMN: u64 = 1 << 34;
    pub const ADD_CHECK_CONSTRAINT: u64 = 1 << 35;
    pub const DROP_CHECK_CONSTRAINT: u64 = 1 << 36;
    pub const SUSPEND_CHECK_CONSTRAINT: u64 = 1 << 37;
}

/// `enum_alter_inplace_result`, as far as an engine here gives them
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlterInplaceResult {
    /// It has told why.
    Error,
    NotSupported,
    SharedLockAfterPrepare,
    NoLockAfterPrepare,
    Instant,
}

/// `Alter_info::requested_algorithm`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RequestedAlgorithm {
    #[default]
    Default,
    Inplace,
    Instant,
    Copy,
}

/// `Alter_inplace_info`
pub struct AlterInplaceInfo<'a> {
    pub handler_flags: u64,
    pub create_info: &'a HaCreateInfo,
    pub old_share: Arc<TableShare>,
    pub new_share: Arc<TableShare>,
    /// The columns of the new table. `field` is the number of the old one that each was.
    pub create_list: &'a [CreateField],
    pub dropped_columns: Vec<u16>,
    /// For each key of the new table the number of the old key that it is, if its rows are the same
    pub indexes: Vec<Option<usize>>,
    /// Row format, block size or tablespace are named (`HA_CREATE_USED_…`).
    pub names_storage: bool,
    /// `AUTO_INCREMENT=` of the statement (`HA_CREATE_USED_AUTO`)
    pub auto_increment_value: Option<u64>,
    pub requested_algorithm: RequestedAlgorithm,
    /// `unsupported_reason`, a number of a message
    pub unsupported_reason: Option<u32>,
    /// The engine wants a new table with the rows of the old one: in place for the user, as ever for the server.
    pub rebuilds: bool,
}

impl AlterInplaceInfo<'_> {
    /// Whether one of these is changed
    pub fn any(&self, flags: u64) -> bool {
        self.handler_flags & flags != 0
    }
}
