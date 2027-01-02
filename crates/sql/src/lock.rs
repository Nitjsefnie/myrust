// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/lock.cc (lock_schema_name), sql/sql_base.cc (lock_table_names), sql/dd/dd_schema.cc,
// sql/auth/sql_authorization.cc (check_readonly), sql/sql_db.cc (check_schema_readonly).

//! The locks on names that a statement takes before it changes the dictionary.

use crate::lock_tables::is_under_lock_tables;
use crate::mdl::{MdlContext, MdlDuration, MdlRequest, MdlType, Namespace};
use crate::sql_base::tdc_remove_table;
use crate::sql_handler::mysql_ha_rm_tables;
use crate::sql_tablespace::validate_tspnamelen;
use crate::table::{TableName, lower_case};
use dd::{AbstractTable, DictionaryClient, INVALID_OBJECT_ID, Kind, Table};
use errors::{
    ER_BAD_DB_ERROR, ER_INVALID_DD_OBJECT_ID, ER_LOCK_OR_ACTIVE_TRANSACTION, ER_OPTION_PREVENTS_STATEMENT,
    ER_SCHEMA_READ_ONLY,
};
use session::security_ctx::SUPER_ACL;
use session::{GLOBAL, Reported, Thd};
use std::collections::BTreeSet;
use std::iter;

/// `check_readonly`: `read_only` and `super_read_only`.
pub fn check_readonly(thd: &mut Thd) -> Result<(), Reported> {
    if !GLOBAL.read_only.get() || thd.skip_readonly_check || thd.is_bootstrap_system_thread() {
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
    if thd.is_bootstrap_system_thread() || thd.skip_readonly_check {
        return Ok(());
    }
    match DictionaryClient::acquire_schema(thd, schema_name)? {
        Some(schema) if schema.read_only() => Err(thd.my_error(ER_SCHEMA_READ_ONLY, &[schema_name.into()])),
        _ => Ok(()),
    }
}

/// What every change of the dictionary takes: `FLUSH TABLES WITH READ LOCK` and `LOCK INSTANCE FOR BACKUP` keep it off.
fn global_locks(thd: &mut Thd) -> Result<Vec<MdlRequest>, Reported> {
    crate::global_read_lock::can_acquire_protection(thd)?;
    let ix = MdlType::IntentionExclusive;
    Ok(vec![
        MdlRequest::new(Namespace::Global, "", "", ix, MdlDuration::Statement),
        MdlRequest::new(Namespace::BackupLock, "", "", ix, MdlDuration::Transaction),
    ])
}

/// The name of a schema or table as locks have it.
fn lock_name(name: &str) -> String {
    match GLOBAL.lower_case_table_names.get() {
        0 => name.into(),
        _ => lower_case(name),
    }
}

/// The lock on the name of a table.
pub fn table_lock(db: &str, table_name: &str, type_: MdlType, duration: MdlDuration) -> MdlRequest {
    MdlRequest::new(
        Namespace::Table,
        &lock_name(db),
        &lock_name(table_name),
        type_,
        duration,
    )
}

/// `mdl_lock_schema`: nobody drops the schema meanwhile.
pub fn mdl_lock_schema(thd: &mut Thd, db: &str, duration: MdlDuration) -> Result<(), Reported> {
    let ix = MdlType::IntentionExclusive;
    MdlContext::acquire_lock(
        thd,
        &MdlRequest::new(Namespace::Schema, &lock_name(db), "", ix, duration),
    )
}

/// `lock_schema_name`: exclusively. CREATE and ALTER DATABASE may be told of a schema that is read only.
pub fn lock_schema_name(thd: &mut Thd, db: &str, may_be_read_only: bool) -> Result<(), Reported> {
    let mut requests = global_locks(thd)?;
    let (x, transaction) = (MdlType::Exclusive, MdlDuration::Transaction);
    requests.push(MdlRequest::new(Namespace::Schema, &lock_name(db), "", x, transaction));
    MdlContext::acquire_locks(thd, requests)?;
    check_readonly(thd)?;
    if may_be_read_only {
        return Ok(());
    }
    check_schema_readonly(thd, db)
}

/// `lock_table_names`: exclusively, and their schemas so that nobody drops them. `need_schemas`: these must be there. Nobody has
/// one of the tables open any more afterwards (`tdc_remove_table`).
pub fn lock_table_names(
    thd: &mut Thd,
    tables: &[TableName],
    need_schemas: bool,
    may_be_read_only: bool,
) -> Result<(), Reported> {
    mysql_ha_rm_tables(thd, tables);
    // A statement that turns out to be about temporary tables only
    if tables.is_empty() {
        return Ok(());
    }
    let mut requests = global_locks(thd)?;
    let (ix, transaction) = (MdlType::IntentionExclusive, MdlDuration::Transaction);
    for table in tables {
        requests.push(MdlRequest::new(
            Namespace::Schema,
            &lock_name(&table.db),
            "",
            ix,
            transaction,
        ));
        requests.push(table_lock(
            &table.db,
            &table.table_name,
            MdlType::Exclusive,
            transaction,
        ));
    }
    MdlContext::acquire_locks(thd, requests)?;
    check_readonly(thd)?;
    for table in tables {
        if !may_be_read_only {
            check_schema_readonly(thd, &table.db)?;
        }
        if need_schemas && DictionaryClient::acquire_schema(thd, &table.db)?.is_none() {
            return Err(thd.my_error(ER_BAD_DB_ERROR, &[(&table.db).into()]));
        }
        tdc_remove_table(&table.db, &table.table_name);
    }
    lock_tablespaces_of(thd, tables, None)
}

/// `lock_tablespace_names` of sql_tablespace.cc: exclusively
pub fn lock_tablespace_names(thd: &mut Thd, names: &[&str]) -> Result<(), Reported> {
    if is_under_lock_tables(thd) {
        return Err(thd.my_error(ER_LOCK_OR_ACTIVE_TRANSACTION, &[]));
    }
    let mut requests = global_locks(thd)?;
    let (x, transaction) = (MdlType::Exclusive, MdlDuration::Transaction);
    for name in names {
        validate_tspnamelen(thd, name)?;
        requests.push(MdlRequest::new(Namespace::Tablespace, "", name, x, transaction));
    }
    MdlContext::acquire_locks(thd, requests)?;
    check_readonly(thd)
}

/// `get_and_lock_tablespace_names`: nobody drops or renames the tablespaces of these tables, or those that a statement names.
pub fn lock_tablespaces_of(
    thd: &mut Thd,
    tables: &[TableName],
    named: impl IntoIterator<Item = String>,
) -> Result<(), Reported> {
    let mut names: BTreeSet<String> = named.into_iter().filter(|name| !name.is_empty()).collect();
    for table in tables {
        let def = DictionaryClient::acquire_abstract_table(thd, &table.db, &table.table_name)?;
        if let Some(AbstractTable::Table(def)) = def {
            names.extend(fill_table_and_parts_tablespace_names(thd, &def)?);
        }
    }
    let (ix, transaction) = (MdlType::IntentionExclusive, MdlDuration::Transaction);
    let lock = |name: &String| MdlRequest::new(Namespace::Tablespace, "", name, ix, transaction);
    MdlContext::acquire_locks(thd, names.iter().map(lock).collect())
}

/// `dd::fill_table_and_parts_tablespace_names`
fn fill_table_and_parts_tablespace_names(thd: &mut Thd, def: &Table) -> Result<Vec<String>, Reported> {
    let parts = || {
        def.partitions
            .iter()
            .flat_map(|p| iter::once(p).chain(&p.subpartitions))
    };
    let of_parts = parts().flat_map(|p| iter::once(p.tablespace_id).chain(p.indexes.iter().map(|i| i.tablespace_id)));
    let of_indexes = def.indexes.iter().map(|i| i.tablespace_id);
    let ids = iter::once(def.tablespace_id).chain(of_parts).chain(of_indexes);
    let ids: BTreeSet<_> = ids.map(|id| id.0).filter(|&id| id != INVALID_OBJECT_ID).collect();
    // Of an engine whose tablespaces the dictionary does not have
    let options = iter::once(&def.options).chain(parts().map(|p| &p.options));
    let named = options
        .filter_map(|o| o.get_str("tablespace"))
        .filter(|name| !name.is_empty());
    let mut names: Vec<String> = named.map(str::to_owned).collect();
    for id in ids {
        match DictionaryClient::acquire_by_id(thd, Kind::Tablespace, id)? {
            Some(space) => names.push(space.name().to_owned()),
            None => return Err(thd.my_error(ER_INVALID_DD_OBJECT_ID, &[id.into()])),
        }
    }
    Ok(names)
}

/// What `open_tables` locks for CREATE TABLE: a name that is taken is only shared, one that is free is the statement's alone.
/// Whether the table is there; if not, it may have come while the lock was waited for.
pub fn lock_new_table_name(thd: &mut Thd, table: &TableName) -> Result<bool, Reported> {
    let (ix, transaction) = (MdlType::IntentionExclusive, MdlDuration::Transaction);
    let schema = MdlRequest::new(Namespace::Schema, &lock_name(&table.db), "", ix, transaction);
    MdlContext::acquire_lock(thd, &schema)?;
    let before = MdlContext::mdl_savepoint(thd);
    let shared = table_lock(&table.db, &table.table_name, MdlType::Shared, transaction);
    MdlContext::acquire_lock(thd, &shared)?;
    if DictionaryClient::acquire_abstract_table(thd, &table.db, &table.table_name)?.is_none() {
        // Two that hold it shared could not both make it exclusive: it is given back first.
        MdlContext::rollback_to_savepoint(thd, before);
        lock_table_names(thd, std::slice::from_ref(table), true, false)?;
        return Ok(DictionaryClient::acquire_abstract_table(thd, &table.db, &table.table_name)?.is_some());
    }
    check_readonly(thd)?;
    check_schema_readonly(thd, &table.db)?;
    Ok(true)
}

/// `rm_table_do_discovery_and_lock_fk_tables`, `collect_fk_parents_for_new_fks`: the tables on the other ends of the foreign keys
/// of these tables, and `more` ones.
pub fn lock_fk_tables(thd: &mut Thd, tables: &[TableName], more: Vec<TableName>) -> Result<(), Reported> {
    lock_fk_tables_and_parents(thd, tables, more, MdlType::Exclusive)
}

/// The same with another lock for the `more` ones
pub fn lock_fk_tables_and_parents(
    thd: &mut Thd,
    tables: &[TableName],
    mut more: Vec<TableName>,
    of_more: MdlType,
) -> Result<(), Reported> {
    let mut others = Vec::new();
    for table in tables {
        if let Some(def) = DictionaryClient::acquire_table(thd, &table.db, &table.table_name)? {
            others.extend(def.foreign_keys.iter().map(|fk| TableName {
                db: fk.referenced_table_schema_name.clone(),
                table_name: fk.referenced_table_name.clone(),
            }));
        }
        let children = DictionaryClient::fetch_foreign_key_parents(thd, &table.db, &table.table_name)?;
        others.extend(children.into_iter().map(|child| TableName {
            db: child.child_schema_name,
            table_name: child.child_table_name,
        }));
    }
    let is_other = |other: &TableName| !tables.iter().any(|t| t.is(&other.db, &other.table_name));
    others.retain(is_other);
    more.retain(is_other);
    let (ix, statement) = (MdlType::IntentionExclusive, MdlDuration::Statement);
    let others_locked = others.iter().map(|t| (t, MdlType::Exclusive));
    let requests = others_locked
        .chain(more.iter().map(|t| (t, of_more)))
        .flat_map(|(t, type_)| {
            [
                MdlRequest::new(Namespace::Schema, &lock_name(&t.db), "", ix, statement),
                table_lock(&t.db, &t.table_name, type_, statement),
            ]
        });
    MdlContext::acquire_locks(thd, requests.collect())?;
    if of_more == MdlType::Exclusive {
        others.append(&mut more);
    }
    others.iter().for_each(|t| tdc_remove_table(&t.db, &t.table_name));
    Ok(())
}

/// The parents that CREATE TABLE … SELECT has only kept from being changed are its own before it commits.
pub fn upgrade_fk_parents(thd: &mut Thd, parents: &[TableName]) -> Result<(), Reported> {
    for parent in parents {
        let lock = table_lock(
            &parent.db,
            &parent.table_name,
            MdlType::Exclusive,
            MdlDuration::Statement,
        );
        MdlContext::upgrade_shared_lock(thd, &lock.key, MdlType::Exclusive)?;
        tdc_remove_table(&parent.db, &parent.table_name);
    }
    Ok(())
}

/// `collect_fk_names_for_new_fks`, `lock_check_constraint_names`: nobody else takes these names meanwhile.
pub fn lock_constraint_names<'a>(
    thd: &mut Thd,
    namespace: Namespace,
    db: &str,
    names: impl Iterator<Item = &'a String>,
) -> Result<(), Reported> {
    let (x, statement) = (MdlType::Exclusive, MdlDuration::Statement);
    let requests = names.map(|name| MdlRequest::new(namespace, &lock_name(db), &lower_case(name), x, statement));
    MdlContext::acquire_locks(thd, requests.collect())
}
