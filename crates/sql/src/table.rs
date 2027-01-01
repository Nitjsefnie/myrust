// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/table.cc (check_db_name, check_and_convert_db_name, check_table_name).

//! Names of databases and tables: which are allowed, and when two are the same.

use dd::Kind;
use dd::bootstrapper::INFORMATION_SCHEMA_NAME;
use dd::cache::name_for_key;
use errors::{ER_NO_DB_ERROR, ER_TOO_LONG_IDENT, ER_WRONG_DB_NAME, ER_WRONG_TABLE_NAME};
use parser::TableIdent;
use query::is_infoschema_db;
use session::{GLOBAL, Reported, Thd};
use strings::my_charset_utf8mb3_general_ci as system_charset_info;

/// `NAME_CHAR_LEN`, `NAME_LEN`: the longest name in characters, and in bytes.
pub const NAME_CHAR_LEN: usize = 64;
pub const NAME_LEN: usize = 64 * 3;

/// A table that a statement names: `Table_ref` of a statement that opens none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableName {
    pub db: String,
    pub table_name: String,
}

impl TableName {
    /// `db.table`, as messages have it (`append_table_name`).
    pub fn text(&self) -> String {
        format!("{}.{}", self.db, self.table_name)
    }

    /// `my_strcasecmp(table_alias_charset, …)` of both names.
    pub fn is(&self, db: &str, table_name: &str) -> bool {
        same_name(&self.db, db) && same_name(&self.table_name, table_name)
    }
}

/// `my_strcasecmp(table_alias_charset, a, b) == 0`: the names of two tables, or of two databases, mean the same.
pub fn same_name(a: &str, b: &str) -> bool {
    a == b || name_for_key(Kind::AbstractTable, a) == name_for_key(Kind::AbstractTable, b)
}

/// The names of columns, keys and constraints are compared so.
pub fn same_ident(a: &str, b: &str) -> bool {
    system_charset_info.strcasecmp(a.as_bytes(), b.as_bytes()) == 0
}

/// `my_casedn_str(files_charset_info, name)`
pub fn lower_case(name: &str) -> String {
    let mut name = name.as_bytes().to_vec();
    system_charset_info.casedn(&mut name);
    String::from_utf8_lossy(&name).into_owned()
}

/// `Ident_name_check`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentNameCheck {
    Ok,
    Wrong,
    TooLong,
}

/// `check_table_name`
pub fn check_table_name(name: &str) -> IdentNameCheck {
    if name.is_empty() || name.len() > NAME_LEN {
        return IdentNameCheck::Wrong;
    }
    match name.as_bytes().last() {
        Some(b' ' | 9..=13) => IdentNameCheck::Wrong,
        _ if name.chars().count() > NAME_CHAR_LEN => IdentNameCheck::TooLong,
        _ => IdentNameCheck::Ok,
    }
}

/// `check_and_convert_db_name`: the name as the dictionary has it.
pub fn check_and_convert_db_name(thd: &mut Thd, name: &[u8]) -> Result<String, Reported> {
    let name = String::from_utf8_lossy(name).into_owned();
    let too_long = name.is_empty() || name.len() > NAME_LEN;
    let name = if !too_long && GLOBAL.lower_case_table_names.get() != 0 {
        lower_case(&name)
    } else {
        name
    };
    match check_table_name(&name) {
        IdentNameCheck::Ok => Ok(name),
        IdentNameCheck::Wrong => Err(thd.my_error(ER_WRONG_DB_NAME, &[(&name).into()])),
        IdentNameCheck::TooLong => Err(thd.my_error(ER_TOO_LONG_IDENT, &[(&name).into()])),
    }
}

/// `add_table_to_list`, the part of it about names: the table in its database or the current one.
pub fn table_name(thd: &mut Thd, ident: &TableIdent) -> Result<TableName, Reported> {
    let table = String::from_utf8_lossy(&ident.table).into_owned();
    match check_table_name(&table) {
        IdentNameCheck::Ok => {}
        IdentNameCheck::Wrong => return Err(thd.my_error(ER_WRONG_TABLE_NAME, &[(&table).into()])),
        IdentNameCheck::TooLong => return Err(thd.my_error(ER_TOO_LONG_IDENT, &[(&table).into()])),
    }
    let db = match (&ident.db, thd.db().cloned()) {
        (Some(db), _) => check_and_convert_db_name(thd, db)?,
        (None, Some(db)) => String::from_utf8_lossy(&db).into_owned(),
        (None, None) => return Err(thd.my_error(ER_NO_DB_ERROR, &[])),
    };
    // `Query_block::add_table_to_list`
    if is_infoschema_db(db.as_bytes()) {
        return Ok(TableName {
            db: INFORMATION_SCHEMA_NAME.into(),
            table_name: table.to_ascii_uppercase(),
        });
    }
    let lower = GLOBAL.lower_case_table_names.get() == 1;
    Ok(TableName {
        db,
        table_name: if lower { lower_case(&table) } else { table },
    })
}
