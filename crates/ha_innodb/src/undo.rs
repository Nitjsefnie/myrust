// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/handler/ha_innodb.cc (innodb_create_undo_tablespace, innodb_alter_undo_tablespace,
// innodb_drop_undo_tablespace).

//! CREATE, ALTER and DROP UNDO TABLESPACE.

use crate::create_table_info::printf_error;
use crate::ddl;
use crate::ha_innodb::convert_error;
use crate::tablespace::{dd_write_tablespace, is_undo, validate_create_undo};
use dd::Tablespace;
use error_log::{ERROR_LEVEL, log_err};
use errors::*;
use handler::*;
use innodb::fil0fil::fil_system;
use innodb::srv0undo::{undo_state_t::*, *};
use innodb::trx0purge::purge_sys;
use innodb::trx0sys::trx_sys;
use innodb::univ::*;
use session::Thd;

fn log_error(text: &str) {
    log_err!(ERROR_LEVEL, ER_LOG_PRINTF_MSG, &format!("InnoDB: {text}"));
}

/// `innodb_create_undo_tablespace`
pub(crate) fn create(thd: &mut Thd, info: &AlterTablespace, dd_space: &mut Tablespace) -> HaResult<()> {
    validate_create_undo(thd, info)?;
    let file = info.data_file_name.as_deref().unwrap_or_default();
    let path = match file.contains('/') {
        true => file.to_owned(),
        false => format!("{}/{file}", fil_system().undo_dir().trim_end_matches('/')),
    };
    let name = &info.tablespace_name;
    let Some(id) = undo_create(name, &path).map_err(convert_error)? else {
        log_error(&format!(
            "Cannot create undo tablespace {name} at {file} because 127 undo tablespaces already exist."
        ));
        return Err(HaError::TABLESPACE_EXISTS);
    };
    dd_write_tablespace(&mut dd_space.se_private_data, id, 0, "active");
    Ok(())
}

fn space_id_of(dd_space: &Tablespace) -> HaResult<space_id_t> {
    dd_space.se_private_data.get("id").ok_or(HaError::TABLESPACE_MISSING)
}

/// `innodb_alter_undo_tablespace`
pub(crate) fn alter(thd: &mut Thd, info: &AlterTablespace, dd_space: &mut Tablespace) -> HaResult<()> {
    let id = space_id_of(dd_space)?;
    let name = &info.tablespace_name;
    if !is_undo(id) {
        let text = format!(
            "Cannot ALTER UNDO TABLESPACE `{name}` because it is a general tablespace.  Please use ALTER TABLESPACE."
        );
        printf_error(thd, ER_WRONG_TABLESPACE_NAME, &text);
        return Err(HaError::NOT_ALLOWED_COMMAND);
    }
    // Not while the space is being made anew
    let _ddl = trx_sys().undo_ddl_mutex.lock();
    let space = undo_space_of(id).ok_or(HaError::TABLESPACE_MISSING)?;
    if info.command == TsCommand::AlterUndoTablespaceSetActive {
        dd_space.se_private_data.set("state", "active");
        space.set_state(UNDO_ACTIVE);
        return Ok(());
    }
    if space.state() == UNDO_EMPTY {
        return Ok(());
    }
    if space.is_active() {
        let others = trx_sys().undo_spaces.read();
        let others = others.iter().filter(|s| s.num != space.num);
        // One that is being truncated is active again soon.
        let counts = others.filter(|s| matches!(s.state(), UNDO_ACTIVE | UNDO_INACTIVE_IMPLICIT));
        if counts.count() < 2 {
            let text =
                format!("Cannot set {name} inactive since there would be less than 2 undo tablespaces left active.");
            printf_error(thd, ER_DISALLOWED_OPERATION, &text);
            return Err(HaError::NOT_ALLOWED_COMMAND);
        }
    }
    dd_space.se_private_data.set("state", "inactive");
    space.set_state(UNDO_INACTIVE_EXPLICIT);
    purge_sys().wake();
    Ok(())
}

/// `innodb_drop_undo_tablespace`
pub(crate) fn drop_space(thd: &mut Thd, info: &AlterTablespace, dd_space: &Tablespace) -> HaResult<()> {
    let id = space_id_of(dd_space)?;
    let name = &info.tablespace_name;
    if !is_undo(id) {
        let text = format!(
            "Cannot DROP UNDO TABLESPACE `{name}` because it is a general tablespace.  Please use DROP TABLESPACE."
        );
        printf_error(thd, ER_WRONG_TABLESPACE_NAME, &text);
        return Err(HaError::NOT_ALLOWED_COMMAND);
    }
    let Some(space) = undo_space_of(id) else {
        return Ok(());
    };
    if usize::from(space.num) <= innodb::fsp0types::FSP_IMPLICIT_UNDO_TABLESPACES || !undo_drop(&space) {
        let why = match space.state() {
            _ if usize::from(space.num) <= innodb::fsp0types::FSP_IMPLICIT_UNDO_TABLESPACES => {
                "it was not created explicitly.".to_owned()
            }
            UNDO_ACTIVE | UNDO_INACTIVE_IMPLICIT => {
                format!("it is active. Please do: ALTER UNDO TABLESPACE {name} SET INACTIVE;")
            }
            _ => "it is still being truncated. Please try again later.".to_owned(),
        };
        log_error(&format!("Cannot drop undo tablespace '{name}' because {why}"));
        return Err(HaError::TABLESPACE_IS_NOT_EMPTY);
    }
    ddl::write_drop_space_log(thd, space.id, &space.path);
    Ok(())
}
