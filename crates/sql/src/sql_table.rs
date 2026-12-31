// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_table.cc.

//! CREATE, ALTER, DROP and RENAME of tables. The parts of MySQL's file stand in files of their own.

mod drop;
mod filename;

pub use drop::{DropTables, mysql_rm_table, mysql_rm_table_no_locks};
pub use filename::*;
