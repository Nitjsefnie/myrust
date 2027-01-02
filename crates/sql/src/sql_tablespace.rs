// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_tablespace.cc.

//! CREATE, ALTER and DROP TABLESPACE, with UNDO or without, and LOGFILE GROUP.

use crate::handler::{
    ha_default_handlerton, ha_is_storage_engine_disabled, ha_resolve_by_name, ha_resolve_by_name_raw,
};
use crate::lock::{lock_tablespace_names, table_lock};
use crate::mdl::{MdlContext, MdlDuration, MdlRequest, MdlType, Namespace};
use crate::sp::invalid_part;
use crate::sql_alter::{check_ident_length, resolve_engine};
use crate::sql_base::tdc_remove_table;
use crate::sql_table::{end_statement, validate_comment_length};
use crate::statement_log;
use auth::check_global_access;
use dd::cache::Object;
use dd::{DictionaryClient, EnumEncryptionType, Kind, Schema, Tablespace, TablespaceFile};
use errors::*;
use handler::*;
use parser::{LexString, TablespaceOption, TablespaceStatement};
use session::auth_acls::CREATE_TABLESPACE_ACL;
use session::uuid::mysql_generate_uuid;
use session::{GLOBAL, Reported, Severity, Thd, ThdShared, ThreadType};
use std::sync::Arc;
use strings::my_charset_utf8mb3_general_ci as system_charset_info;

/// `FN_REFLEN`
const FN_REFLEN: usize = 512;
/// `TABLESPACE_COMMENT_MAXLEN`
const TABLESPACE_COMMENT_MAXLEN: usize = 2048;

type Hton = Arc<dyn Handlerton>;

/// `Tablespace_options`, without what only NDB reads
#[derive(Default)]
struct Options {
    engine: Option<String>,
    encryption: Option<String>,
    autoextend_size: Option<u64>,
    file_block_size: u64,
    comment: Vec<u8>,
    engine_attribute: Option<String>,
}

fn text(bytes: &LexString) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

impl Options {
    fn of(list: Vec<TablespaceOption>) -> Options {
        use TablespaceOption::*;
        let mut options = Options::default();
        for option in list {
            match option {
                Engine(s) => options.engine = Some(text(&s)),
                Encryption(s) => options.encryption = Some(text(&s)),
                AutoextendSize(n) => options.autoextend_size = Some(n),
                FileBlockSize(n) => options.file_block_size = n,
                Comment(s) => options.comment = s.to_vec(),
                EngineAttribute(s) => options.engine_attribute = Some(text(&s)),
                InitialSize(_)
                | MaxSize(_)
                | ExtentSize(_)
                | UndoBufferSize(_)
                | RedoBufferSize(_)
                | Nodegroup(_)
                | WaitUntilCompleted(_) => {}
            }
        }
        options
    }

    fn info(&self, name: &str, command: TsCommandType, type_: TsAlterTablespaceType) -> StAlterTablespace {
        StAlterTablespace {
            name: name.into(),
            ts_cmd_type: command,
            ts_alter_tablespace_type: type_,
            data_file_name: None,
            file_block_size: self.file_block_size,
            autoextend_size: self.autoextend_size,
            encryption: self.encryption.is_some(),
        }
    }
}

/// `dd::is_encrypted`
fn is_encrypted(value: &str) -> bool {
    !value.is_empty() && !value.eq_ignore_ascii_case("n")
}

/// `validate_tspnamelen`
pub(crate) fn validate_tspnamelen(thd: &mut Thd, name: &str) -> Result<(), Reported> {
    if name.is_empty() {
        return Err(thd.my_error(ER_WRONG_TABLESPACE_NAME, &[name.into()]));
    }
    check_ident_length(thd, name)
}

/// `validate_tablespace_name`
fn validate_tablespace_name(
    thd: &mut Thd,
    command: TsCommandType,
    name: &str,
    hton: &dyn Handlerton,
) -> Result<(), Reported> {
    if validate_tspnamelen(thd, name).is_err() || !hton.is_valid_tablespace_name(thd, Some(command), name) {
        return Err(thd.my_error(ER_WRONG_TABLESPACE_NAME, &[name.into()]));
    }
    Ok(())
}

/// `get_stmt_hton`: the engine that the statement names, or the default one
fn get_stmt_hton(thd: &mut Thd, engine: Option<&str>, object: &str, statement: &str) -> Result<Hton, Reported> {
    let named = match engine {
        Some(engine) => resolve_engine(thd, engine, false)?,
        None => None,
    };
    let hton = match named {
        Some(hton) => hton,
        None => {
            let Some(hton) = ha_default_handlerton(thd) else {
                let name = thd.variables.default_storage_engine.as_deref().unwrap_or_default();
                let name = String::from_utf8_lossy(name).into_owned();
                return Err(thd.my_error(ER_UNKNOWN_STORAGE_ENGINE, &[(&name).into()]));
            };
            if engine.is_some() {
                let args = [hton.name().into(), object.into()];
                thd.push_warning(Severity::Warning, ER_WARN_USING_OTHER_HANDLER, &args);
            }
            hton
        }
    };
    check_enabled(thd, &hton)?;
    if !hton.has_alter_tablespace() {
        let args = [hton.name().into(), statement.into()];
        return Err(thd.my_error(ER_ILLEGAL_HA_CREATE_OPTION, &args));
    }
    Ok(hton)
}

fn check_enabled(thd: &mut Thd, hton: &Hton) -> Result<(), Reported> {
    match ha_is_storage_engine_disabled(&**hton) {
        true => Err(thd.my_error(ER_DISABLED_STORAGE_ENGINE, &[hton.name().into()])),
        false => Ok(()),
    }
}

/// `get_dd_hton`: the engine of a tablespace that there is, which the statement may name only where `may_name` says so
fn get_dd_hton(
    thd: &mut Thd,
    space: &Tablespace,
    engine: Option<&str>,
    statement: &str,
    may_name: bool,
) -> Result<Hton, Reported> {
    if let Some(engine) = engine {
        if !may_name {
            return Err(thd.my_error(ER_SYNTAX_ERROR, &[]));
        }
        let real = ha_resolve_by_name(thd, engine, false);
        if real.as_ref().map_or("", |h| h.name()) != space.engine {
            let args = [engine.into(), (&space.engine).into(), (&space.name).into()];
            return Err(thd.my_error(ER_TABLESPACE_ENGINE_MISMATCH, &args));
        }
        let what = ["ENGINE tablespace option".into()];
        thd.push_warning(Severity::Warning, ER_WARN_DEPRECATED_SYNTAX_NO_REPLACEMENT, &what);
    }
    let Some(hton) = ha_resolve_by_name_raw(&space.engine) else {
        return Err(thd.my_error(ER_UNKNOWN_STORAGE_ENGINE, &[(&space.engine).into()]));
    };
    if !hton.has_alter_tablespace() {
        let args = [(&space.engine).into(), statement.into()];
        return Err(thd.my_error(ER_ILLEGAL_HA_CREATE_OPTION, &args));
    }
    Ok(hton)
}

/// `handlerton::alter_tablespace` and `map_errors`
fn alter_tablespace(
    thd: &mut Thd,
    hton: &Hton,
    statement: &str,
    info: &StAlterTablespace,
    old: Option<&Tablespace>,
    new: Option<&mut Tablespace>,
) -> Result<(), Reported> {
    let (old, new) = (old.map(|o| o as _), new.map(|n| n as _));
    let Err(error) = hton.alter_tablespace(thd, info, old, new) else {
        return Ok(());
    };
    let (name, file) = (&info.name, info.data_file_name.as_deref().unwrap_or("(null)"));
    Err(match error {
        HA_ADMIN_NOT_IMPLEMENTED => thd.my_error(ER_CHECK_NOT_IMPLEMENTED, &[statement.into()]),
        HaError::TABLESPACE_MISSING => thd.my_error(ER_TABLESPACE_MISSING, &[name.into()]),
        HaError::TABLESPACE_IS_NOT_EMPTY => thd.my_error(ER_TABLESPACE_IS_NOT_EMPTY, &[name.into()]),
        HaError::WRONG_FILE_NAME => thd.my_error(ER_WRONG_FILE_NAME, &[file.into()]),
        HaError::INNODB_READ_ONLY => thd.my_error(ER_INNODB_READ_ONLY, &[]),
        HaError::RECORD_FILE_FULL => thd.my_error(ER_RECORD_FILE_FULL, &[name.into()]),
        HaError::WRONG_CREATE_OPTION => thd.my_error(ER_ILLEGAL_HA, &[name.into()]),
        HaError::TABLESPACE_EXISTS => thd.my_error(ER_TABLESPACE_EXISTS, &[name.into()]),
        HaError::NOT_ALLOWED_COMMAND => thd.my_error(ER_DISALLOWED_OPERATION, &[statement.into(), name.into()]),
        HaError(number) => thd.my_error(ER_GET_ERRNO, &[number.into(), (&error.text()).into()]),
    })
}

/// The dictionary has the new tablespace before the engine makes it, and then what the engine says of it.
fn store_and_create(
    thd: &mut Thd,
    hton: &Hton,
    statement: &str,
    info: &StAlterTablespace,
    mut space: Tablespace,
) -> Result<(), Reported> {
    space.id = DictionaryClient::store(thd, Arc::new(space.clone()))?;
    alter_tablespace(thd, hton, statement, info, None, Some(&mut space))?;
    DictionaryClient::update(thd, Arc::new(space));
    Ok(())
}

fn acquire(thd: &mut Thd, name: &str) -> Result<Arc<Tablespace>, Reported> {
    match DictionaryClient::acquire_tablespace(thd, name)? {
        Some(space) => Ok(space),
        None => Err(thd.my_error(ER_TABLESPACE_MISSING_WITH_NAME, &[name.into()])),
    }
}

fn check_is_new(thd: &mut Thd, name: &str) -> Result<(), Reported> {
    match DictionaryClient::acquire_tablespace(thd, name)? {
        Some(_) => Err(thd.my_error(ER_TABLESPACE_EXISTS, &[name.into()])),
        None => Ok(()),
    }
}

/// Whether the session may ask for another encryption than its own default: `check_table_encryption_admin_access`
fn may_encrypt(thd: &Thd, encrypts: bool) -> bool {
    !GLOBAL.table_encryption_privilege_check.get()
        || encrypts == thd.variables.default_table_encryption
        || thd.security_ctx.has_global_grant("TABLE_ENCRYPTION_ADMIN")
}

fn file(thd: &mut Thd, name: &str, ordinal_position: u32) -> Result<TablespaceFile, Reported> {
    if name.len() > FN_REFLEN {
        return Err(thd.my_error(ER_PATH_LENGTH, &["DATAFILE".into()]));
    }
    Ok(TablespaceFile {
        ordinal_position,
        filename: name.into(),
        ..Default::default()
    })
}

/// What `store` finds by the unique key of `mysql.tablespace_files`
fn check_file_is_new(thd: &mut Thd, name: &str, file: &TablespaceFile) -> Result<(), Reported> {
    let spaces = DictionaryClient::fetch_components(thd, Kind::Tablespace)?;
    let has_it = |space: &Object| match space {
        Object::Tablespace(space) => space.files.iter().any(|f| f.filename == file.filename),
        _ => false,
    };
    match spaces.iter().any(has_it) {
        true => Err(thd.my_error(ER_TABLESPACE_DUP_FILENAME, &[name.into()])),
        false => Ok(()),
    }
}

/// `Sql_cmd_create_tablespace::execute`
fn create(thd: &mut Thd, name: &str, datafile: Option<String>, mut options: Options) -> Result<(), Reported> {
    use TsCommandType::CreateTablespace;
    let statement = "CREATE TABLESPACE";
    let hton = get_stmt_hton(thd, options.engine.as_deref(), name, statement)?;
    validate_tablespace_name(thd, CreateTablespace, name, &*hton)?;
    lock_tablespace_names(thd, &[name])?;
    let default = thd.variables.default_table_encryption;
    let encrypts = options.encryption.as_deref().map_or(default, is_encrypted);
    if !may_encrypt(thd, encrypts) {
        return Err(thd.my_error(ER_CANNOT_SET_TABLESPACE_ENCRYPTION, &[]));
    }
    check_is_new(thd, name)?;
    let mut space = Tablespace {
        name: name.into(),
        engine: hton.name().into(),
        ..Default::default()
    };
    if hton.flags() & HTON_SUPPORTS_TABLE_ENCRYPTION != 0 {
        let default = if encrypts { "Y" } else { "N" };
        let value = options.encryption.as_deref().unwrap_or(default);
        space.options.set("encryption", value);
    } else if encrypts {
        return Err(thd.my_error(ER_CHECK_NOT_IMPLEMENTED, &["ENCRYPTION".into()]));
    }
    if let Some(wrong) = invalid_part(&options.comment) {
        let csname = system_charset_info.csname;
        let args = ["tablespace".into(), name.into(), csname.into(), (&wrong[..]).into()];
        return Err(thd.my_error(ER_COMMENT_CONTAINS_INVALID_STRING, &args));
    }
    let (most, code) = (TABLESPACE_COMMENT_MAXLEN, ER_TOO_LONG_TABLESPACE_COMMENT);
    validate_comment_length(thd, &mut options.comment, most, code, name)?;
    space.comment = String::from_utf8_lossy(&options.comment).into_owned();
    space.engine_attribute = options.engine_attribute.clone().unwrap_or_default();
    // `get_tablespace_filename_ext`
    let datafile = datafile.unwrap_or_else(|| mysql_generate_uuid() + ".ibd");
    space.files = vec![file(thd, &datafile, 1)?];
    space
        .options
        .set("autoextend_size", options.autoextend_size.unwrap_or(0));
    check_file_is_new(thd, name, &space.files[0])?;
    let mut info = options.info(name, CreateTablespace, TsAlterTablespaceType::NotDefined);
    info.data_file_name = Some(datafile);
    store_and_create(thd, &hton, statement, &info, space)
}

/// `Sql_cmd_drop_tablespace::execute`
fn drop_tablespace(thd: &mut Thd, name: &str, options: Options) -> Result<(), Reported> {
    use TsCommandType::DropTablespace;
    lock_tablespace_names(thd, &[name])?;
    let space = acquire(thd, name)?;
    let hton = get_dd_hton(thd, &space, options.engine.as_deref(), "DROP TABLESPACE", false)?;
    validate_tablespace_name(thd, DropTablespace, name, &*hton)?;
    // `Tablespace::is_empty`
    if !DictionaryClient::fetch_tablespace_table_refs(thd, space.id, true).is_empty() {
        return Err(thd.my_error(ER_TABLESPACE_IS_NOT_EMPTY, &[name.into()]));
    }
    let info = options.info(name, DropTablespace, TsAlterTablespaceType::NotDefined);
    alter_tablespace(thd, &hton, "DROP TABLEPSPACE", &info, Some(&space), None)?;
    DictionaryClient::drop(thd, Kind::Tablespace, space.id);
    Ok(())
}

/// The tables in the tablespace and their schemas
fn tables_in(thd: &mut Thd, space: &Tablespace) -> Result<Vec<(Arc<Schema>, String)>, Reported> {
    let mut tables = Vec::new();
    for (schema, table) in DictionaryClient::fetch_tablespace_table_refs(thd, space.id, false) {
        if let Some(Object::Schema(schema)) = DictionaryClient::acquire_by_id(thd, Kind::Schema, schema)? {
            tables.push((schema, table));
        }
    }
    Ok(tables)
}

fn lock_tables(thd: &mut Thd, tables: &[(Arc<Schema>, String)], type_: MdlType) -> Result<(), Reported> {
    let lock =
        |(schema, table): &(Arc<Schema>, String)| table_lock(&schema.name, table, type_, MdlDuration::Transaction);
    MdlContext::acquire_locks(thd, tables.iter().map(lock).collect())
}

/// `set_table_encryption_type`, as far as an engine without a keyring lets it come: nothing of the tables is changed.
fn check_encryption_of_tables(thd: &mut Thd, space: &Tablespace, encrypts: bool) -> Result<(), Reported> {
    if is_encrypted(space.options.get_str("encryption").unwrap_or("N")) == encrypts {
        return Ok(());
    }
    let tables = tables_in(thd, space)?;
    lock_tables(thd, &tables, MdlType::SharedUpgradable)?;
    let differs = |s: &Schema| (s.default_encryption == EnumEncryptionType::Yes) != encrypts;
    if tables.iter().any(|(schema, _)| differs(schema))
        && GLOBAL.table_encryption_privilege_check.get()
        && !thd.security_ctx.has_global_grant("TABLE_ENCRYPTION_ADMIN")
    {
        let code = if encrypts {
            ER_TABLESPACE_CANNOT_BE_ENCRYPTED
        } else {
            ER_TABLESPACE_CANNOT_BE_DECRYPTED
        };
        return Err(thd.my_error(code, &[]));
    }
    Ok(())
}

/// `Sql_cmd_alter_tablespace::execute`
fn alter(thd: &mut Thd, name: &str, options: Options) -> Result<(), Reported> {
    use TsCommandType::AlterTablespace;
    let statement = "ALTER TABLESPACE ... <tablespace_options>";
    let encrypts = options.encryption.as_deref().map(is_encrypted);
    if encrypts.is_some_and(|encrypts| !may_encrypt(thd, encrypts)) {
        return Err(thd.my_error(ER_CANNOT_SET_TABLESPACE_ENCRYPTION, &[]));
    }
    lock_tablespace_names(thd, &[name])?;
    let old = acquire(thd, name)?;
    let mut new = Tablespace::clone(&old);
    let hton = get_dd_hton(thd, &old, options.engine.as_deref(), statement, false)?;
    check_enabled(thd, &hton)?;
    if let (Some(value), Some(encrypts)) = (&options.encryption, encrypts) {
        if hton.flags() & HTON_SUPPORTS_TABLE_ENCRYPTION != 0 {
            new.options.set("encryption", value);
            check_encryption_of_tables(thd, &old, encrypts)?;
        } else if encrypts {
            return Err(thd.my_error(ER_CHECK_NOT_IMPLEMENTED, &["ENCRYPTION".into()]));
        }
    }
    if let Some(attribute) = &options.engine_attribute {
        new.engine_attribute.clone_from(attribute);
    }
    if let Some(size) = options.autoextend_size {
        new.options.set("autoextend_size", size);
    }
    validate_tablespace_name(thd, AlterTablespace, name, &*hton)?;
    let info = options.info(name, AlterTablespace, TsAlterTablespaceType::Options);
    alter_tablespace(thd, &hton, statement, &info, Some(&old), Some(&mut new))?;
    DictionaryClient::update(thd, Arc::new(new));
    Ok(())
}

/// `Sql_cmd_alter_tablespace_add_datafile::execute`, `Sql_cmd_alter_tablespace_drop_datafile::execute`
fn alter_datafile(thd: &mut Thd, name: &str, datafile: String, adds: bool, options: Options) -> Result<(), Reported> {
    use TsCommandType::AlterTablespace;
    lock_tablespace_names(thd, &[name])?;
    let old = acquire(thd, name)?;
    let mut new = Tablespace::clone(&old);
    let (statement, type_) = if adds {
        let position = old.files.len() as u32 + 1;
        new.files.push(file(thd, &datafile, position)?);
        ("ALTER TABLESPACE ... ADD DATAFILE", TsAlterTablespaceType::AddFile)
    } else {
        new.files.retain(|f| f.filename != datafile);
        if new.files.len() == old.files.len() {
            let args = [name.into(), (&datafile).into()];
            return Err(thd.my_error(ER_MISSING_TABLESPACE_FILE, &args));
        }
        ("ALTER TABLESPACE ... DROP DATAFILE", TsAlterTablespaceType::DropFile)
    };
    let hton = get_dd_hton(thd, &old, options.engine.as_deref(), statement, adds)?;
    check_enabled(thd, &hton)?;
    validate_tablespace_name(thd, AlterTablespace, name, &*hton)?;
    let mut info = options.info(name, AlterTablespace, type_);
    info.data_file_name = Some(datafile);
    alter_tablespace(thd, &hton, statement, &info, Some(&old), Some(&mut new))?;
    DictionaryClient::update(thd, Arc::new(new));
    Ok(())
}

/// `Sql_cmd_alter_tablespace_rename::execute`
fn rename(thd: &mut Thd, name: &str, new_name: &str) -> Result<(), Reported> {
    use TsCommandType::*;
    let statement = "ALTER TABLESPACE ... RENAME TO";
    lock_tablespace_names(thd, &[name, new_name])?;
    let old = acquire(thd, name)?;
    check_is_new(thd, new_name)?;
    let mut new = Tablespace::clone(&old);
    new.name = new_name.into();
    let hton = get_dd_hton(thd, &old, None, statement, false)?;
    check_enabled(thd, &hton)?;
    validate_tablespace_name(thd, DropTablespace, name, &*hton)?;
    validate_tablespace_name(thd, CreateTablespace, new_name, &*hton)?;
    let tables = tables_in(thd, &old)?;
    lock_tables(thd, &tables, MdlType::Exclusive)?;
    for (schema, table) in &tables {
        tdc_remove_table(&schema.name, table);
    }
    let info = Options::default().info(name, AlterTablespace, TsAlterTablespaceType::Rename);
    alter_tablespace(thd, &hton, statement, &info, Some(&old), Some(&mut new))?;
    DictionaryClient::update(thd, Arc::new(new));
    Ok(())
}

/// `Sql_cmd_create_undo_tablespace::execute`
fn create_undo(thd: &mut Thd, name: &str, datafile: String, options: Options) -> Result<(), Reported> {
    use TsCommandType::CreateUndoTablespace;
    let hton = get_stmt_hton(thd, options.engine.as_deref(), name, "CREATE UNDO TABLESPACE")?;
    validate_tablespace_name(thd, CreateUndoTablespace, name, &*hton)?;
    lock_tablespace_names(thd, &[name])?;
    check_is_new(thd, name)?;
    let mut space = Tablespace {
        name: name.into(),
        engine: hton.name().into(),
        files: vec![file(thd, &datafile, 1)?],
        ..Default::default()
    };
    if hton.flags() & HTON_SUPPORTS_TABLE_ENCRYPTION != 0 {
        space.options.set("encryption", "N");
    }
    check_file_is_new(thd, name, &space.files[0])?;
    let mut info = options.info(name, CreateUndoTablespace, TsAlterTablespaceType::NotDefined);
    info.data_file_name = Some(datafile);
    let statement = "CREATE UNDO TABLEPSPACE";
    store_and_create(thd, &hton, statement, &info, space)
}

/// `Sql_cmd_alter_undo_tablespace::execute`
fn alter_undo(thd: &mut Thd, name: &str, active: bool, options: Options) -> Result<(), Reported> {
    use TsCommandType::AlterUndoTablespace;
    let hton = get_stmt_hton(thd, options.engine.as_deref(), name, "ALTER UNDO TABLESPACE")?;
    validate_tablespace_name(thd, AlterUndoTablespace, name, &*hton)?;
    lock_tablespace_names(thd, &[name])?;
    let old = acquire(thd, name)?;
    let mut new = Tablespace::clone(&old);
    let type_ = match active {
        true => TsAlterTablespaceType::SetActive,
        false => TsAlterTablespaceType::SetInactive,
    };
    let info = options.info(name, AlterUndoTablespace, type_);
    let statement = "ALTER UNDO TABLEPSPACE";
    alter_tablespace(thd, &hton, statement, &info, Some(&old), Some(&mut new))?;
    DictionaryClient::update(thd, Arc::new(new));
    Ok(())
}

/// `Sql_cmd_drop_undo_tablespace::execute`
fn drop_undo(thd: &mut Thd, name: &str, options: Options) -> Result<(), Reported> {
    use TsCommandType::DropUndoTablespace;
    let hton = get_stmt_hton(thd, options.engine.as_deref(), name, "DROP UNDO TABLESPACE")?;
    validate_tablespace_name(thd, DropUndoTablespace, name, &*hton)?;
    lock_tablespace_names(thd, &[name])?;
    let space = acquire(thd, name)?;
    let info = options.info(name, DropUndoTablespace, TsAlterTablespaceType::NotDefined);
    alter_tablespace(thd, &hton, "DROP UNDO TABLEPSPACE", &info, Some(&space), None)?;
    DictionaryClient::drop(thd, Kind::Tablespace, space.id);
    Ok(())
}

/// `dd_tablespace_get_mdl` without waiting, `dd_tablespace_set_id_and_state`: InnoDB makes an undo tablespace anew while nobody else has its name,
/// and the dictionary gets its new number and state.
pub fn change_undo_space(name: &str, change: &mut dyn FnMut() -> Option<(u32, &'static str)>) -> bool {
    let thd = &mut Thd::from_shared(Arc::new(ThdShared::new_system(error_log::thread_id())));
    thd.system_thread = ThreadType::Background;
    thd.skip_readonly_check = true;
    thd.set_time();
    let changed = change_undo_space_low(thd, name, change).unwrap_or(false);
    if !changed {
        DictionaryClient::rollback_modified_objects(thd);
    }
    MdlContext::release_transactional_locks(thd);
    ha_close_connection(thd);
    changed
}

fn change_undo_space_low(
    thd: &mut Thd,
    name: &str,
    change: &mut dyn FnMut() -> Option<(u32, &'static str)>,
) -> Result<bool, Reported> {
    let backup = MdlRequest::new(
        Namespace::BackupLock,
        "",
        "",
        MdlType::IntentionExclusive,
        MdlDuration::Transaction,
    );
    let own = MdlRequest::new(
        Namespace::Tablespace,
        "",
        name,
        MdlType::Exclusive,
        MdlDuration::Transaction,
    );
    if !MdlContext::try_acquire_lock(thd, &backup)? || !MdlContext::try_acquire_lock(thd, &own)? {
        return Ok(false);
    }
    let Some((id, state)) = change() else { return Ok(false) };
    let mut space = Tablespace::clone(&*acquire(thd, name)?);
    space.se_private_data.set("id", id);
    space.se_private_data.set("state", state);
    DictionaryClient::update(thd, Arc::new(space));
    DictionaryClient::commit_modified_objects(thd)?;
    Ok(true)
}

/// `Sql_cmd_logfile_group::execute`
fn logfile_group(thd: &mut Thd, name: &str, command: TsCommandType, options: Options) -> Result<(), Reported> {
    let statement = "CREATE/ALTER/DROP LOGFILE GROUP";
    let hton = get_stmt_hton(thd, options.engine.as_deref(), name, statement)?;
    lock_tablespace_names(thd, &[name])?;
    let info = options.info(name, command, TsAlterTablespaceType::NotDefined);
    alter_tablespace(thd, &hton, statement, &info, None, None)
}

/// The statements about tablespaces. The log hears nothing of those about undo logs.
pub fn execute(thd: &mut Thd, statement: TablespaceStatement) -> Result<(), Reported> {
    use TablespaceStatement::*;
    check_global_access(thd, CREATE_TABLESPACE_ACL)?;
    if matches!(statement, CreateUndo { .. } | AlterUndo { .. } | DropUndo { .. }) {
        statement_log::is_not_logged(thd);
    }
    let done = match statement {
        Create {
            name,
            datafile,
            options,
            ..
        } => create(thd, &text(&name), datafile.as_ref().map(text), Options::of(options)),
        AlterAddDatafile {
            name,
            datafile,
            options,
        } => alter_datafile(thd, &text(&name), text(&datafile), true, Options::of(options)),
        AlterDropDatafile {
            name,
            datafile,
            options,
        } => alter_datafile(thd, &text(&name), text(&datafile), false, Options::of(options)),
        AlterRename { name, new_name } => rename(thd, &text(&name), &text(&new_name)),
        Alter { name, options } => alter(thd, &text(&name), Options::of(options)),
        Drop { name, options } => drop_tablespace(thd, &text(&name), Options::of(options)),
        CreateUndo {
            name,
            datafile,
            options,
        } => create_undo(thd, &text(&name), text(&datafile), Options::of(options)),
        AlterUndo { name, active, options } => alter_undo(thd, &text(&name), active, Options::of(options)),
        DropUndo { name, options } => drop_undo(thd, &text(&name), Options::of(options)),
        CreateLogfileGroup { name, options, .. } => {
            let command = TsCommandType::CreateLogfileGroup;
            logfile_group(thd, &text(&name), command, Options::of(options))
        }
        AlterLogfileGroup { name, options, .. } => {
            let command = TsCommandType::AlterLogfileGroup;
            logfile_group(thd, &text(&name), command, Options::of(options))
        }
        DropLogfileGroup { name, options } => {
            let command = TsCommandType::DropLogfileGroup;
            logfile_group(thd, &text(&name), command, Options::of(options))
        }
    };
    end_statement(thd, done)
}
