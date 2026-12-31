// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_base.cc.

//! The tables that sessions have open.

use crate::table::same_name;
use handler::{Table, TableShare};
use session::{Slot, Thd};
use std::sync::Arc;

/// A temporary table of a session: it is open as long as it exists, and one statement uses it at a time.
pub struct TemporaryTable {
    pub share: Arc<TableShare>,
    /// The object that is in no dictionary (`TABLE_SHARE::tmp_table_def`).
    pub tmp_table_def: dd::Table,
    /// `None` while a statement has it.
    pub table: Option<Table>,
}

/// `THD::temporary_tables`, the newest first.
#[derive(Default)]
pub struct TemporaryTables {
    pub tables: Vec<TemporaryTable>,
    /// `THD::tmp_table`: counts them, for their files.
    pub number: u32,
}

impl Slot for TemporaryTables {}

/// `find_temporary_table`: the place in the list.
pub fn find_temporary_table(thd: &mut Thd, db: &str, table_name: &str) -> Option<usize> {
    let tables = &thd.slot::<TemporaryTables>().tables;
    let same = |t: &TemporaryTable| same_name(&t.share.db, db) && same_name(&t.share.table_name, table_name);
    tables.iter().position(same)
}
