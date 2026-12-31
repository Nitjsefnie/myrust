// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/mysqld.cc (init_server_auto_options, flush_auto_options).

//! `auto.cnf`: the number that tells this server from all others.

use crate::my_default::read_option_file;
use crate::options::{log_my_error, opt_initialize, set_text};
use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, Logged, WARNING_LEVEL, log_err, my_strerror};
use errors::*;
use session::GLOBAL;
use session::uuid::{UUID_LENGTH, is_valid, mysql_generate_uuid};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

/// `init_server_auto_options`: reads `server_uuid`, or makes one and keeps it.
pub fn init_server_auto_options(datadir: &str) -> Result<(), Logged> {
    let file = format!("{datadir}auto.cnf");
    if fs::metadata(&file).is_ok_and(|m| m.is_file() && m.mode() & 0o002 != 0) {
        let _ = fs::remove_file(&file);
        log_err!(WARNING_LEVEL, ER_WRITABLE_CONFIG_REMOVED, &file);
    }
    let mut uuid = None;
    for word in read_option_file(&file, "auto")? {
        let word = String::from_utf8_lossy(&word).into_owned();
        let (name, value) = word.split_once('=').unwrap_or((&word, ""));
        if name.replace('_', "-") != "--server-uuid" {
            log_err!(ERROR_LEVEL, EE_UNKNOWN_VARIABLE, word.trim_start_matches("--"));
            return Err(Logged);
        }
        uuid = Some(value.to_string());
    }
    if let Some(uuid) = uuid {
        if !uuid.get(..UUID_LENGTH).is_some_and(|u| is_valid(u.as_bytes())) {
            log_err!(ERROR_LEVEL, ER_UUID_INVALID);
            return Err(Logged);
        }
        if uuid.len() > UUID_LENGTH {
            log_err!(ERROR_LEVEL, ER_UUID_SCRUB, UUID_LENGTH);
            return Err(Logged);
        }
        set_text(&GLOBAL.server_uuid, &uuid);
        return Ok(());
    }
    let uuid = mysql_generate_uuid();
    set_text(&GLOBAL.server_uuid, &uuid);
    if opt_initialize() {
        log_err!(INFORMATION_LEVEL, ER_CREATING_NEW_UUID_FIRST_START, &uuid);
    } else {
        log_err!(WARNING_LEVEL, ER_CREATING_NEW_UUID, &uuid);
    }
    // The lines of a longer file stay behind the new ones, as in MySQL.
    let mut options = OpenOptions::new();
    let opened = options.write(true).create(true).truncate(false).mode(0o640).open(&file);
    let mut out = opened.map_err(|e| {
        let errno = e.raw_os_error().unwrap_or(0);
        log_my_error(
            EE_FILENOTFOUND,
            &[(&file).into(), errno.into(), (&my_strerror(&e)).into()],
        );
        log_err!(ERROR_LEVEL, ER_AUTO_OPTIONS_FAILED, "file", &file, errno);
        Logged
    })?;
    let text = format!("[auto]\nserver-uuid={uuid}\n");
    let written = out.write_all(text.as_bytes()).and_then(|()| out.sync_all());
    written.map_err(|e| {
        let errno = e.raw_os_error().unwrap_or(0);
        log_my_error(EE_WRITE, &[(&file).into(), errno.into(), (&my_strerror(&e)).into()]);
        Logged
    })
}
