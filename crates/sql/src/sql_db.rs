// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_db.cc.

//! CREATE, ALTER and DROP DATABASE, and USE.

use crate::lock::{lock_fk_tables, lock_schema_name, lock_table_names, mdl_lock_schema};
use crate::mdl::MdlDuration;
use crate::sql_table::{DropTables, build_table_filename, mysql_rm_table_no_locks};
use crate::statement_log;
use crate::table::{TableName, check_and_convert_db_name, lower_case, same_name};
use ::auth::CheckDb;
use auth::{acl_read, check_grant_db};
use dd::bootstrapper::{INFORMATION_SCHEMA_NAME, is_dd_schema_name};
use dd::dd_schema::{create_schema, get_default_db_collation};
use dd::{DictionaryClient, EnumEncryptionType, Kind, Schema};
use error_log::{WARNING_LEVEL, log_err, my_strerror};
use errors::*;
use parser::{DatabaseOptions, LexString};
use session::auth_acls::{ALTER_ACL, CREATE_ACL, DB_OP_ACLS, DROP_ACL};
use session::charset::CollationId;
use session::security_ctx::SecurityContext;
use session::{GLOBAL, Reported, SERVER_STATUS_DB_DROPPED, Severity, Thd};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;
use strings::{CharsetInfo, my_charset_utf8mb3_general_ci as system_charset_info, my_charset_utf8mb4_0900_ai_ci};

/// `del_exts`: files of older servers, which DROP DATABASE deletes.
const DEL_EXTS: [&str; 7] = [".frm", ".BAK", ".TMD", ".opt", ".OLD", ".cfg", ".SDI"];
/// `ha_known_exts`: the files of tables, which their engines delete.
const KNOWN_EXTS: [&str; 7] = [".ibd", ".MRG", ".CSV", ".CSM", ".MYI", ".MYD", ".ARZ"];

/// `check_access` for a statement about a database
fn check_access(thd: &mut Thd, want: u64, db: &str) -> Result<(), Reported> {
    if thd.is_dd_system_thread() {
        return Ok(());
    }
    ::auth::check_access(thd, want, CheckDb::Name(db.as_bytes()), true).map(|_| ())
}

fn errno(e: &std::io::Error) -> i32 {
    e.raw_os_error().unwrap_or(0)
}

/// An error whose message has a name, then the number and the text of what the system said.
fn io_error(thd: &mut Thd, code: u32, name: &str, e: &std::io::Error) -> Reported {
    let text = my_strerror(e);
    thd.my_error(code, &[name.into(), errno(e).into(), (&text).into()])
}

/// `set_db_default_charset`
fn set_db_default_charset(thd: &Thd, options: &DatabaseOptions) -> &'static CharsetInfo {
    let by_id = |id: CollationId| id.get().unwrap_or(my_charset_utf8mb4_0900_ai_ci);
    match options.default_table_charset {
        None => by_id(thd.variables.collation_server),
        Some(cs) if !options.used_default_collate && cs == my_charset_utf8mb4_0900_ai_ci => {
            by_id(thd.variables.default_collation_for_utf8mb4)
        }
        Some(cs) => cs,
    }
}

/// `dd::is_encrypted`
fn is_encrypted(value: &LexString) -> bool {
    !value.is_empty() && !value.eq_ignore_ascii_case(b"n")
}

/// The encryption that the statement asks for, if the session may ask for it.
fn check_encryption(thd: &mut Thd, asked: Option<bool>) -> Result<(), Reported> {
    let default = thd.variables.default_table_encryption;
    let may = || thd.security_ctx.has_global_grant("TABLE_ENCRYPTION_ADMIN");
    if GLOBAL.table_encryption_privilege_check.get() && asked.is_some_and(|a| a != default) && !may() {
        return Err(thd.my_error(ER_CANNOT_SET_DATABASE_ENCRYPTION, &[]));
    }
    Ok(())
}

/// CREATE DATABASE: `mysql_create_db`, with what `mysql_execute_command` checks before it.
///
/// shortcut: MySQL notes the directory in InnoDB's DDL log, so that a crash before the commit does not leave it behind.
/// Here it stays, until the dictionary lies in InnoDB.
pub fn create_database(
    thd: &mut Thd,
    if_not_exists: bool,
    name: &LexString,
    options: &DatabaseOptions,
) -> Result<(), Reported> {
    let converted = check_and_convert_db_name(thd, name)?;
    check_access(thd, CREATE_ACL, &converted)?;
    let db = match GLOBAL.lower_case_table_names.get() {
        2 => String::from_utf8_lossy(name).into_owned(),
        _ => converted,
    };
    if is_dd_schema_name(&db) && !if_not_exists && !thd.is_dd_system_thread() {
        return Err(thd.my_error(ER_NO_SYSTEM_SCHEMA_ACCESS, &[(&db).into()]));
    }
    let encrypt = options.encrypt_type.as_ref().map(is_encrypted);
    check_encryption(thd, encrypt)?;
    let encrypt = encrypt.unwrap_or(thd.variables.default_table_encryption);
    let lock_name = if GLOBAL.lower_case_table_names.get() == 2 {
        lower_case(&db)
    } else {
        db.clone()
    };
    lock_schema_name(thd, &lock_name, true)?;
    if DictionaryClient::acquire_schema(thd, &db)?.is_some() {
        if !if_not_exists {
            return Err(thd.my_error(ER_DB_CREATE_EXISTS, &[(&db).into()]));
        }
        thd.push_warning(Severity::Note, ER_DB_CREATE_EXISTS, &[(&db).into()]);
        statement_log::is_not_atomic(thd);
        thd.my_ok(1, 0, b"");
        return Ok(());
    }
    let path = build_table_filename(&db, "", "", 0);
    let path = path.trim_end_matches('/');
    match fs::metadata(path) {
        Ok(_) => return Err(thd.my_error(ER_SCHEMA_DIR_EXISTS, &[path.into()])),
        Err(e) if e.kind() != ErrorKind::NotFound => {
            return Err(io_error(thd, EE_STAT, path, &e));
        }
        Err(_) => {}
    }
    ha_log_ddl_schema(thd)?;
    if let Err(e) = fs::create_dir(path) {
        return Err(io_error(thd, ER_SCHEMA_DIR_CREATE_FAILED, &db, &e));
    }
    let charset = set_db_default_charset(thd, options);
    let stored = create_schema(thd, &db, charset, encrypt).and_then(|_| DictionaryClient::commit_modified_objects(thd));
    if let Err(reported) = stored {
        DictionaryClient::rollback_modified_objects(thd);
        rm_dir(thd, path);
        return Err(reported);
    }
    thd.my_ok(1, 0, b"");
    Ok(())
}

/// `ha_log_ddl_create_schema`, `ha_log_ddl_drop_schema`: what they refuse, since there is no such log yet.
pub(crate) fn ha_log_ddl_schema(thd: &mut Thd) -> Result<(), Reported> {
    if crate::handler::engines().iter().any(|hton| hton.is_dict_readonly()) {
        return Err(thd.my_error(ER_READ_ONLY_MODE, &[]));
    }
    Ok(())
}

/// The database that a statement names, or the current one.
fn named_or_current(thd: &mut Thd, name: Option<&LexString>) -> Result<String, Reported> {
    match (name, thd.db().cloned()) {
        (Some(name), _) => check_and_convert_db_name(thd, name),
        (None, Some(db)) => check_and_convert_db_name(thd, &db),
        (None, None) => Err(thd.my_error(ER_NO_DB_ERROR, &[])),
    }
}

/// ALTER DATABASE: `mysql_alter_db`.
pub fn alter_database(thd: &mut Thd, name: Option<&LexString>, options: &DatabaseOptions) -> Result<(), Reported> {
    let db = named_or_current(thd, name)?;
    check_access(thd, ALTER_ACL, &db)?;
    if is_dd_schema_name(&db) && !thd.is_dd_system_thread() {
        return Err(thd.my_error(ER_NO_SYSTEM_SCHEMA_ACCESS, &[(&db).into()]));
    }
    let encrypt = options.encrypt_type.as_ref().map(is_encrypted);
    check_encryption(thd, encrypt)?;
    lock_schema_name(thd, &db, true)?;
    let Some(schema) = DictionaryClient::acquire_schema(thd, &db)? else {
        return Err(thd.my_error(ER_NO_SUCH_DB, &[(&db).into()]));
    };
    let mut schema = Schema::clone(&schema);
    let others = options.used_default_charset || options.used_default_collate || encrypt.is_some();
    if schema.read_only()
        && !thd.is_bootstrap_system_thread()
        && (options.read_only.is_none() || others && options.read_only == Some(true))
    {
        return Err(thd.my_error(ER_SCHEMA_READ_ONLY, &[(&db).into()]));
    }
    let tables = find_db_tables(thd, &schema, &db);
    lock_table_names(thd, &tables, false, true)?;
    let charset = set_db_default_charset(thd, options);
    if options.used_default_charset {
        schema.default_collation_id = charset.number.into();
    }
    if let Some(encrypt) = encrypt {
        schema.default_encryption = if encrypt {
            EnumEncryptionType::Yes
        } else {
            EnumEncryptionType::No
        };
    }
    if let Some(read_only) = options.read_only {
        schema.set_read_only(read_only);
    }
    DictionaryClient::update(thd, Arc::new(schema));
    DictionaryClient::commit_modified_objects(thd)?;
    let is_current = thd
        .db()
        .is_some_and(|current| same_name(&String::from_utf8_lossy(current), &db));
    if options.used_default_charset && is_current {
        thd.variables.collation_database = CollationId(charset.number as u16);
    }
    thd.my_ok(1, 0, b"");
    Ok(())
}

/// DROP DATABASE: `mysql_rm_db`.
pub fn drop_database(thd: &mut Thd, if_exists: bool, name: &LexString) -> Result<(), Reported> {
    let db = check_and_convert_db_name(thd, name)?;
    check_access(thd, DROP_ACL, &db)?;
    if is_dd_schema_name(&db) && !thd.is_dd_system_thread() {
        return Err(thd.my_error(ER_NO_SYSTEM_SCHEMA_ACCESS, &[(&db).into()]));
    }
    lock_schema_name(thd, &db, false)?;
    let path = build_table_filename(&db, "", "", 0);
    let has_directory = Path::new(&path).is_dir();
    let mut deleted_tables = 0;
    match DictionaryClient::acquire_schema(thd, &db)? {
        None => {
            if has_directory {
                return Err(thd.my_error(ER_SCHEMA_DIR_UNKNOWN, &[(&db).into(), (&path).into()]));
            }
            if !if_exists {
                return Err(thd.my_error(ER_DB_DROP_EXISTS, &[(&db).into()]));
            }
            thd.push_warning(Severity::Note, ER_DB_DROP_EXISTS, &[(&db).into()]);
            statement_log::is_not_atomic(thd);
        }
        Some(schema) => {
            if has_directory {
                find_unknown_and_remove_deletable_files(thd, &path)?;
            } else {
                thd.push_warning(Severity::Note, ER_SCHEMA_DIR_MISSING, &[(&path).into()]);
            }
            let tables = find_db_tables(thd, &schema, &db);
            lock_table_names(thd, &tables, false, false)?;
            lock_fk_tables(thd, &tables, Vec::new())?;
            crate::sp::lock_schema_programs(thd, schema.id, &db)?;
            deleted_tables = tables.len() as u64;
            thd.check_killed()?;
            let dropped = drop_schema_objects(thd, &schema, &tables, has_directory)
                .and_then(|()| DictionaryClient::commit_modified_objects(thd));
            if let Err(reported) = dropped {
                DictionaryClient::rollback_modified_objects(thd);
                return Err(reported);
            }
            if has_directory {
                rm_dir(thd, &path);
            }
        }
    }
    if thd.db().is_some_and(|current| **current == *db.as_bytes()) {
        let collation = thd.variables.collation_server;
        mysql_change_db_impl(thd, None, collation);
    }
    thd.server_status |= SERVER_STATUS_DB_DROPPED;
    thd.my_ok(deleted_tables, 0, b"");
    Ok(())
}

/// The tables, routines and events of a schema, then the schema itself.
fn drop_schema_objects(
    thd: &mut Thd,
    schema: &Schema,
    tables: &[TableName],
    drops_directory: bool,
) -> Result<(), Reported> {
    let how = DropTables {
        if_exists: true,
        drop_temporary: false,
        drop_database: true,
        drops_directory,
    };
    mysql_rm_table_no_locks(thd, tables, how)?;
    let engines = crate::handler::engines();
    engines
        .iter()
        .for_each(|hton| hton.drop_database(&build_table_filename(&schema.name, "", "", 0)));
    for kind in [Kind::Event, Kind::Routine] {
        for object in DictionaryClient::fetch_schema_components(thd, schema.id, kind)? {
            DictionaryClient::drop(thd, kind, object.id());
        }
    }
    crate::sp::sp_cache_invalidate();
    crate::events::drop_schema_events(&schema.name);
    DictionaryClient::drop(thd, Kind::Schema, schema.id);
    Ok(())
}

/// `find_unknown_and_remove_deletable_files`: a file that is no table's keeps the database.
fn find_unknown_and_remove_deletable_files(thd: &mut Thd, path: &str) -> Result<(), Reported> {
    let files = fs::read_dir(path).map(|dir| dir.flatten().collect::<Vec<_>>());
    for file in files.unwrap_or_default() {
        let name = file.file_name().to_string_lossy().into_owned();
        let extension = name.rfind('.').map_or("", |at| &name[at..]);
        let is_one_of = |list: &[&str]| list.iter().any(|e| e.eq_ignore_ascii_case(extension));
        if is_one_of(&DEL_EXTS) {
            let path = format!("{path}/{name}");
            match fs::remove_file(&path) {
                Err(e) if e.kind() != ErrorKind::NotFound => {
                    return Err(io_error(thd, EE_DELETE, &path, &e));
                }
                _ => {}
            }
        } else if !is_one_of(&KNOWN_EXTS) {
            let e = std::io::Error::from_raw_os_error(libc::EEXIST);
            return Err(io_error(thd, ER_DB_DROP_RMDIR, path, &e));
        }
    }
    Ok(())
}

/// `find_db_tables`: those that only an engine knows are left out.
fn find_db_tables(thd: &mut Thd, schema: &Schema, db: &str) -> Vec<TableName> {
    let names = DictionaryClient::fetch_schema_table_names_not_hidden_by_se(thd, schema.id);
    let lower = GLOBAL.lower_case_table_names.get() != 0;
    let table = |(name, _): (String, bool)| TableName {
        db: db.into(),
        table_name: if lower { lower_case(&name) } else { name },
    };
    names.into_iter().map(table).collect()
}

/// `rm_dir_w_symlink` with `Rmdir_error_handler`: a directory that cannot be deleted is a warning, here and in the log.
fn rm_dir(thd: &mut Thd, path: &str) {
    let path = path.trim_end_matches('/');
    let target = fs::read_link(path).ok();
    if target.is_some() {
        let _ = fs::remove_file(path);
    }
    let dir = target.unwrap_or_else(|| path.into());
    if let Err(e) = fs::remove_dir(&dir) {
        let path = format!("{path}/");
        let why = my_strerror(&e);
        let args = [(&path).into(), errno(&e).into(), (&why).into()];
        let text = errors::format(errors::text(ER_DB_DROP_RMDIR), &args);
        thd.push_warning(Severity::Warning, ER_DB_DROP_RMDIR2, &[(&text).into()]);
        log_err!(WARNING_LEVEL, ER_DROP_DATABASE_FAILED_RMDIR_MANUALLY, &text);
    }
}

/// `mysql_change_db_impl`
fn mysql_change_db_impl(thd: &mut Thd, db: Option<&str>, collation: CollationId) {
    let ctx = &thd.security_ctx;
    let access = db.map_or(0, |db| match acl_read() {
        Some(acl) if !ctx.skip_grants => acl.db_access(ctx, db.as_bytes(), false),
        _ => 0,
    });
    thd.security_ctx.current_db_access = access;
    thd.set_db(db.map(|db| db.as_bytes().into()));
    thd.variables.collation_database = collation;
}

/// The session has a privilege on the database, or on something in it.
fn may_enter(ctx: &SecurityContext, db: &str) -> bool {
    if ctx.skip_grants || ctx.master_access_on(db.as_bytes()) & DB_OP_ACLS != 0 {
        return true;
    }
    let access = acl_read().map_or(DB_OP_ACLS, |acl| acl.db_access(ctx, db.as_bytes(), false));
    access & DB_OP_ACLS != 0 || check_grant_db(ctx, db.as_bytes())
}

/// `mysql_change_db`: USE. With `force_switch`, for a stored program, a database that is gone leaves none.
pub fn mysql_change_db(thd: &mut Thd, name: &[u8], force_switch: bool) -> Result<(), Reported> {
    let none = |thd: &mut Thd| {
        let collation = thd.variables.collation_server;
        mysql_change_db_impl(thd, None, collation);
        Ok(())
    };
    if name.is_empty() {
        return match force_switch {
            true => none(thd),
            false => Err(thd.my_error(ER_NO_DB_ERROR, &[])),
        };
    }
    if system_charset_info.strcasecmp(name, INFORMATION_SCHEMA_NAME.as_bytes()) == 0 {
        let collation = CollationId(system_charset_info.number as u16);
        mysql_change_db_impl(thd, Some(INFORMATION_SCHEMA_NAME), collation);
        return Ok(());
    }
    let db = check_and_convert_db_name(thd, name);
    if db.is_err() && force_switch {
        let _ = none(thd);
    }
    let db = db?;
    if !force_switch && !may_enter(&thd.security_ctx, &db) {
        let ctx = &thd.security_ctx;
        let (user, host) = (ctx.priv_user.clone(), ctx.priv_host.clone());
        let args = [(&user).into(), (&host).into(), (&db).into()];
        crate::query_logger::general_log_print(thd, session::EnumServerCommand::InitDb, |_| {
            session::message(ER_DBACCESS_DENIED_ERROR, "eng", &args)
        });
        return Err(thd.my_error(ER_DBACCESS_DENIED_ERROR, &args));
    }
    mdl_lock_schema(thd, &db, MdlDuration::Statement)?;
    let Some(schema) = DictionaryClient::acquire_schema(thd, &db)? else {
        if force_switch {
            thd.push_warning(Severity::Note, ER_BAD_DB_ERROR, &[(&db).into()]);
            return none(thd);
        }
        return Err(thd.my_error(ER_BAD_DB_ERROR, &[(&db).into()]));
    };
    let collation = CollationId(get_default_db_collation(thd, &schema)?.number as u16);
    mysql_change_db_impl(thd, Some(&db), collation);
    Ok(())
}
