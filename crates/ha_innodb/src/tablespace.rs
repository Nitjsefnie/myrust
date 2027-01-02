// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/handler/ha_innodb.cc (validate_create_tablespace_info, innobase_alter_tablespace and the functions it
// calls).

//! Tablespaces that tables share: made, altered and dropped by statements of their own.

use crate::create_info::{Directories, real_path, undo_directory};
use crate::ddl;
use crate::ha_innodb::convert_error;
use crate::hton::{dd_write_tablespace, new_space_id, open_tablespace, validate_autoextend_size_value};
use dd::cache::Object;
use dd::{DictionaryClient, Kind, Tablespace};
use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, WARNING_LEVEL, log_err, log_message};
use errors::*;
use handler::*;
use innodb::db0err::*;
use innodb::dict0crea::dict_build_tablespace;
use innodb::fil0fil::*;
use innodb::fsp0types::*;
use innodb::srv0srv::*;
use innodb::srv0start::DICT_SPACE_NAME;
use innodb::trx0purge::srv_purge_rseg_truncate_frequency;
use innodb::trx0sys::undo_id2num;
use innodb::undo::undo_space_state::*;
use innodb::undo::*;
use innodb::univ::*;
use session::status_vars::register_status;
use session::sys_vars::Value;
use session::sys_vars_hooks::register_update;
use session::{GLOBAL, Thd, ThdShared};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

fn say(thd: &mut Thd, code: u32, text: &str) {
    let _ = thd.my_message(code, text.as_bytes().to_vec());
}

/// `fsp_is_undo_tablespace` of a tablespace that has a name of its own
pub(crate) fn is_undo(id: space_id_t) -> bool {
    id != TRX_SYS_SPACE && fsp_is_undo_tablespace(id)
}

/// `Encryption::validate`
fn is_encryption_valid(option: &str) -> bool {
    matches!(option, "" | "y" | "Y" | "n" | "N")
}

/// What is wrong with the file of a new tablespace, all of it told
fn validate_data_file(thd: &mut Thd, name: &str, file: &str, suffix: &str) -> HaResult<()> {
    let mut wrong = false;
    let mut tell = |thd: &mut Thd, text: &str| {
        say(thd, ER_WRONG_FILE_NAME, text);
        wrong = true;
    };
    let is_undo = suffix == ".ibu";
    let mut path = file.replace('\\', "/");
    if path != file {
        log_err!(WARNING_LEVEL, ER_IB_MSG_568, &path);
    }
    if is_undo && path.contains('/') && !path.starts_with('/') {
        tell(
            thd,
            "The ADD DATAFILE filepath for an UNDO TABLESPACE cannot be a relative path.",
        );
    }
    let (known, datadir) = (Directories::new(), Path::new("."));
    if is_undo && !path.contains('/') && undo_directory().is_some_and(|dir| real_path(&dir) != real_path(datadir)) {
        path = undo_spaces().file_name(&path);
    }
    // `is_circular`
    let first = path.find(|c| c != '/' && c != '.').unwrap_or(path.len());
    let up = path[first..].find("/../").map(|at| &path[..first + at]);
    if up.is_some_and(|up| !Path::new(up).is_symlink()) {
        tell(
            thd,
            "The ADD DATAFILE filepath cannot contain circular directory references.",
        );
    }
    let (dir, base) = path
        .rsplit_once('/')
        .map_or((".", &path[..]), |(dir, base)| (dir, base));
    if base.len() <= 4 {
        tell(thd, "The ADD DATAFILE filepath does not have a proper filename.");
    }
    if !base.ends_with(suffix) {
        tell(thd, &format!("The ADD DATAFILE filepath must end with '{suffix}'."));
    }
    if path.contains(':') {
        let _ = thd.my_error(ER_WRONG_FILE_NAME, &[(&path).into()]);
        say(thd, ER_WRONG_FILE_NAME, "Invalid use of ':'.");
        return Err(HaError::WRONG_FILE_NAME);
    }
    if !path.is_empty() && fil_system().path(&path).symlink_metadata().is_ok() {
        tell(thd, "The ADD DATAFILE filepath already exists.");
    }
    let dir = Path::new(if dir.is_empty() { "/" } else { dir });
    if !dir.is_dir() {
        log_err!(ERROR_LEVEL, ER_IB_MSG_WRONG_TABLESPACE_DIR, name);
        tell(thd, "The directory does not exist or is incorrect.");
    }
    let dir = real_path(dir);
    let in_datadir = dir.starts_with(&known.datadir);
    let location = if is_undo {
        "The UNDO DATAFILE location must be in a known directory."
    } else {
        "The DATAFILE location must be in a known directory."
    };
    for (is_wrong, text) in [
        (
            !is_undo && known.is_undo(&dir),
            "The DATAFILE location cannot be the undo directory.",
        ),
        (
            !is_undo && in_datadir && dir != known.datadir,
            "The DATAFILE location cannot be under the datadir.",
        ),
        (!in_datadir && !known.has(&dir), location),
    ] {
        if is_wrong {
            tell(thd, text);
            log_err!(ERROR_LEVEL, ER_IB_MSG_INVALID_LOCATION_FOR_TABLESPACE, name, text);
        }
    }
    if wrong { Err(HaError::WRONG_FILE_NAME) } else { Ok(()) }
}

/// `validate_create_tablespace_info` for a tablespace that tables share
fn validate_create_tablespace_info(thd: &mut Thd, info: &StAlterTablespace, file: &str) -> HaResult<()> {
    let is_undo = info.ts_cmd_type == TsCommandType::CreateUndoTablespace;
    let (size, page_size) = (info.file_block_size, srv_page_size() as u64);
    let text = match () {
        () if size == 0 || is_undo => None,
        () if !size.is_power_of_two() || !(1024..=65536).contains(&size) => {
            Some(format!("InnoDB does not support FILE_BLOCK_SIZE={size}"))
        }
        () if size > page_size => Some(format!(
            "InnoDB: Cannot create a tablespace with FILE_BLOCK_SIZE={size} because INNODB_PAGE_SIZE={page_size}."
        )),
        () if srv_page_size() > UNIV_PAGE_SIZE_ORIG && size != page_size => {
            Some("InnoDB: Cannot create a COMPRESSED tablespace when innodb_page_size > 16k.".into())
        }
        () => None,
    };
    if let Some(text) = &text {
        say(thd, ER_ILLEGAL_HA_CREATE_OPTION, text);
    }
    let extends = info.autoextend_size.filter(|&size| size > 0);
    let extends_badly = extends.is_some_and(|size| validate_autoextend_size_value(thd, size).is_err());
    validate_data_file(thd, &info.name, file, if is_undo { ".ibu" } else { ".ibd" })?;
    if text.is_some() || extends_badly {
        return Err(HaError::WRONG_CREATE_OPTION);
    }
    Ok(())
}

/// `innodb_create_tablespace`
fn create(thd: &mut Thd, info: &StAlterTablespace, new: &mut Tablespace) -> HaResult<()> {
    let file = info.data_file_name.as_deref().unwrap_or_default();
    validate_create_tablespace_info(thd, info, file)?;
    let encryption = new.options.get_str("encryption").unwrap_or_default();
    if !is_encryption_valid(encryption) {
        let _ = thd.my_error(ER_INVALID_ENCRYPTION_OPTION, &[]);
        return Err(HaError::UNSUPPORTED);
    }
    if encryption.eq_ignore_ascii_case("y") {
        // There is no keyring.
        let _ = thd.my_error(ER_CANNOT_FIND_KEY_IN_KEYRING, &[]);
        return Err(HaError::UNSUPPORTED);
    }
    if !matches!(info.file_block_size, 0) && info.file_block_size != srv_page_size() as u64 {
        // shortcut: pages are not compressed, which ROW_FORMAT=COMPRESSED needs as well.
        let what = "FILE_BLOCK_SIZE below innodb_page_size";
        let _ = thd.my_error(ER_NOT_SUPPORTED_YET, &[what.into()]);
        return Err(HaError::UNSUPPORTED);
    }
    let page_size = page_size_t::uncompressed(srv_page_size());
    let flags = fsp_flags_init(page_size, false, false, true, false, false) | FSP_FLAGS_MASK_SDI;
    let extend = info.autoextend_size.unwrap_or(0);
    let path = file.replace('\\', "/");
    let made = new_space_id().and_then(|space| {
        ddl::write_delete_space_log(thd, space, &path)?;
        dict_build_tablespace(space, &info.name, &path, flags, extend)?;
        Ok(space)
    });
    let space = made.map_err(convert_error)?;
    dd_write_tablespace(&mut new.se_private_data, space, flags, "normal");
    Ok(())
}

/// The number of a tablespace and whether its file is there, which is opened
fn open(space: &Tablespace) -> HaResult<(space_id_t, bool)> {
    let id = space.se_private_data.get("id").ok_or(HaError::TABLESPACE_MISSING)?;
    let file = space.files.first().map_or("", |f| &f.filename);
    Ok((id, open_tablespace(id, file, Some(space)).is_ok()))
}

/// `innodb_alter_tablespace`
fn alter(thd: &mut Thd, info: &StAlterTablespace, old: &Tablespace, new: &Tablespace) -> HaResult<()> {
    use TsAlterTablespaceType::*;
    if !matches!(info.ts_alter_tablespace_type, Rename | Options) {
        return Err(HA_ADMIN_NOT_IMPLEMENTED);
    }
    let (id, true) = open(old)? else {
        return Err(HaError::TABLESPACE_MISSING);
    };
    if is_undo(id) {
        let text = format!(
            "Cannot ALTER TABLESPACE `{}` because it is an undo tablespace.  Please use ALTER UNDO TABLESPACE.",
            info.name
        );
        say(thd, ER_WRONG_TABLESPACE_NAME, &text);
        return Err(HaError::NOT_ALLOWED_COMMAND);
    }
    if info.ts_alter_tablespace_type == Options {
        if info.encryption {
            // `innobase_alter_encrypt_tablespace`: without a keyring it goes no further, whatever is asked for.
            let _ = thd.my_error(ER_CANNOT_FIND_KEY_IN_KEYRING, &[]);
            return Err(HaError::GENERIC);
        }
        if let Some(size) = info.autoextend_size {
            if size > 0 && validate_autoextend_size_value(thd, size).is_err() {
                // MySQL takes the number of the message for one of the engine.
                let code = thd.da().error().map_or(0, |e| e.mysql_errno);
                return Err(HaError(code as i32));
            }
            fil_set_autoextend_size(id, size);
        }
        return Ok(());
    }
    if old.name.eq_ignore_ascii_case(DICT_SPACE_NAME) {
        say(
            thd,
            ER_WRONG_TABLESPACE_NAME,
            "InnoDB: `mysql` is a reserved tablespace name.",
        );
        return Err(HaError::WRONG_CREATE_OPTION);
    }
    fil_rename_tablespace_by_id(id, &new.name);
    Ok(())
}

/// `innodb_drop_tablespace`
fn drop(thd: &mut Thd, info: &StAlterTablespace, old: &Tablespace) -> HaResult<()> {
    let (id, is_there) = open(old)?;
    if is_undo(id) {
        let text = format!(
            "Cannot DROP TABLESPACE `{}` because it is an undo tablespace.  Please use DROP UNDO TABLESPACE.",
            info.name
        );
        say(thd, ER_WRONG_TABLESPACE_NAME, &text);
        return Err(HaError::NOT_ALLOWED_COMMAND);
    }
    if is_there {
        let path = fil_space_get(id).map(|space| space.path());
        ddl::drop_space_log(thd, id, path.unwrap_or_default());
    }
    Ok(())
}

/// The number of an undo tablespace among them
fn undo_num(thd: &mut Thd, info: &StAlterTablespace, old: &Tablespace, command: &str) -> HaResult<u8> {
    let id = old
        .se_private_data
        .get::<space_id_t>("id")
        .ok_or(HaError::TABLESPACE_MISSING)?;
    if is_undo(id) {
        return Ok(undo_id2num(id));
    }
    let text = format!(
        "Cannot {command} UNDO TABLESPACE `{}` because it is a general tablespace.  Please use {command} TABLESPACE.",
        info.name
    );
    say(thd, ER_WRONG_TABLESPACE_NAME, &text);
    Err(HaError::NOT_ALLOWED_COMMAND)
}

/// `innodb_create_undo_tablespace`
fn create_undo(thd: &mut Thd, info: &StAlterTablespace, new: &mut Tablespace) -> HaResult<()> {
    let file = info.data_file_name.as_deref().unwrap_or_default();
    validate_create_tablespace_info(thd, info, file)?;
    let made = undo_spaces()
        .create(&info.name, &file.replace('\\', "/"))
        .map_err(convert_error)?;
    let Some(id) = made else {
        let most = (FSP_MAX_UNDO_TABLESPACES as u32).into();
        let args = [(&info.name).into(), file.into(), most];
        log_message(ERROR_LEVEL, ER_IB_MSG_MAX_UNDO_SPACES_REACHED, "InnoDB", &args);
        return Err(HaError::TABLESPACE_EXISTS);
    };
    dd_write_tablespace(&mut new.se_private_data, id, 0, ACTIVE.dd_state());
    log_err!(INFORMATION_LEVEL, ER_IB_MSG_CREATED_UNDO_SPACE, &info.name);
    Ok(())
}

/// `innodb_alter_undo_tablespace`
fn alter_undo(thd: &mut Thd, info: &StAlterTablespace, old: &Tablespace, new: &mut Tablespace) -> HaResult<()> {
    let num = undo_num(thd, info, old, "ALTER")?;
    if undo_spaces().num2id(num).is_none() {
        return Err(HaError::TABLESPACE_MISSING);
    }
    let was = old.se_private_data.get_str("state").unwrap_or_default();
    // The purge thread may have given it another number since.
    let state = match info.ts_alter_tablespace_type {
        TsAlterTablespaceType::SetActive => {
            undo_spaces().alter_active(num);
            ACTIVE
        }
        TsAlterTablespaceType::SetInactive => match undo_spaces().alter_inactive(num, was == EMPTY.dd_state()) {
            Ok(true) => INACTIVE_EXPLICIT,
            Ok(false) => return Ok(()),
            Err(name) => {
                let text = format!(
                    "Cannot set {name} inactive since there would be less than 2 undo tablespaces left active."
                );
                say(thd, ER_DISALLOWED_OPERATION, &text);
                return Err(HaError::NOT_ALLOWED_COMMAND);
            }
        },
        _ => return Err(HA_ADMIN_NOT_IMPLEMENTED),
    };
    new.se_private_data.set("state", state.dd_state());
    Ok(())
}

/// `innodb_drop_undo_tablespace`
fn drop_undo(thd: &mut Thd, info: &StAlterTablespace, old: &Tablespace) -> HaResult<()> {
    let num = undo_num(thd, info, old, "DROP")?;
    let id = undo_spaces().num2id(num);
    match undo_spaces().drop_space(num) {
        Ok(None) => return Ok(()),
        Ok(Some(path)) => ddl::drop_space_log(thd, id.ok_or(HaError::TABLESPACE_MISSING)?, path),
        Err((name, why)) => {
            let why = match why {
                not_droppable::Implicit => "it was not created explicitly.".into(),
                not_droppable::Active => {
                    format!("it is active. Please do: ALTER UNDO TABLESPACE {name} SET INACTIVE;")
                }
                not_droppable::NotYetEmpty => "it is still being truncated. Please try again later.".into(),
            };
            let text = format!("Cannot drop undo tablespace '{name}' because {why}");
            log_err!(ERROR_LEVEL, ER_LOG_PRINTF_MSG, &text);
            return Err(HaError::TABLESPACE_IS_NOT_EMPTY);
        }
    }
    log_err!(INFORMATION_LEVEL, ER_IB_MSG_DROPPED_UNDO_SPACE, &info.name);
    Ok(())
}

/// `Validate_files::check` of the undo tablespaces: they get the names and states that the dictionary has.
pub(crate) fn boot_undo_tablespaces() -> DbResult<()> {
    let thd = &mut Thd::from_shared(Arc::new(ThdShared::new_system(error_log::thread_id())));
    let spaces = DictionaryClient::fetch_components(thd, Kind::Tablespace).map_err(|_| dberr_t::DB_ERROR)?;
    for space in spaces {
        let Object::Tablespace(space) = space else { continue };
        let id = space.se_private_data.get("id").filter(|&id| is_undo(id));
        let (Some(id), Some(file)) = (id, space.files.first()) else {
            continue;
        };
        let state = match space.se_private_data.get_str("state") {
            Some("inactive") => INACTIVE_EXPLICIT,
            Some("empty") => EMPTY,
            _ => ACTIVE,
        };
        if undo_spaces().apply_dd(id, &space.name, &file.filename, state).is_err() {
            let args = [(&space.name).into(), (&file.filename).into()];
            log_message(ERROR_LEVEL, ER_IB_MSG_CANNOT_FIND_DD_UNDO_SPACE, "InnoDB", &args);
        }
    }
    Ok(())
}

/// `innodb_rollback_segments` shows what is in use, where no more could be made.
pub(crate) fn show_rollback_segments() {
    GLOBAL
        .innodb_rollback_segments
        .set(srv_rollback_segments.load(Relaxed) as u64);
}

/// The variables and the status variables about undo tablespaces
pub(crate) fn init_undo_variables() {
    fn read() {
        srv_undo_log_truncate.store(GLOBAL.innodb_undo_log_truncate.get(), Relaxed);
        srv_max_undo_tablespace_size.store(GLOBAL.innodb_max_undo_log_size.get(), Relaxed);
        let frequency = GLOBAL.innodb_purge_rseg_truncate_frequency.get();
        srv_purge_rseg_truncate_frequency.store(frequency, Relaxed);
    }
    read();
    for name in [
        "innodb_undo_log_truncate",
        "innodb_max_undo_log_size",
        "innodb_purge_rseg_truncate_frequency",
    ] {
        register_update(name, |_, _, _| {
            read();
            Ok(())
        });
    }
    register_update("innodb_rollback_segments_update", |_, _, _| {
        let target = GLOBAL.innodb_rollback_segments.get();
        if target as usize == srv_rollback_segments.load(Relaxed) {
            return Ok(());
        }
        if srv_read_only_mode() || srv_force_recovery() > 0 {
            let (code, why) = match srv_read_only_mode() {
                true => (ER_IB_MSG_578, "in read-only mode"),
                false => (ER_IB_MSG_579, "in innodb_force_recovery > 0"),
            };
            let text = format!("Cannot set innodb_rollback_segments to {target} when {why}");
            log_message(WARNING_LEVEL, code, "InnoDB", &[(&text).into()]);
            show_rollback_segments();
            return Ok(());
        }
        if undo_spaces().adjust_rollback_segments(target as usize).is_err() {
            let text = format!("Failed to set innodb_rollback_segments to {target}");
            log_message(WARNING_LEVEL, ER_IB_MSG_580, "InnoDB", &[(&text).into()]);
            show_rollback_segments();
        }
        Ok(())
    });
    register_status("Innodb_redo_log_read_only", |_| on_off(srv_read_only_mode()));
    // ALTER INSTANCE DISABLE INNODB REDO_LOG is not there.
    register_status("Innodb_redo_log_enabled", |_| on_off(true));
    register_status("Innodb_undo_tablespaces_implicit", |_| {
        Value::Uint(FSP_IMPLICIT_UNDO_TABLESPACES as u64)
    });
    register_status("Innodb_undo_tablespaces_total", |_| {
        Value::Uint(undo_spaces().all().len() as u64)
    });
    register_status("Innodb_undo_tablespaces_explicit", |_| {
        Value::Uint((undo_spaces().all().len() - FSP_IMPLICIT_UNDO_TABLESPACES) as u64)
    });
    register_status("Innodb_undo_tablespaces_active", |_| {
        let all = undo_spaces().all();
        Value::Uint(all.iter().filter(|space| space.3 == ACTIVE).count() as u64)
    });
}

/// A `SHOW_BOOL`
fn on_off(on: bool) -> Value {
    let text: &[u8] = if on { b"ON" } else { b"OFF" };
    Value::Str(text.into())
}

/// `innobase_alter_tablespace`
pub(crate) fn alter_tablespace(
    thd: &mut Thd,
    info: &StAlterTablespace,
    old: Option<&Tablespace>,
    new: Option<&mut Tablespace>,
) -> HaResult<()> {
    use TsCommandType::*;
    let done = match (info.ts_cmd_type, old, new) {
        _ if srv_read_only_mode() || srv_force_recovery() > 0 => {
            let mode = if srv_read_only_mode() {
                "read_only"
            } else {
                "force_recovery"
            };
            let text = format!("Changes to undo tablespaces are not allowed in {mode} mode");
            say(thd, ER_INNODB_READ_ONLY, &text);
            Err(HaError::INNODB_READ_ONLY)
        }
        (CreateTablespace, _, Some(new)) => create(thd, info, new),
        (AlterTablespace, Some(old), Some(new)) => alter(thd, info, old, new),
        (DropTablespace, Some(old), _) => drop(thd, info, old),
        (CreateUndoTablespace, _, Some(new)) => create_undo(thd, info, new),
        (AlterUndoTablespace, Some(old), Some(new)) => alter_undo(thd, info, old, new),
        (DropUndoTablespace, Some(old), _) => drop_undo(thd, info, old),
        _ => Err(HA_ADMIN_NOT_IMPLEMENTED),
    };
    done.inspect_err(|_| {
        let (code, subject) = match info.ts_cmd_type {
            CreateTablespace => (ER_CREATE_FILEGROUP_FAILED, "TABLESPACE"),
            AlterTablespace => (ER_ALTER_FILEGROUP_FAILED, "TABLESPACE"),
            DropTablespace => (ER_DROP_FILEGROUP_FAILED, "TABLESPACE"),
            CreateUndoTablespace => (ER_CREATE_FILEGROUP_FAILED, "UNDO TABLESPACE"),
            AlterUndoTablespace => (ER_ALTER_FILEGROUP_FAILED, "UNDO TABLESPACE"),
            DropUndoTablespace => (ER_DROP_FILEGROUP_FAILED, "UNDO TABLESPACE"),
            CreateLogfileGroup | AlterLogfileGroup | DropLogfileGroup => {
                let args = ["LOGFILE GROUP".into(), "by InnoDB".into()];
                let _ = thd.my_error(ER_FEATURE_UNSUPPORTED, &args);
                return;
            }
        };
        let _ = thd.my_error(code, &[(&format!("{subject} {}", info.name)).into()]);
    })
}
