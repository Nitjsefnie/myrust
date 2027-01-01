// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_table.cc.

//! CREATE, ALTER, DROP and RENAME of tables. The parts of MySQL's file stand in files of their own.

mod alter;
mod checksum;
mod create;
mod discard_import;
mod drop;
mod filename;
mod foreign_key;
mod inplace;
mod like;
mod prepare;
mod rename;
mod truncate;

pub use alter::{alter_table, check_alter_table, create_index, drop_index};
pub(crate) use checksum::checksum_table;
pub(crate) use create::warn_on_deprecated_type;
pub use create::{check_create_table, create_table, mysql_create_table};
pub(crate) use create::{definition_of, end_statement, new_parents, promote_first_timestamp_column, table_exists};
pub use drop::{DropTables, close_temporary_tables, mysql_rm_table, mysql_rm_table_no_locks};
pub use filename::*;
pub use prepare::prepare_sp_create_field;
pub(crate) use prepare::validate_comment_length;
pub use rename::mysql_rename_tables;
pub use truncate::truncate_table;

pub use dd::dd_table::PRIMARY_KEY_NAME;
