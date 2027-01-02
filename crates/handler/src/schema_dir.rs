// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, mysys/my_rm_dir_w_symlink.cc, sql/sql_db.cc (Rmdir_error_handler).

//! The directory of a database goes at the end of DROP DATABASE.

use error_log::{ERROR_LEVEL, WARNING_LEVEL, log_err, my_strerror};
use errors::{ER_DB_DROP_RMDIR, ER_DB_DROP_RMDIR2, ER_DROP_DATABASE_FAILED_RMDIR_MANUALLY, ER_LOG_PRINTF_MSG};
use session::{Severity, Thd};
use std::fs;

/// `my_rm_dir_w_symlink`. What cannot be deleted is a warning of the statement and in the log; without a session, in the recovery, an error there.
pub fn rm_dir_w_symlink(thd: Option<&mut Thd>, path: &str) {
    let path = path.trim_end_matches('/');
    let target = fs::read_link(path).ok();
    if target.is_some() {
        let _ = fs::remove_file(path);
    }
    let dir = target.unwrap_or_else(|| path.into());
    let Err(e) = fs::remove_dir(&dir) else { return };
    let path = format!("{path}/");
    let why = my_strerror(&e);
    let args = [(&path).into(), e.raw_os_error().unwrap_or(0).into(), (&why).into()];
    let text = errors::format(errors::text(ER_DB_DROP_RMDIR), &args);
    match thd {
        Some(thd) => {
            thd.push_warning(Severity::Warning, ER_DB_DROP_RMDIR2, &[(&text).into()]);
            log_err!(WARNING_LEVEL, ER_DROP_DATABASE_FAILED_RMDIR_MANUALLY, &text);
        }
        // CREATE DATABASE had not come to it when the server ended.
        None if e.kind() == std::io::ErrorKind::NotFound => (),
        None => log_err!(ERROR_LEVEL, ER_LOG_PRINTF_MSG, &text),
    }
}
