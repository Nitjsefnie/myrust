// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/system_variables.h.

//! The bits of `sql_mode` that change how a text is read. All of them are in `session`, which this crate must not know.

pub const MODE_REAL_AS_FLOAT: u64 = 1;
pub const MODE_PIPES_AS_CONCAT: u64 = 2;
pub const MODE_ANSI_QUOTES: u64 = 4;
pub const MODE_IGNORE_SPACE: u64 = 8;
pub const MODE_NO_BACKSLASH_ESCAPES: u64 = 1 << 20;
pub const MODE_HIGH_NOT_PRECEDENCE: u64 = 1 << 29;
