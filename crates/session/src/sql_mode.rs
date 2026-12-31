// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/system_variables.h.

pub type SqlMode = u64;

pub const MODE_REAL_AS_FLOAT: SqlMode = 1;
pub const MODE_PIPES_AS_CONCAT: SqlMode = 2;
pub const MODE_ANSI_QUOTES: SqlMode = 4;
pub const MODE_IGNORE_SPACE: SqlMode = 8;
pub const MODE_NOT_USED: SqlMode = 16;
pub const MODE_ONLY_FULL_GROUP_BY: SqlMode = 32;
pub const MODE_NO_UNSIGNED_SUBTRACTION: SqlMode = 64;
pub const MODE_NO_DIR_IN_CREATE: SqlMode = 128;
pub const MODE_ANSI: SqlMode = 0x40000;
pub const MODE_NO_AUTO_VALUE_ON_ZERO: SqlMode = 1 << 19;
pub const MODE_NO_BACKSLASH_ESCAPES: SqlMode = 1 << 20;
pub const MODE_STRICT_TRANS_TABLES: SqlMode = 1 << 21;
pub const MODE_STRICT_ALL_TABLES: SqlMode = 1 << 22;
pub const MODE_NO_ZERO_IN_DATE: SqlMode = 1 << 23;
pub const MODE_NO_ZERO_DATE: SqlMode = 1 << 24;
pub const MODE_INVALID_DATES: SqlMode = 1 << 25;
pub const MODE_ERROR_FOR_DIVISION_BY_ZERO: SqlMode = 1 << 26;
pub const MODE_TRADITIONAL: SqlMode = 1 << 27;
pub const MODE_HIGH_NOT_PRECEDENCE: SqlMode = 1 << 29;
pub const MODE_NO_ENGINE_SUBSTITUTION: SqlMode = 1 << 30;
pub const MODE_PAD_CHAR_TO_FULL_LENGTH: SqlMode = 1 << 31;
pub const MODE_TIME_TRUNCATE_FRACTIONAL: SqlMode = 1 << 32;
pub const MODE_INTERPRET_UTF8_AS_UTF8MB4: SqlMode = 1 << 33;
