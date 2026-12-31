// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/lock.cc (lock_schema_name), sql/sql_base.cc (lock_table_names),
// sql/auth/sql_authorization.cc (check_readonly), sql/sql_db.cc (check_schema_readonly).

//! The locks on names that a statement takes before it changes the dictionary.

use crate::table::TableName;
use dd::DictionaryClient;
use errors::{ER_BAD_DB_ERROR, ER_OPTION_PREVENTS_STATEMENT, ER_SCHEMA_READ_ONLY};
use session::security_ctx::SUPER_ACL;
use session::{GLOBAL, Reported, Thd};

/// `check_readonly`: `read_only` and `super_read_only`.
pub fn check_readonly(thd: &mut Thd) -> Result<(), Reported> {
    if !GLOBAL.read_only.get() || thd.is_bootstrap_system_thread() {
        return Ok(());
    }
    let ctx = &thd.security_ctx;
    let is_super = ctx.check_access(SUPER_ACL) || ctx.has_global_grant("CONNECTION_ADMIN");
    if is_super && !GLOBAL.super_read_only.get() {
        return Ok(());
    }
    let option = if is_super { "--super-read-only" } else { "--read-only" };
    Err(thd.my_error(ER_OPTION_PREVENTS_STATEMENT, &[option.into()]))
}

/// `check_schema_readonly`.
pub fn check_schema_readonly(thd: &mut Thd, schema_name: &str) -> Result<(), Reported> {
    if thd.is_bootstrap_system_thread() {
        return Ok(());
    }
    match DictionaryClient::acquire_schema(thd, schema_name)? {
        Some(schema) if schema.read_only() => Err(thd.my_error(ER_SCHEMA_READ_ONLY, &[schema_name.into()])),
        _ => Ok(()),
    }
}

/// `lock_schema_name`: exclusively. CREATE and ALTER DATABASE may be told of a schema that is read only.
pub fn lock_schema_name(thd: &mut Thd, db: &str, may_be_read_only: bool) -> Result<(), Reported> {
    check_readonly(thd)?;
    if may_be_read_only {
        return Ok(());
    }
    check_schema_readonly(thd, db)
}

/// `lock_table_names`: exclusively, and their schemas so that nobody drops them. `need_schemas`: these must be there.
pub fn lock_table_names(
    thd: &mut Thd,
    tables: &[TableName],
    need_schemas: bool,
    may_be_read_only: bool,
) -> Result<(), Reported> {
    check_readonly(thd)?;
    for table in tables {
        if !may_be_read_only {
            check_schema_readonly(thd, &table.db)?;
        }
        if need_schemas && DictionaryClient::acquire_schema(thd, &table.db)?.is_none() {
            return Err(thd.my_error(ER_BAD_DB_ERROR, &[(&table.db).into()]));
        }
    }
    Ok(())
}
