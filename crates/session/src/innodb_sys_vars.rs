// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/handler/ha_innodb.cc, storage/innobase/log/log0meb.cc
// (validate_redo_log_archive_dirs).

//! InnoDB's variables: what setting one does to the value and to other variables. What it does to the engine is the
//! crate `innodb`'s, which registers a function under the same name; that runs afterwards.

use crate::set_var::{Refusal, SetValue, SetVar, VarType};
use crate::sql_error::{Reported, Severity};
use crate::sys_vars::Value;
use crate::sys_vars_def::{GLOBAL, INNODB_DOUBLEWRITE_NAMES};
use crate::sys_vars_hooks::{CheckFn, UpdateFn, text_of};
use crate::thd::Thd;
use errors::*;
use std::fs;
use std::os::unix::fs::MetadataExt;

type Checked = Result<(), Refusal>;
type Updated = Result<(), Reported>;

const FILE_ACL: u64 = 1 << 9;
const FN_REFLEN: usize = 512;

fn warn(thd: &mut Thd, text: String) {
    thd.push_warning_text(Severity::Warning, ER_WRONG_ARGUMENTS, text.into_bytes());
}

pub(crate) fn builtin_check(name: &str) -> Option<CheckFn> {
    Some(match name {
        "innobase_commit_concurrency_validate" => innobase_commit_concurrency_validate,
        "innodb_srv_buf_dump_filename_validate" | "innodb_monitor_validate" => not_null,
        "innodb_tmpdir_validate" => innodb_tmpdir_validate,
        "meb::validate_redo_log_archive_dirs" => validate_redo_log_archive_dirs,
        "validate_innodb_redo_log_encrypt" | "validate_innodb_undo_log_encrypt" => no_keyring,
        "innodb_internal_table_validate" | "innodb_stopword_table_validate" => no_such_table,
        _ => return None,
    })
}

pub(crate) fn builtin_update(name: &str) -> Option<UpdateFn> {
    Some(match name {
        "innodb_io_capacity_max_update" => innodb_io_capacity_max_update,
        "innodb_io_capacity_update" => innodb_io_capacity_update,
        "innodb_max_dirty_pages_pct_lwm_update" => innodb_max_dirty_pages_pct_lwm_update,
        "innodb_max_dirty_pages_pct_update" => innodb_max_dirty_pages_pct_update,
        "innodb_log_write_ahead_size_update" => innodb_log_write_ahead_size_update,
        "buffer_pool_dump_now" => |_, _, _| {
            GLOBAL.innodb_buffer_pool_dump_now.set(false);
            Ok(())
        },
        "buffer_pool_load_now" => |_, _, _| {
            GLOBAL.innodb_buffer_pool_load_now.set(false);
            Ok(())
        },
        "buffer_pool_load_abort" => |_, _, _| {
            GLOBAL.innodb_buffer_pool_load_abort.set(false);
            Ok(())
        },
        _ => return None,
    })
}

/// The change must not happen at all: `doublewrite_update`.
pub(crate) fn pre_update(thd: &mut Thd, set: &SetVar) -> Updated {
    if set.var.name != "innodb_doublewrite" {
        return Ok(());
    }
    // OFF and FALSE.
    let off = |mode: u64| mode == 0 || mode == 4;
    let (old, new) = (GLOBAL.innodb_doublewrite.get(), set.save.as_u64());
    if off(old) == off(new) {
        return Ok(());
    }
    let name = INNODB_DOUBLEWRITE_NAMES[new as usize];
    let state = if off(old) { "disabled" } else { "enabled" };
    let text = format!(
        "InnoDB: cannot change doublewrite mode to {name} if doublewrite is {state}. Please shutdown and change value to {name}"
    );
    Err(thd.my_error(ER_WRONG_ARGUMENTS, &[(&text).into()]))
}

fn innobase_commit_concurrency_validate(_: &mut Thd, set: &mut SetVar) -> Checked {
    let wanted = match set.value {
        SetValue::Default => return Ok(()),
        SetValue::Int(v) => v as u64,
        SetValue::Uint(v) => v,
        _ => return Err(Refusal::WrongValue),
    };
    set.save = Value::Uint(wanted);
    if (wanted == 0) == (GLOBAL.innodb_commit_concurrency.get() == 0) {
        Ok(())
    } else {
        Err(Refusal::WrongValue)
    }
}

fn not_null(_: &mut Thd, set: &mut SetVar) -> Checked {
    if set.save == Value::Null && set.value != SetValue::Default {
        Err(Refusal::WrongValue)
    } else {
        Ok(())
    }
}

/// Without a key the logs stay as they are, and only the error log says so.
fn no_keyring(_: &mut Thd, set: &mut SetVar) -> Checked {
    set.save = Value::Bool(false);
    Ok(())
}

/// Until there are full-text indexes no table can hold the words of one.
fn no_such_table(_: &mut Thd, set: &mut SetVar) -> Checked {
    if set.save == Value::Null {
        Ok(())
    } else {
        Err(Refusal::WrongValue)
    }
}

fn innodb_tmpdir_validate(thd: &mut Thd, set: &mut SetVar) -> Checked {
    let refuse = |thd: &mut Thd, text: &str| {
        warn(thd, text.into());
        Err(Refusal::WrongValue)
    };
    if set.value == SetValue::Default {
        return Ok(());
    }
    if !thd.security_ctx.check_access(FILE_ACL) {
        return refuse(thd, "InnoDB: FILE Permissions required");
    }
    let Some(dir) = set.save.as_bytes().map(|d| String::from_utf8_lossy(d).into_owned()) else {
        return Ok(());
    };
    if dir.len() > FN_REFLEN {
        return refuse(thd, &format!("Path length should not exceed {FN_REFLEN} bytes"));
    }
    let Ok(path) = fs::canonicalize(&dir) else {
        return refuse(thd, "InnoDB: Path doesn't exist.");
    };
    let Ok(meta) = fs::metadata(&path) else {
        return refuse(thd, "InnoDB: Path doesn't exist.");
    };
    if meta.mode() & 0o222 == 0 {
        return refuse(thd, "InnoDB: Server doesn't have permission in the given location.");
    }
    if !meta.is_dir() {
        return refuse(thd, "Given path is not a directory. ");
    }
    if fs::canonicalize(text_of(GLOBAL.datadir.get())).is_ok_and(|data| path.starts_with(data)) {
        return refuse(
            thd,
            "InnoDB: Path location should not be same as mysql data directory location.",
        );
    }
    set.save = Value::Str(path.to_string_lossy().as_bytes().into());
    Ok(())
}

/// `LABEL:DIRECTORY[;…]`
fn validate_redo_log_archive_dirs(_: &mut Thd, set: &mut SetVar) -> Checked {
    let Some(list) = set.save.as_bytes() else { return Ok(()) };
    let list = list.strip_suffix(b";").unwrap_or(list);
    let part = |p: &[u8]| p.iter().position(|&c| c == b':').is_some_and(|i| i + 1 < p.len());
    if list.is_empty() || list.split(|&c| c == b';').all(part) {
        Ok(())
    } else {
        Err(Refusal::WrongValue)
    }
}

fn innodb_io_capacity_max_update(thd: &mut Thd, _: &SetVar, _: VarType) -> Updated {
    let least = GLOBAL.innodb_io_capacity.get();
    if GLOBAL.innodb_io_capacity_max.get() < least {
        warn(
            thd,
            "innodb_io_capacity_max cannot be set lower than innodb_io_capacity.".into(),
        );
        warn(thd, format!("Setting innodb_io_capacity_max to {least}"));
        GLOBAL.innodb_io_capacity_max.set(least);
    }
    Ok(())
}

fn innodb_io_capacity_update(thd: &mut Thd, _: &SetVar, _: VarType) -> Updated {
    let most = GLOBAL.innodb_io_capacity_max.get();
    if GLOBAL.innodb_io_capacity.get() > most {
        warn(
            thd,
            "innodb_io_capacity cannot be set higher than innodb_io_capacity_max.".into(),
        );
        warn(thd, format!("Setting innodb_io_capacity to {most}"));
        GLOBAL.innodb_io_capacity.set(most);
    }
    Ok(())
}

fn innodb_max_dirty_pages_pct_lwm_update(thd: &mut Thd, _: &SetVar, _: VarType) -> Updated {
    let most = GLOBAL.innodb_max_dirty_pages_pct.get();
    if GLOBAL.innodb_max_dirty_pages_pct_lwm.get() > most {
        let text = "innodb_max_dirty_pages_pct_lwm cannot be set higher than innodb_max_dirty_pages_pct.";
        warn(thd, text.into());
        warn(thd, format!("Setting innodb_max_dirty_page_pct_lwm to {most:.6}"));
        GLOBAL.innodb_max_dirty_pages_pct_lwm.set(most);
    }
    Ok(())
}

fn innodb_max_dirty_pages_pct_update(thd: &mut Thd, _: &SetVar, _: VarType) -> Updated {
    let now = GLOBAL.innodb_max_dirty_pages_pct.get();
    if now < GLOBAL.innodb_max_dirty_pages_pct_lwm.get() {
        let text = "innodb_max_dirty_pages_pct cannot be set lower than innodb_max_dirty_pages_pct_lwm.";
        warn(thd, text.into());
        warn(thd, format!("Lowering innodb_max_dirty_page_pct_lwm to {now:.6}"));
        GLOBAL.innodb_max_dirty_pages_pct_lwm.set(now);
    }
    Ok(())
}

fn innodb_log_write_ahead_size_update(thd: &mut Thd, _: &SetVar, _: VarType) -> Updated {
    const MIN: u64 = 512;
    const MAX: u64 = 16384;
    let given = GLOBAL.innodb_log_write_ahead_size.get();
    let mut val = given.max(MIN).next_power_of_two().min(MAX);
    if val > GLOBAL.innodb_page_size.get() {
        val = GLOBAL.innodb_page_size.get();
        warn(
            thd,
            "innodb_log_write_ahead_size cannot be set higher than innodb_page_size.".into(),
        );
    } else if val != given {
        warn(
            thd,
            format!("innodb_log_write_ahead_size should be set to power of 2, in range [{MIN},{MAX}]"),
        );
    }
    if val != given {
        warn(thd, format!("Setting innodb_log_write_ahead_size to {val}"));
        GLOBAL.innodb_log_write_ahead_size.set(val);
    }
    Ok(())
}
