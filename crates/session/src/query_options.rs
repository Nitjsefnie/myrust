// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/query_options.h.

//! The bits of `option_bits`.

pub const OPTION_AUTOCOMMIT: u64 = 1 << 8;
pub const OPTION_BIG_SELECTS: u64 = 1 << 9;
pub const OPTION_LOG_OFF: u64 = 1 << 10;
pub const OPTION_QUOTE_SHOW_CREATE: u64 = 1 << 11;
pub const OPTION_WARNINGS: u64 = 1 << 13;
pub const OPTION_AUTO_IS_NULL: u64 = 1 << 14;
pub const OPTION_SAFE_UPDATES: u64 = 1 << 16;
pub const OPTION_BUFFER_RESULT: u64 = 1 << 17;
pub const OPTION_BIN_LOG: u64 = 1 << 18;
pub const OPTION_NOT_AUTOCOMMIT: u64 = 1 << 19;
pub const OPTION_BEGIN: u64 = 1 << 20;
pub const OPTION_TABLE_LOCK: u64 = 1 << 21;
pub const OPTION_QUICK: u64 = 1 << 22;
pub const OPTION_NO_CONST_TABLES: u64 = 1 << 23;
pub const OPTION_NO_FOREIGN_KEY_CHECKS: u64 = 1 << 26;
pub const OPTION_RELAXED_UNIQUE_CHECKS: u64 = 1 << 27;
pub const OPTION_SCHEMA_TABLE: u64 = 1 << 29;
pub const OPTION_SQL_NOTES: u64 = 1 << 31;
pub const OPTION_PROFILING: u64 = 1 << 33;
pub const OPTION_MASTER_SQL_ERROR: u64 = 1 << 35;
pub const OPTION_ALLOW_BATCH: u64 = 1 << 36;
pub const OPTION_SELECT_FOR_SHOW: u64 = 1 << 37;
pub const OPTION_DD_UPDATE_CONTEXT: u64 = 1 << 38;
pub const OPTION_NO_SUBQUERY_DURING_OPTIMIZATION: u64 = 1 << 39;
pub const OPTION_USE_SQL_FOREIGN_KEY_HANDLING: u64 = 1 << 40;
// The options of a SELECT, in `Query_block::active_options`.
pub const SELECT_DISTINCT: u64 = 1 << 0;
pub const SELECT_STRAIGHT_JOIN: u64 = 1 << 1;
pub const SELECT_SMALL_RESULT: u64 = 1 << 3;
pub const SELECT_BIG_RESULT: u64 = 1 << 4;
pub const SELECT_NO_JOIN_CACHE: u64 = 1 << 7;
pub const OPTION_FOUND_ROWS: u64 = 1 << 5;
pub const TMP_TABLE_ALL_COLUMNS: u64 = 1 << 12;
pub const SELECT_ALL: u64 = 1 << 24;
pub const SELECT_NO_SEMI_JOIN: u64 = 1 << 25;
pub const SELECT_NO_UNLOCK: u64 = 1 << 28;
pub const SELECT_HIGH_PRIORITY: u64 = 1 << 34;
