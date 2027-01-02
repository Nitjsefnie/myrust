// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_rename.cc, sql/sql_table.cc (mysql_rename_table, adjust_fk_children_after_parent_rename),
// sql/dd/dd_table.cc (rename_foreign_keys, rename_check_constraints).

//! RENAME TABLE.

use super::foreign_key::{
    adjust_fk_children_after_parent_def_change, adjust_fk_children_after_parent_rename, rename_parent,
};
use super::{FN_IS_TMP, build_table_filename};
use crate::dd_sql_view::{Change, update_referencing_views_metadata};
use crate::handler::{note_atomicity, table_storage_engine};
use crate::lock::{lock_fk_tables, lock_table_names};
use crate::sql_alter::check_ident_length;
use crate::sql_base::{LogTable, log_table};
use crate::table::{TableName, table_name};
use dd::utils::my_time_t_to_ull_datetime;
use dd::{AbstractTable, DictionaryClient, EnumEncryptionType, Schema, Table, TableHidden, View};
use errors::*;
use handler::{HTON_SUPPORTS_ATOMIC_DDL, Handlerton};
use parser::TableIdent;
use session::{GLOBAL, Reported, Severity, Thd};
use std::sync::Arc;

/// A table of a log that is written to may only go if the same statement puts another in its place.
fn check_log_tables(thd: &mut Thd, renames: &[(TableName, TableName)]) -> Result<(), Reported> {
    let in_use = |name: &TableName| log_table(name).filter(|log| log.is_enabled());
    // The slow log first, as MySQL reports them.
    for log in [LogTable::Slow, LogTable::General] {
        let mut missing: Option<&TableName> = None;
        for (name, is_target) in renames.iter().flat_map(|(from, to)| [(from, false), (to, true)]) {
            if in_use(name) != Some(log) {
                continue;
            }
            if missing.is_some() != is_target {
                let args = [(&name.table_name).into(), (&name.table_name).into()];
                return Err(thd.my_error(ER_CANT_RENAME_LOG_TABLE, &args));
            }
            missing = (!is_target).then_some(name);
        }
        if let Some(name) = missing {
            let args = [(&name.table_name).into(), (&name.table_name).into()];
            return Err(thd.my_error(ER_CANT_RENAME_LOG_TABLE, &args));
        }
    }
    Ok(())
}

/// RENAME TABLE a TO b, …: `mysql_rename_tables`, from the left to the right.
pub fn mysql_rename_tables(thd: &mut Thd, pairs: &[(TableIdent, TableIdent)]) -> Result<(), Reported> {
    let mut renames = Vec::with_capacity(pairs.len());
    for (from, to) in pairs {
        renames.push((table_name(thd, from)?, table_name(thd, to)?));
    }
    check_log_tables(thd, &renames)?;
    let names: Vec<TableName> = renames.iter().flat_map(|(a, b)| [a.clone(), b.clone()]).collect();
    lock_table_names(thd, &names, false, false)?;
    lock_fk_tables(thd, &names, Vec::new())?;
    let (mut done, mut committed) = (0, false);
    let mut result = Ok(());
    for (from, to) in &renames {
        let renamed = do_rename(thd, from, to).and_then(|is_atomic| {
            update_referencing_views_metadata(thd, from, Some(to), Change::Update)?;
            Ok(is_atomic)
        });
        match renamed {
            Ok(is_atomic) => {
                if !is_atomic {
                    result = DictionaryClient::commit_modified_objects(thd);
                    committed = true;
                }
                done += 1;
            }
            Err(reported) => result = Err(reported),
        }
        if result.is_err() {
            break;
        }
    }
    if result.is_err() && committed {
        // What an engine cannot take back is renamed back.
        DictionaryClient::rollback_modified_objects(thd);
        for (from, to) in renames[..done].iter().rev() {
            if do_rename(thd, to, from).is_ok() {
                let _ = DictionaryClient::commit_modified_objects(thd);
            }
        }
    }
    super::create::end_statement(thd, result)
}

/// A name that the server made up for a constraint of the table goes with it: `<table><middle><number>`.
fn renamed_constraint(name: &str, middle: &str, from: &str, to: &str) -> Option<String> {
    let number = name.strip_prefix(from)?.strip_prefix(middle)?;
    let is_number = !number.is_empty() && !number.starts_with('0') && number.bytes().all(|c| c.is_ascii_digit());
    is_number.then(|| format!("{to}{middle}{number}"))
}

/// `do_rename`; whether the engine can take it back with the transaction.
/// `check_table_triggers_are_not_in_the_same_schema`: triggers stay in their schema.
pub fn check_trigger_schema(
    thd: &mut Thd,
    table: &dd::Table,
    from: &TableName,
    to: &TableName,
) -> Result<(), Reported> {
    match table.triggers.is_empty() || from.db == to.db {
        true => Ok(()),
        false => Err(thd.my_error(ER_TRG_IN_WRONG_SCHEMA, &[])),
    }
}

fn do_rename(thd: &mut Thd, from: &TableName, to: &TableName) -> Result<bool, Reported> {
    let from_schema = DictionaryClient::acquire_schema(thd, &from.db)?;
    let to_schema = DictionaryClient::acquire_schema(thd, &to.db)?;
    if DictionaryClient::acquire_abstract_table(thd, &to.db, &to.table_name)?.is_some() {
        return Err(thd.my_error(ER_TABLE_EXISTS_ERROR, &[(&to.table_name).into()]));
    }
    let (Some(from_schema), Some(to_schema)) = (&from_schema, &to_schema) else {
        let missing = if from_schema.is_none() { &from.db } else { &to.db };
        return Err(thd.my_error(ER_BAD_DB_ERROR, &[missing.into()]));
    };
    match DictionaryClient::acquire_abstract_table(thd, &from.db, &from.table_name)? {
        None => Err(thd.my_error(ER_NO_SUCH_TABLE, &[(&from.db).into(), (&from.table_name).into()])),
        Some(AbstractTable::Table(def)) if def.hidden == TableHidden::HiddenSe => {
            Err(thd.my_error(ER_NO_SUCH_TABLE, &[(&from.db).into(), (&from.table_name).into()]))
        }
        Some(AbstractTable::View(view)) => {
            if from_schema.id != to_schema.id {
                let args = [(&from.db).into(), (&to.db).into()];
                return Err(thd.my_error(ER_FORBID_SCHEMA_CHANGE, &args));
            }
            let mut view = View::clone(&view);
            view.name.clone_from(&to.table_name);
            DictionaryClient::update(thd, Arc::new(view));
            Ok(true)
        }
        Some(AbstractTable::Table(def)) => {
            check_trigger_schema(thd, &def, from, to)?;
            check_new_schema(thd, &def, from_schema, to_schema)?;
            mysql_rename_table(thd, from, to, &def, to_schema, 0)
        }
    }
}

/// Triggers do not move to another schema, and its encryption may ask for something.
fn check_new_schema(thd: &mut Thd, def: &Table, from: &Schema, to: &Schema) -> Result<(), Reported> {
    if from.id == to.id {
        return Ok(());
    }
    if !def.triggers.is_empty() {
        return Err(thd.my_error(ER_TRG_IN_WRONG_SCHEMA, &[]));
    }
    let encrypted = def
        .options
        .get_str("encrypt_type")
        .is_some_and(|e| e.eq_ignore_ascii_case("y"));
    let default = to.default_encryption == EnumEncryptionType::Yes;
    if default != encrypted {
        if GLOBAL.table_encryption_privilege_check.get() {
            if !thd.security_ctx.has_global_grant("TABLE_ENCRYPTION_ADMIN") {
                return Err(thd.my_error(ER_CANNOT_SET_TABLE_ENCRYPTION, &[]));
            }
        } else if default {
            thd.push_warning(Severity::Warning, WARN_UNENCRYPTED_TABLE_IN_ENCRYPTED_DB, &[]);
        }
    }
    Ok(())
}

/// `mysql_rename_table`: in the engine and in the dictionary, with the foreign keys that refer to it. `flags` is `FN_FROM_IS_TMP`
/// where the old name is one that ALTER TABLE made up.
pub(super) fn mysql_rename_table(
    thd: &mut Thd,
    from: &TableName,
    to: &TableName,
    def: &Table,
    to_schema: &Schema,
    flags: u32,
) -> Result<bool, Reported> {
    let hton = table_storage_engine(thd, def)?;
    let mut new = def.clone();
    new.sort_constraints();
    new.name.clone_from(&to.table_name);
    new.schema_id = to_schema.id;
    new.schema_ref.clone_from(&to_schema.name);
    if flags & FN_IS_TMP != 0 {
        new.hidden = TableHidden::Visible;
    } else {
        new.last_altered = my_time_t_to_ull_datetime(thd.start_time / 1_000_000);
    }
    for fk in &mut new.foreign_keys {
        if let Some(name) = renamed_constraint(&fk.name, "_ibfk_", &from.table_name, &to.table_name) {
            check_ident_length(thd, &name)?;
            fk.name = name;
        }
    }
    rename_parent(&mut new.foreign_keys, from, to);
    for check in &mut new.check_constraints {
        if let Some(name) = renamed_constraint(&check.name, "_chk_", &from.table_name, &to.table_name) {
            check_ident_length(thd, &name)?;
            check.name = name;
        }
    }
    let from_path = build_table_filename(&from.db, &from.table_name, "", flags);
    let to_path = build_table_filename(&to.db, &to.table_name, "", 0);
    note_atomicity(thd, &hton);
    rename_in_engine(thd, &hton, &from_path, &to_path, def, &mut new)?;
    adjust_fk_children_after_parent_rename(thd, from, to, &new.engine)?;
    let new = Arc::new(new);
    DictionaryClient::update(thd, new.clone());
    if hton.flags() & handler::HTON_SUPPORTS_FOREIGN_KEYS != 0 {
        adjust_fk_children_after_parent_def_change(thd, to, &new, None)?;
    }
    Ok(hton.flags() & HTON_SUPPORTS_ATOMIC_DDL != 0)
}

/// The engine's part of `mysql_rename_table`
pub(super) fn rename_in_engine(
    thd: &mut Thd,
    hton: &Arc<dyn Handlerton>,
    from: &str,
    to: &str,
    def: &Table,
    new: &mut Table,
) -> Result<(), Reported> {
    hton.rename_table(thd, from, to, def, new).map_err(|e| {
        let why = e.text();
        thd.my_error(ER_ERROR_ON_RENAME, &[from.into(), to.into(), e.0.into(), (&why).into()])
    })
}
