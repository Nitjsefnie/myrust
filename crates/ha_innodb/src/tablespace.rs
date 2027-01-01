// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/handler/ha_innodb.cc (innobase_alter_tablespace and the functions it calls).

//! The statements about tablespaces, as InnoDB does them.

use crate::create_table_info::*;
use crate::ddl;
use crate::ha_innodb::convert_error;
use dd::{Properties, Tablespace};
use errors::*;
use handler::*;
use innodb::db0err::*;
use innodb::dict0boot::*;
use innodb::dict0crea::*;
use innodb::fil0fil::*;
use innodb::fil0path::*;
use innodb::fsp0fsp::*;
use innodb::fsp0types::*;
use innodb::srv0start::DICT_SPACE_NAME;
use innodb::univ::*;
use session::Thd;

/// `validate_tablespace_name`: what InnoDB keeps for itself
pub(crate) fn is_valid_tablespace_name(thd: &mut Thd, command: TsCommand, name: &str) -> bool {
    let mut wrong = None;
    if let Some(rest) = name.strip_prefix("innodb_") {
        let by_default = matches!(rest, "undo_001" | "undo_002");
        let is_reserved = [FILE_PER_TABLE_NAME, SYS_SPACE_NAME, TEMP_SPACE_NAME].contains(&name);
        wrong = match command {
            // CREATE and ALTER TABLE may put a table there.
            TsCommand::NotDefined if is_reserved => None,
            _ if is_reserved => Some(format!("InnoDB: `{name}` is a reserved tablespace name.")),
            TsCommand::AlterUndoTablespaceSetActive | TsCommand::AlterUndoTablespaceSetInactive => None,
            TsCommand::DropUndoTablespace if !by_default => None,
            _ => Some("InnoDB: Tablespace names starting with `innodb_` are reserved.".into()),
        };
    } else if name == DICT_SPACE_NAME && matches!(command, TsCommand::CreateTablespace | TsCommand::DropTablespace) {
        wrong = Some("InnoDB: `mysql` is a reserved tablespace name.".into());
    }
    let slash = name
        .contains('/')
        .then(|| "InnoDB: A general tablespace name cannot contain '/'.".to_owned());
    let all: Vec<String> = wrong.into_iter().chain(slash).collect();
    all.iter()
        .for_each(|text| printf_error(thd, ER_WRONG_TABLESPACE_NAME, text));
    all.is_empty()
}

/// `validate_create_tablespace_info`
fn validate_create(thd: &mut Thd, info: &AlterTablespace, file: &str) -> HaResult<()> {
    let is_undo = info.command == TsCommand::CreateUndoTablespace;
    let mut error = None;
    let name = &info.tablespace_name;
    if fil_space_get_by_name(name).is_some() {
        let text = format!("InnoDB: A tablespace named `{name}` already exists.");
        printf_error(thd, ER_TABLESPACE_EXISTS, &text);
        error = Some(HaError::TABLESPACE_EXISTS);
    }
    let size = info.file_block_size;
    if !is_undo && size != 0 {
        let page_size = srv_page_size() as u64;
        let max = UNIV_PAGE_SIZE_MAX as u64;
        let wrong = match () {
            () if !size.is_power_of_two() || size < UNIV_ZIP_SIZE_MIN as u64 || size > max => {
                format!("InnoDB does not support FILE_BLOCK_SIZE={size}")
            }
            () if size > page_size => format!(
                "InnoDB: Cannot create a tablespace with FILE_BLOCK_SIZE={size} because INNODB_PAGE_SIZE={page_size}."
            ),
            () if page_size > UNIV_PAGE_SIZE_DEF as u64 && size != page_size => {
                "InnoDB: Cannot create a COMPRESSED tablespace when innodb_page_size > 16k.".into()
            }
            () => String::new(),
        };
        if !wrong.is_empty() {
            printf_error(thd, ER_ILLEGAL_HA_CREATE_OPTION, &wrong);
            error = Some(HaError::WRONG_CREATE_OPTION);
        }
    }
    if let Some(size) = info.autoextend_size.filter(|s| *s > 0)
        && !validate_autoextend_size_value(thd, size)
    {
        error = Some(HaError::WRONG_CREATE_OPTION);
    }
    let mut wrong = |text: &str| {
        printf_error(thd, ER_WRONG_FILE_NAME, text);
        error = Some(HaError::WRONG_FILE_NAME);
    };
    if is_undo && fil_path_is_relative(file) {
        wrong("The ADD DATAFILE filepath for an UNDO TABLESPACE cannot be a relative path.");
    }
    let file = match is_undo && !file.contains('/') {
        true => fil_system().undo_dir().trim_end_matches('/').to_owned() + "/" + file,
        false => fil_path_normalize(file),
    };
    if fil_path_is_circular(&file) {
        wrong("The ADD DATAFILE filepath cannot contain circular directory references.");
    }
    let dir = fil_path_dirname(&file);
    let base = file.rsplit('/').next().unwrap_or_default();
    if base.len() <= 4 {
        wrong("The ADD DATAFILE filepath does not have a proper filename.");
    }
    let suffix = if is_undo { ".ibu" } else { ".ibd" };
    if !base.ends_with(suffix) {
        wrong(&format!("The ADD DATAFILE filepath must end with '{suffix}'."));
    }
    if file.contains(':') {
        let _ = thd.my_error(ER_WRONG_FILE_NAME, &[(&file).into()]);
        printf_error(thd, ER_WRONG_FILE_NAME, "Invalid use of ':'.");
        return Err(HaError::WRONG_FILE_NAME);
    }
    if fil_system().path(&file).exists() {
        wrong("The ADD DATAFILE filepath already exists.");
    }
    if !fil_path_is_directory(dir) {
        wrong("The directory does not exist or is incorrect.");
    }
    if !is_undo {
        let undo = fil_system().undo_dir_if_unique();
        if undo.is_some_and(|u| fil_path_is_same_as(u, dir) || fil_path_is_ancestor(u, dir)) {
            wrong("The DATAFILE location cannot be the undo directory.");
        }
        if fil_path_is_ancestor("./", dir) {
            wrong("The DATAFILE location cannot be under the datadir.");
        }
    }
    let in_datadir = fil_path_is_ancestor("./", dir) || fil_path_is_same_as("./", dir);
    if !in_datadir && !fil_path_is_known(dir) {
        let undo = if is_undo { "UNDO " } else { "" };
        wrong(&format!("The {undo}DATAFILE location must be in a known directory."));
    }
    error.map_or(Ok(()), Err)
}

/// `dd_write_tablespace`
pub(crate) fn dd_write_tablespace(p: &mut Properties, id: space_id_t, flags: u32, state: &str) {
    p.set("flags", flags);
    p.set("id", id);
    p.set("server_version", dd::sdi::MYSQL_VERSION_ID);
    p.set("space_version", 1);
    p.set("state", state);
}

/// The next number of a tablespace that is none of the server's own
pub(crate) fn new_space_id() -> DbResult<space_id_t> {
    let known = fil_space_ids().into_iter().chain(fil_system().scanned_ids());
    let used = known.filter(|&id| id < DICT_MIN_UNDO_SPACE_ID).max().unwrap_or(0);
    dict_hdr_get_new_space_id(used)
}

/// `innodb_create_tablespace`
fn create(thd: &mut Thd, info: &AlterTablespace, dd_space: &mut Tablespace) -> HaResult<()> {
    let file = info.data_file_name.as_deref().unwrap_or_default();
    validate_create(thd, info, file)?;
    let physical = match info.file_block_size as usize {
        0 => srv_page_size(),
        size => size,
    };
    let page_size = page_size_t {
        physical,
        logical: srv_page_size(),
        is_compressed: physical != srv_page_size(),
    };
    match dd_space.options.get_str("encryption") {
        Some(e) if !encryption_is_none(e.as_bytes()) => {
            let code = match e.eq_ignore_ascii_case("y") {
                true => ER_CANNOT_FIND_KEY_IN_KEYRING,
                false => ER_INVALID_ENCRYPTION_OPTION,
            };
            let _ = thd.my_error(code, &[]);
            return Err(convert_error(dberr_t::DB_UNSUPPORTED));
        }
        _ => (),
    }
    let flags = fsp_flags_init(page_size, page_size.is_compressed, false, true, false, false) | FSP_FLAGS_MASK_SDI;
    let path = fil_path_of_datafile(file);
    let id = new_space_id().map_err(convert_error)?;
    let path_in_log = if path.starts_with('/') {
        path.clone()
    } else {
        format!("./{path}")
    };
    ddl::write_delete_space_log(thd, id, &path_in_log).map_err(convert_error)?;
    let size = info.autoextend_size.unwrap_or(0);
    dict_build_tablespace(id, &info.tablespace_name, &path_in_log, flags, size).map_err(convert_error)?;
    dd_write_tablespace(&mut dd_space.se_private_data, id, flags, "normal");
    Ok(())
}

fn space_id_of(dd_space: &Tablespace) -> HaResult<space_id_t> {
    let id = dd_space.se_private_data.get("id");
    id.filter(|id| *id != SPACE_UNKNOWN).ok_or(HaError::TABLESPACE_MISSING)
}

pub(crate) fn is_undo(id: space_id_t) -> bool {
    id != TRX_SYS_SPACE && fsp_is_undo_tablespace(id)
}

/// `innodb_alter_tablespace`
fn alter(thd: &mut Thd, info: &AlterTablespace, old: &Tablespace, new: &Tablespace) -> HaResult<()> {
    let id = space_id_of(old)?;
    let space = fil_space_get(id).ok_or(HaError::TABLESPACE_MISSING)?;
    let name = &info.tablespace_name;
    if is_undo(id) {
        let text = format!(
            "Cannot ALTER TABLESPACE `{name}` because it is an undo tablespace.  Please use ALTER UNDO TABLESPACE."
        );
        printf_error(thd, ER_WRONG_TABLESPACE_NAME, &text);
        return Err(HaError::NOT_ALLOWED_COMMAND);
    }
    if info.command == TsCommand::AlterTablespaceOptions {
        if let Some(e) = &info.encryption {
            let is_encrypted = old
                .options
                .get_str("encryption")
                .is_some_and(|e| !encryption_is_none(e.as_bytes()));
            if is_encrypted == encryption_is_none(e.as_bytes()) {
                let _ = thd.my_error(ER_CANNOT_FIND_KEY_IN_KEYRING, &[]);
                return Err(convert_error(dberr_t::DB_ERROR));
            }
        }
        if let Some(size) = info.autoextend_size {
            if size > 0 && !validate_autoextend_size_value(thd, size) {
                // The engine gives the number of the error back.
                let code = match size % (4 << 20) {
                    0 => ER_INNODB_AUTOEXTEND_SIZE_OUT_OF_RANGE,
                    _ => ER_INNODB_INVALID_AUTOEXTEND_SIZE_VALUE,
                };
                return Err(HaError(code as i32));
            }
            space
                .autoextend_size_in_bytes
                .store(size, std::sync::atomic::Ordering::Relaxed);
        }
        return Ok(());
    }
    if old.name.eq_ignore_ascii_case(DICT_SPACE_NAME) {
        let text = "InnoDB: `mysql` is a reserved tablespace name.";
        printf_error(thd, ER_WRONG_TABLESPACE_NAME, text);
        return Err(HaError::WRONG_CREATE_OPTION);
    }
    // `fil_rename_tablespace_by_id`
    space.set_name(&new.name);
    Ok(())
}

/// `innodb_drop_tablespace`
fn drop_space(thd: &mut Thd, info: &AlterTablespace, old: &Tablespace) -> HaResult<()> {
    let id = space_id_of(old)?;
    if is_undo(id) {
        let text = format!(
            "Cannot DROP TABLESPACE `{}` because it is an undo tablespace.  Please use DROP UNDO TABLESPACE.",
            info.tablespace_name
        );
        printf_error(thd, ER_WRONG_TABLESPACE_NAME, &text);
        return Err(HaError::NOT_ALLOWED_COMMAND);
    }
    if let Some(space) = fil_space_get(id) {
        ddl::write_drop_space_log(thd, id, &space.path());
    }
    Ok(())
}

/// `innobase_alter_tablespace`
pub(crate) fn innobase_alter_tablespace(
    thd: &mut Thd,
    info: &AlterTablespace,
    old: Option<&Tablespace>,
    new: Option<&mut Tablespace>,
) -> HaResult<()> {
    use TsCommand as C;
    let done = match (info.command, old, new) {
        (C::CreateTablespace, _, Some(new)) => create(thd, info, new),
        (C::AlterTablespaceOptions | C::AlterTablespaceRename, Some(old), Some(new)) => alter(thd, info, old, new),
        (C::DropTablespace, Some(old), _) => drop_space(thd, info, old),
        (C::CreateUndoTablespace, _, Some(new)) => crate::undo::create(thd, info, new),
        (C::AlterUndoTablespaceSetActive | C::AlterUndoTablespaceSetInactive, _, Some(new)) => {
            crate::undo::alter(thd, info, new)
        }
        (C::DropUndoTablespace, Some(old), _) => crate::undo::drop_space(thd, info, old),
        _ => Err(HA_ADMIN_NOT_IMPLEMENTED),
    };
    if done.is_err() {
        let code = match info.command {
            C::CreateTablespace | C::CreateUndoTablespace | C::LogfileGroup => ER_CREATE_FILEGROUP_FAILED,
            C::DropTablespace | C::DropUndoTablespace => ER_DROP_FILEGROUP_FAILED,
            _ => ER_ALTER_FILEGROUP_FAILED,
        };
        let subject = match info.command {
            C::LogfileGroup => return done,
            C::CreateUndoTablespace
            | C::AlterUndoTablespaceSetActive
            | C::AlterUndoTablespaceSetInactive
            | C::DropUndoTablespace => "UNDO TABLESPACE",
            _ => "TABLESPACE",
        };
        let _ = thd.my_error(code, &[format!("{subject} {}", info.tablespace_name).as_str().into()]);
    }
    done
}

/// The undo half needs the names and files checked in the same way.
pub(crate) fn validate_create_undo(thd: &mut Thd, info: &AlterTablespace) -> HaResult<()> {
    let file = info.data_file_name.as_deref().unwrap_or_default();
    validate_create(thd, info, file)
}

/// `innobase_get_tablespace_statistics`
pub(crate) fn innobase_get_tablespace_statistics(name: &str, of: &Tablespace) -> Option<HaTablespaceStatistics> {
    let id: space_id_t = of.se_private_data.get("id")?;
    let of_undo = is_undo(id).then(|| innodb::srv0undo::undo_space_of(id)).flatten();
    let space = fil_space_get(of_undo.map_or(id, |u| u.id)).or_else(|| {
        // Nobody has opened the table since the start.
        let path = fil_system().get_scanned_filename_by_space_id(id)?;
        fil_ibd_open(id, name, &path).ok()
    })?;
    let (page_size, load) = (space.page_size(), |n: &std::sync::atomic::AtomicU32| {
        u64::from(n.load(std::sync::atomic::Ordering::Relaxed))
    });
    let (physical, extent) = (
        page_size.physical as u64,
        u64::from(fsp_extent_size(page_size.physical)),
    );
    let autoextend = space
        .autoextend_size_in_bytes
        .load(std::sync::atomic::Ordering::Relaxed);
    let autoextend_size = match () {
        // `innodb_autoextend_increment`
        () if id == TRX_SYS_SPACE || space.is_temporary() => 64 << 20,
        () if is_undo(id) => load(&space.undo_extend) * physical,
        () if autoextend > 0 => autoextend,
        () => u64::from(fsp_get_pages_to_extend_ibd(page_size, space.size())) * physical,
    };
    Some(HaTablespaceStatistics {
        id: space.id.into(),
        type_: match () {
            () if space.is_temporary() => "TEMPORARY",
            () if fsp_is_undo_tablespace(space.id) => "UNDO LOG",
            () => "TABLESPACE",
        },
        free_extents: load(&space.free_len),
        total_extents: load(&space.size_in_header) / extent,
        extent_size: extent * physical,
        initial_size: u64::from(space.init_size()) * physical,
        maximum_size: None,
        autoextend_size,
        data_free: fsp_get_available_space_in_free_extents(&space) * 1024,
        status: "NORMAL",
    })
}
