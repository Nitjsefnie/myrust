// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_tablespace.cc, sql/dd/impl/utils.cc (fetch_tablespace_table_refs).

//! The statements about tablespaces. The engine does the work (`Handlerton::alter_tablespace`), the dictionary keeps what came of it.

use crate::handler::*;
use crate::lock::{check_readonly, table_lock};
use crate::lock_tables::is_under_lock_tables;
use crate::mdl::{MdlContext, MdlDuration, MdlRequest, MdlType, Namespace};
use crate::sp::invalid_part;
use crate::sql_alter::resolve_engine;
use crate::sql_base::tdc_remove_table;
use crate::sql_table::{FN_REFLEN, end_statement};
use ::auth::check_global_access;
use dd::cache::Object;
use dd::{DictionaryClient, Kind, Table, Tablespace, TablespaceFile};
use errors::*;
use handler::*;
use parser::{LexString, TablespaceOption, TablespaceStatement};
use session::auth_acls::CREATE_TABLESPACE_ACL;
use session::{GLOBAL, Reported, Severity, Thd};
use std::any::Any;
use std::sync::Arc;

/// `NAME_CHAR_LEN`
const NAME_CHAR_LEN: usize = 64;
/// `TABLESPACE_COMMENT_MAXLEN`
const TABLESPACE_COMMENT_MAXLEN: usize = 2048;

fn text(s: &[u8]) -> String {
    String::from_utf8_lossy(s).into_owned()
}

/// `dd::is_encrypted`
fn is_encrypted(value: &str) -> bool {
    !value.is_empty() && !value.eq_ignore_ascii_case("n")
}

/// `Tablespace_options`, those that somebody reads
#[derive(Default)]
struct Options {
    comment: Vec<u8>,
    engine: Option<String>,
    file_block_size: u64,
    autoextend_size: Option<u64>,
    encryption: Option<String>,
    engine_attribute: Option<String>,
}

fn options(list: Vec<TablespaceOption>) -> Options {
    let mut o = Options::default();
    for option in list {
        match option {
            TablespaceOption::AutoextendSize(n) => o.autoextend_size = Some(n),
            TablespaceOption::Comment(s) => o.comment = s.to_vec(),
            TablespaceOption::Engine(s) => o.engine = Some(text(&s)),
            TablespaceOption::FileBlockSize(n) => o.file_block_size = n,
            TablespaceOption::Encryption(s) => o.encryption = Some(text(&s)),
            TablespaceOption::EngineAttribute(s) => o.engine_attribute = Some(text(&s)),
            // For NDB
            TablespaceOption::InitialSize(_)
            | TablespaceOption::MaxSize(_)
            | TablespaceOption::ExtentSize(_)
            | TablespaceOption::UndoBufferSize(_)
            | TablespaceOption::RedoBufferSize(_)
            | TablespaceOption::Nodegroup(_)
            | TablespaceOption::WaitUntilCompleted(_) => (),
        }
    }
    o
}

/// `validate_tablespace_name_length`
pub fn validate_tablespace_name_length(thd: &mut Thd, name: &str) -> Result<(), Reported> {
    if name.is_empty() {
        return Err(thd.my_error(ER_WRONG_TABLESPACE_NAME, &[name.into()]));
    }
    if name.chars().count() > NAME_CHAR_LEN {
        return Err(thd.my_error(ER_TOO_LONG_IDENT, &[name.into()]));
    }
    Ok(())
}

/// `validate_tablespace_name`
pub fn validate_tablespace_name(
    thd: &mut Thd,
    command: TsCommand,
    name: &str,
    hton: &Arc<dyn Handlerton>,
) -> Result<(), Reported> {
    if validate_tablespace_name_length(thd, name).is_err() || !hton.is_valid_tablespace_name(thd, command, name) {
        return Err(thd.my_error(ER_WRONG_TABLESPACE_NAME, &[name.into()]));
    }
    Ok(())
}

/// `validate_tablespace_name`, `validate_partition_tablespace_names`, of a statement about a table
pub fn validate_tablespace_names(
    thd: &mut Thd,
    of_table: Option<&str>,
    partitions: Option<&PartitionInfo>,
    hton: &Arc<dyn Handlerton>,
) -> Result<(), Reported> {
    let parts = partitions.into_iter().flat_map(|p| &p.partitions);
    let parts = parts.flat_map(|part| std::iter::once(part).chain(&part.subpartitions));
    let names = of_table
        .into_iter()
        .chain(parts.filter_map(|p| p.tablespace_name.as_deref()));
    let names: Vec<&str> = names.collect();
    for name in &names {
        validate_tablespace_name_length(thd, name)?;
    }
    names
        .iter()
        .try_for_each(|name| validate_tablespace_name(thd, TsCommand::NotDefined, name, hton))
}

/// The lock on the name of a tablespace
pub fn tablespace_lock(name: &str, type_: MdlType) -> MdlRequest {
    MdlRequest::new(Namespace::Tablespace, "", name, type_, MdlDuration::Transaction)
}

/// `lock_tablespace_names` of a statement about a table: nobody drops or renames the tablespace that it is in, or goes to.
pub fn lock_tablespace_of(thd: &mut Thd, name: Option<&str>) -> Result<(), Reported> {
    match name.filter(|n| !n.is_empty() && *n != "innodb_file_per_table") {
        Some(name) => MdlContext::acquire_lock(thd, &tablespace_lock(name, MdlType::IntentionExclusive)),
        None => Ok(()),
    }
}

/// `lock_tablespace_names` of the statements about tablespaces
fn lock_names_exclusively(thd: &mut Thd, names: &[&str]) -> Result<(), Reported> {
    if is_under_lock_tables(thd) {
        return Err(thd.my_error(ER_LOCK_OR_ACTIVE_TRANSACTION, &[]));
    }
    let ix = MdlType::IntentionExclusive;
    let mut requests = vec![
        MdlRequest::new(Namespace::Global, "", "", ix, MdlDuration::Statement),
        MdlRequest::new(Namespace::BackupLock, "", "", ix, MdlDuration::Transaction),
    ];
    for name in names {
        validate_tablespace_name_length(thd, name)?;
        requests.push(tablespace_lock(name, MdlType::Exclusive));
    }
    MdlContext::acquire_locks(thd, requests)?;
    check_readonly(thd)
}

/// `get_stmt_hton`: the engine that the statement names
fn statement_engine(
    thd: &mut Thd,
    engine: Option<&str>,
    object: &str,
    statement: &str,
) -> Result<Arc<dyn Handlerton>, Reported> {
    let mut hton = match engine {
        Some(name) => resolve_engine(thd, name, false)?,
        None => None,
    };
    if hton.is_none() {
        hton = ha_default_handlerton(thd);
        if let (Some(hton), Some(_)) = (&hton, engine) {
            let args = [hton.name().into(), object.into()];
            thd.push_warning(Severity::Warning, ER_WARN_USING_OTHER_HANDLER, &args);
        }
    }
    let Some(hton) = hton else {
        return Err(thd.my_error(ER_UNKNOWN_STORAGE_ENGINE, &[engine.unwrap_or_default().into()]));
    };
    check_enabled(thd, &hton)?;
    if !hton.has_tablespaces() {
        return Err(thd.my_error(ER_ILLEGAL_HA_CREATE_OPTION, &[hton.name().into(), statement.into()]));
    }
    Ok(hton)
}

fn check_enabled(thd: &mut Thd, hton: &Arc<dyn Handlerton>) -> Result<(), Reported> {
    match ha_is_storage_engine_disabled(&**hton) {
        true => Err(thd.my_error(ER_DISABLED_STORAGE_ENGINE, &[hton.name().into()])),
        false => Ok(()),
    }
}

/// `get_dd_hton`: the engine that the tablespace has. `engine_may_be_named`: the statement may say ENGINE.
fn dictionary_engine(
    thd: &mut Thd,
    ts: &Tablespace,
    named: Option<&str>,
    statement: &str,
    engine_may_be_named: bool,
) -> Result<Arc<dyn Handlerton>, Reported> {
    if let Some(named) = named {
        if !engine_may_be_named {
            return Err(thd.my_error(ER_SYNTAX_ERROR, &[]));
        }
        if crate::handler::ha_resolve_by_name(thd, named, false).is_none_or(|h| h.name() != ts.engine) {
            let args = [named.into(), (&ts.engine).into(), (&ts.name).into()];
            return Err(thd.my_error(ER_TABLESPACE_ENGINE_MISMATCH, &args));
        }
        let what = ["ENGINE tablespace option".into()];
        thd.push_warning(Severity::Warning, ER_WARN_DEPRECATED_SYNTAX_NO_REPLACEMENT, &what);
    }
    let Some(hton) = ha_resolve_by_name_raw(&ts.engine) else {
        return Err(thd.my_error(ER_UNKNOWN_STORAGE_ENGINE, &[(&ts.engine).into()]));
    };
    if !hton.has_tablespaces() {
        return Err(thd.my_error(ER_ILLEGAL_HA_CREATE_OPTION, &[(&ts.engine).into(), statement.into()]));
    }
    Ok(hton)
}

/// `map_errors`
fn map_errors(thd: &mut Thd, done: HaResult<()>, statement: &str, info: &AlterTablespace) -> Result<(), Reported> {
    let Err(e) = done else { return Ok(()) };
    let name = || (&info.tablespace_name).into();
    let file = || info.data_file_name.as_deref().unwrap_or("(null)").into();
    Err(match e {
        HA_ADMIN_NOT_IMPLEMENTED => thd.my_error(ER_CHECK_NOT_IMPLEMENTED, &[statement.into()]),
        HaError::TABLESPACE_MISSING => thd.my_error(ER_TABLESPACE_MISSING, &[name()]),
        HaError::TABLESPACE_IS_NOT_EMPTY => thd.my_error(ER_TABLESPACE_IS_NOT_EMPTY, &[name()]),
        HaError::WRONG_FILE_NAME => thd.my_error(ER_WRONG_FILE_NAME, &[file()]),
        HA_ADMIN_FAILED => thd.my_error(ER_CANT_CREATE_FILE, &[file()]),
        HaError::INNODB_READ_ONLY => thd.my_error(ER_INNODB_READ_ONLY, &[]),
        HaError::RECORD_FILE_FULL => thd.my_error(ER_RECORD_FILE_FULL, &[name()]),
        HaError::WRONG_CREATE_OPTION => thd.my_error(ER_ILLEGAL_HA, &[name()]),
        HaError::TABLESPACE_EXISTS => thd.my_error(ER_TABLESPACE_EXISTS, &[name()]),
        HaError::NOT_ALLOWED_COMMAND => thd.my_error(ER_DISALLOWED_OPERATION, &[statement.into(), name()]),
        e => {
            let why = e.text();
            thd.my_error(ER_GET_ERRNO, &[e.0.into(), (&why).into()])
        }
    })
}

/// A table that has something in a tablespace, with its schema and the schema's encryption
struct TableRef {
    schema: String,
    encrypted_schema: bool,
    table: Arc<Table>,
}

/// `fetch_tablespace_table_refs`.
/// shortcut: every table of the dictionary is looked at; an index on the number when a server with very many tables needs it.
fn fetch_tablespace_table_refs(thd: &mut Thd, ts: &Tablespace) -> Result<Vec<TableRef>, Reported> {
    let of = |id: dd::TablespaceId| id.0 == ts.id;
    let in_index = |i: &[dd::PartitionIndex]| i.iter().any(|i| of(i.tablespace_id));
    let in_part = |p: &dd::Partition| of(p.tablespace_id) || in_index(&p.indexes);
    let mut found = Vec::new();
    for object in DictionaryClient::fetch_components(thd, Kind::AbstractTable)? {
        let Object::Table(table) = object else { continue };
        let uses = of(table.tablespace_id)
            || table.indexes.iter().any(|i| of(i.tablespace_id))
            || table
                .partitions
                .iter()
                .any(|p| in_part(p) || p.subpartitions.iter().any(in_part));
        if uses {
            let schema = DictionaryClient::acquire_schema(thd, &table.schema_ref)?;
            found.push(TableRef {
                schema: table.schema_ref.clone(),
                encrypted_schema: schema.is_some_and(|s| s.default_encryption == dd::EnumEncryptionType::Yes),
                table,
            });
        }
    }
    Ok(found)
}

fn may_change_encryption(thd: &Thd) -> bool {
    thd.security_ctx.has_global_grant("TABLE_ENCRYPTION_ADMIN")
}

/// Another encryption than the session's default one needs a privilege.
fn check_encryption(thd: &mut Thd, encrypts: bool) -> Result<(), Reported> {
    let other = encrypts != thd.variables.default_table_encryption;
    if GLOBAL.table_encryption_privilege_check.get() && other && !may_change_encryption(thd) {
        return Err(thd.my_error(ER_CANNOT_SET_TABLESPACE_ENCRYPTION, &[]));
    }
    Ok(())
}

fn acquire(thd: &mut Thd, name: &str) -> Result<Arc<Tablespace>, Reported> {
    match DictionaryClient::acquire_tablespace(thd, name)? {
        Some(ts) => Ok(ts),
        None => Err(thd.my_error(ER_TABLESPACE_MISSING_WITH_NAME, &[name.into()])),
    }
}

fn info(command: TsCommand, name: &str, file: Option<String>, o: &Options) -> AlterTablespace {
    AlterTablespace {
        command,
        tablespace_name: name.into(),
        data_file_name: file,
        file_block_size: o.file_block_size,
        autoextend_size: o.autoextend_size,
        encryption: o.encryption.clone(),
    }
}

/// The engine changes `old` into `new`, and the dictionary takes it.
fn alter(
    thd: &mut Thd,
    hton: &Arc<dyn Handlerton>,
    info: &AlterTablespace,
    statement: &str,
    old: &Tablespace,
    mut new: Tablespace,
) -> Result<(), Reported> {
    let done = hton.alter_tablespace(thd, info, Some(old), Some(&mut new as &mut dyn Any));
    map_errors(thd, done, statement, info)?;
    DictionaryClient::update(thd, Arc::new(new));
    Ok(())
}

/// CREATE TABLESPACE, CREATE UNDO TABLESPACE
fn create(
    thd: &mut Thd,
    command: TsCommand,
    name: &str,
    file: Option<&LexString>,
    mut o: Options,
) -> Result<(), Reported> {
    let is_undo = command == TsCommand::CreateUndoTablespace;
    let statement = ["CREATE TABLESPACE", "CREATE UNDO TABLESPACE"][usize::from(is_undo)];
    let hton = statement_engine(thd, o.engine.as_deref(), name, statement)?;
    validate_tablespace_name(thd, command, name, &hton)?;
    lock_names_exclusively(thd, &[name])?;
    let encrypts = match &o.encryption {
        Some(e) => is_encrypted(e),
        None => thd.variables.default_table_encryption,
    };
    if !is_undo {
        check_encryption(thd, encrypts)?;
    }
    if DictionaryClient::acquire_tablespace(thd, name)?.is_some() {
        return Err(thd.my_error(ER_TABLESPACE_EXISTS, &[name.into()]));
    }
    let mut ts = Tablespace {
        name: name.into(),
        engine: hton.name().into(),
        ..Default::default()
    };
    if hton.flags() & HTON_SUPPORTS_TABLE_ENCRYPTION != 0 {
        let asked = o.encryption.clone().filter(|_| !is_undo);
        let of_default = if encrypts && !is_undo { "Y" } else { "N" };
        ts.options.set("encryption", asked.as_deref().unwrap_or(of_default));
    } else if encrypts && !is_undo {
        return Err(thd.my_error(ER_CHECK_NOT_IMPLEMENTED, &["ENCRYPTION".into()]));
    }
    if !is_undo {
        if let Some(wrong) = invalid_part(&o.comment) {
            let args = ["tablespace".into(), name.into(), "utf8mb3".into(), (&wrong[..]).into()];
            return Err(thd.my_error(ER_COMMENT_CONTAINS_INVALID_STRING, &args));
        }
        let max = TABLESPACE_COMMENT_MAXLEN;
        crate::sql_table::validate_comment_length(thd, &mut o.comment, max, ER_TOO_LONG_TABLESPACE_COMMENT, name)?;
        ts.comment = text(&o.comment);
        ts.engine_attribute = o.engine_attribute.clone().unwrap_or_default();
    }
    let file = match file {
        Some(file) => text(file),
        None => session::uuid::mysql_generate_uuid() + hton.tablespace_filename_ext(),
    };
    if file.len() > FN_REFLEN {
        return Err(thd.my_error(ER_PATH_LENGTH, &["DATAFILE".into()]));
    }
    ts.files.push(TablespaceFile {
        ordinal_position: 1,
        filename: file.clone(),
        ..Default::default()
    });
    if !is_undo {
        ts.options.set("autoextend_size", o.autoextend_size.unwrap_or(0));
    }
    // `Tablespace_filename_error_handler`: a unique key of the dictionary's table of files
    for other in DictionaryClient::fetch_components(thd, Kind::Tablespace)? {
        if matches!(&other, Object::Tablespace(t) if t.files.iter().any(|f| f.filename == file)) {
            return Err(thd.my_error(ER_TABLESPACE_DUP_FILENAME, &[name.into()]));
        }
    }
    DictionaryClient::store(thd, Arc::new(ts))?;
    let stored = acquire(thd, name)?;
    let info = info(command, name, Some(file), &o);
    let text = ["CREATE TABLESPACE", "CREATE UNDO TABLEPSPACE"][usize::from(is_undo)];
    alter(thd, &hton, &info, text, &stored, Tablespace::clone(&stored))
}

/// DROP TABLESPACE
fn drop_tablespace(thd: &mut Thd, name: &str, o: &Options) -> Result<(), Reported> {
    lock_names_exclusively(thd, &[name])?;
    let old = acquire(thd, name)?;
    let hton = dictionary_engine(thd, &old, o.engine.as_deref(), "DROP TABLESPACE", false)?;
    validate_tablespace_name(thd, TsCommand::DropTablespace, name, &hton)?;
    if !fetch_tablespace_table_refs(thd, &old)?.is_empty() {
        return Err(thd.my_error(ER_TABLESPACE_IS_NOT_EMPTY, &[name.into()]));
    }
    let info = info(TsCommand::DropTablespace, name, None, o);
    let done = hton.alter_tablespace(thd, &info, Some(&*old), None);
    map_errors(thd, done, "DROP TABLEPSPACE", &info)?;
    DictionaryClient::drop(thd, Kind::Tablespace, old.id);
    Ok(())
}

/// `set_table_encryption_type`: the tables of a tablespace whose encryption changes say so, too. The names that are to be locked
/// exclusively before the dictionary has it.
fn set_table_encryption_type(thd: &mut Thd, ts: &Tablespace, encrypts: bool) -> Result<Vec<Arc<Table>>, Reported> {
    if is_encrypted(ts.options.get_str("encryption").unwrap_or("N")) == encrypts {
        return Ok(Vec::new());
    }
    let refs = fetch_tablespace_table_refs(thd, ts)?;
    if refs.is_empty() {
        return Ok(Vec::new());
    }
    let (ix, transaction) = (MdlType::IntentionExclusive, MdlDuration::Transaction);
    let requests = refs.iter().flat_map(|r| {
        [
            MdlRequest::new(Namespace::Schema, &r.schema, "", ix, transaction),
            table_lock(&r.schema, &r.table.name, MdlType::SharedUpgradable, transaction),
        ]
    });
    MdlContext::acquire_locks(thd, requests.collect())?;
    if refs.iter().any(|r| r.encrypted_schema != encrypts) {
        if GLOBAL.table_encryption_privilege_check.get() && !may_change_encryption(thd) {
            let code = match encrypts {
                true => ER_TABLESPACE_CANNOT_BE_ENCRYPTED,
                false => ER_TABLESPACE_CANNOT_BE_DECRYPTED,
            };
            return Err(thd.my_error(code, &[]));
        }
        if !encrypts {
            thd.push_warning(Severity::Warning, WARN_UNENCRYPTED_TABLE_IN_ENCRYPTED_DB, &[]);
        }
    }
    let changed = refs.into_iter().map(|r| {
        let mut table = Table::clone(&r.table);
        table.options.set("encrypt_type", if encrypts { "Y" } else { "N" });
        Arc::new(table)
    });
    Ok(changed.collect())
}

/// ALTER TABLESPACE with options
fn alter_options(thd: &mut Thd, name: &str, o: &Options) -> Result<(), Reported> {
    const STATEMENT: &str = "ALTER TABLESPACE ... <tablespace_options>";
    if let Some(e) = &o.encryption {
        check_encryption(thd, is_encrypted(e))?;
    }
    lock_names_exclusively(thd, &[name])?;
    let old = acquire(thd, name)?;
    let hton = dictionary_engine(thd, &old, o.engine.as_deref(), STATEMENT, false)?;
    check_enabled(thd, &hton)?;
    let mut new = Tablespace::clone(&old);
    let mut tables = Vec::new();
    if let Some(e) = &o.encryption {
        if hton.flags() & HTON_SUPPORTS_TABLE_ENCRYPTION != 0 {
            new.options.set("encryption", e.as_str());
            tables = set_table_encryption_type(thd, &old, is_encrypted(e))?;
        } else if is_encrypted(e) {
            return Err(thd.my_error(ER_CHECK_NOT_IMPLEMENTED, &["ENCRYPTION".into()]));
        }
    }
    if let Some(attribute) = &o.engine_attribute {
        new.engine_attribute.clone_from(attribute);
    }
    if let Some(size) = o.autoextend_size {
        new.options.set("autoextend_size", size);
    }
    validate_tablespace_name(thd, TsCommand::AlterTablespaceOptions, name, &hton)?;
    let info = info(TsCommand::AlterTablespaceOptions, name, None, o);
    alter(thd, &hton, &info, STATEMENT, &old, new)?;
    for table in tables {
        let lock = table_lock(
            &table.schema_ref,
            &table.name,
            MdlType::Exclusive,
            MdlDuration::Transaction,
        );
        MdlContext::upgrade_shared_lock(thd, &lock.key, MdlType::Exclusive)?;
        tdc_remove_table(&table.schema_ref, &table.name);
        DictionaryClient::update(thd, table);
    }
    Ok(())
}

/// ALTER TABLESPACE … ADD DATAFILE, DROP DATAFILE
fn alter_datafile(
    thd: &mut Thd,
    command: TsCommand,
    name: &str,
    file: &LexString,
    o: &Options,
) -> Result<(), Reported> {
    let adds = command == TsCommand::AlterTablespaceAddFile;
    let statement = [
        "ALTER TABLESPACE ... DROP DATAFILE",
        "ALTER TABLESPACE ... ADD DATAFILE",
    ][usize::from(adds)];
    lock_names_exclusively(thd, &[name])?;
    let old = acquire(thd, name)?;
    let file = text(file);
    let mut new = Tablespace::clone(&old);
    if adds {
        if file.len() > FN_REFLEN {
            return Err(thd.my_error(ER_PATH_LENGTH, &["DATAFILE".into()]));
        }
        new.files.push(TablespaceFile {
            ordinal_position: new.files.len() as u32 + 1,
            filename: file.clone(),
            ..Default::default()
        });
    } else {
        let Some(at) = new.files.iter().position(|f| f.filename == file) else {
            return Err(thd.my_error(ER_MISSING_TABLESPACE_FILE, &[name.into(), (&file).into()]));
        };
        new.files.remove(at);
    }
    let hton = dictionary_engine(thd, &old, o.engine.as_deref(), statement, adds)?;
    check_enabled(thd, &hton)?;
    validate_tablespace_name(thd, command, name, &hton)?;
    alter(thd, &hton, &info(command, name, Some(file), o), statement, &old, new)
}

/// ALTER TABLESPACE … RENAME TO
fn rename(thd: &mut Thd, name: &str, new_name: &str) -> Result<(), Reported> {
    const STATEMENT: &str = "ALTER TABLESPACE ... RENAME TO";
    lock_names_exclusively(thd, &[name, new_name])?;
    let old = acquire(thd, name)?;
    if DictionaryClient::acquire_tablespace(thd, new_name)?.is_some() {
        return Err(thd.my_error(ER_TABLESPACE_EXISTS, &[new_name.into()]));
    }
    let hton = dictionary_engine(thd, &old, None, STATEMENT, false)?;
    check_enabled(thd, &hton)?;
    validate_tablespace_name(thd, TsCommand::DropTablespace, name, &hton)?;
    validate_tablespace_name(thd, TsCommand::CreateTablespace, new_name, &hton)?;
    let refs = fetch_tablespace_table_refs(thd, &old)?;
    let lock = |r: &TableRef| table_lock(&r.schema, &r.table.name, MdlType::Exclusive, MdlDuration::Transaction);
    MdlContext::acquire_locks(thd, refs.iter().map(lock).collect())?;
    refs.iter().for_each(|r| tdc_remove_table(&r.schema, &r.table.name));
    let mut new = Tablespace::clone(&old);
    new.name = new_name.into();
    let info = info(TsCommand::AlterTablespaceRename, name, None, &Options::default());
    alter(thd, &hton, &info, STATEMENT, &old, new)
}

/// ALTER UNDO TABLESPACE, DROP UNDO TABLESPACE
fn alter_or_drop_undo(thd: &mut Thd, command: TsCommand, name: &str, o: &Options) -> Result<(), Reported> {
    let drops = command == TsCommand::DropUndoTablespace;
    let statement = ["ALTER UNDO TABLESPACE", "DROP UNDO TABLESPACE"][usize::from(drops)];
    let hton = statement_engine(thd, o.engine.as_deref(), name, statement)?;
    validate_tablespace_name(thd, command, name, &hton)?;
    lock_names_exclusively(thd, &[name])?;
    let old = acquire(thd, name)?;
    let info = info(command, name, None, o);
    let text = ["ALTER UNDO TABLEPSPACE", "DROP UNDO TABLEPSPACE"][usize::from(drops)];
    if !drops {
        return alter(thd, &hton, &info, text, &old, Tablespace::clone(&old));
    }
    let done = hton.alter_tablespace(thd, &info, Some(&*old), None);
    map_errors(thd, done, text, &info)?;
    DictionaryClient::drop(thd, Kind::Tablespace, old.id);
    Ok(())
}

/// `Sql_cmd_logfile_group::execute`
fn logfile_group(thd: &mut Thd, name: &str, o: &Options) -> Result<(), Reported> {
    const STATEMENT: &str = "CREATE/ALTER/DROP LOGFILE GROUP";
    let hton = statement_engine(thd, o.engine.as_deref(), name, STATEMENT)?;
    lock_names_exclusively(thd, &[name])?;
    let info = info(TsCommand::LogfileGroup, name, None, o);
    let done = hton.alter_tablespace(thd, &info, None, None);
    map_errors(thd, done, STATEMENT, &info)
}

pub fn execute(thd: &mut Thd, statement: TablespaceStatement) -> Result<(), Reported> {
    use TablespaceStatement as S;
    check_global_access(thd, CREATE_TABLESPACE_ACL)?;
    let done = match statement {
        S::Create {
            name,
            datafile,
            options: o,
            ..
        } => create(
            thd,
            TsCommand::CreateTablespace,
            &text(&name),
            datafile.as_ref(),
            options(o),
        ),
        S::CreateUndo {
            name,
            datafile,
            options: o,
        } => create(
            thd,
            TsCommand::CreateUndoTablespace,
            &text(&name),
            Some(&datafile),
            options(o),
        ),
        S::AlterAddDatafile {
            name,
            datafile,
            options: o,
        } => alter_datafile(
            thd,
            TsCommand::AlterTablespaceAddFile,
            &text(&name),
            &datafile,
            &options(o),
        ),
        S::AlterDropDatafile {
            name,
            datafile,
            options: o,
        } => alter_datafile(
            thd,
            TsCommand::AlterTablespaceDropFile,
            &text(&name),
            &datafile,
            &options(o),
        ),
        S::AlterRename { name, new_name } => rename(thd, &text(&name), &text(&new_name)),
        S::Alter { name, options: o } => alter_options(thd, &text(&name), &options(o)),
        S::Drop { name, options: o } => drop_tablespace(thd, &text(&name), &options(o)),
        S::AlterUndo {
            name,
            active,
            options: o,
        } => {
            let command = match active {
                true => TsCommand::AlterUndoTablespaceSetActive,
                false => TsCommand::AlterUndoTablespaceSetInactive,
            };
            alter_or_drop_undo(thd, command, &text(&name), &options(o))
        }
        S::DropUndo { name, options: o } => {
            alter_or_drop_undo(thd, TsCommand::DropUndoTablespace, &text(&name), &options(o))
        }
        S::CreateLogfileGroup { name, options: o, .. }
        | S::AlterLogfileGroup { name, options: o, .. }
        | S::DropLogfileGroup { name, options: o } => logfile_group(thd, &text(&name), &options(o)),
    };
    end_statement(thd, done)
}
