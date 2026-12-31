// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/impl/bootstrap/bootstrapper.cc, sql/dd/impl/dictionary_impl.cc (Dictionary_impl::init),
// sql/dd/performance_schema/init.cc.

//! The dictionary at the start of the server. MySQL keeps it in tables that it makes here; as long as it is files
//! (`SdiFiles`) there is nothing to make but the schemas.

use crate::cache::{Dictionary, SdiFiles, StorageError, set_dictionary};
use crate::dd_schema::create_schema;
use crate::{DictionaryClient, Kind};
use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, Logged, log_err};
use errors::{ER_DD_INIT_FAILED, ER_DD_VERSION_FOUND, ER_DD_VERSION_INSTALLED, ER_LOG_PRINTF_MSG};
use session::{Reported, Thd, ThdShared, ThreadType};
use std::path::Path;
use std::sync::Arc;
use strings::{CharsetInfo, my_charset_utf8mb3_general_ci as system_charset_info, my_charset_utf8mb4_0900_ai_ci};

pub const MYSQL_SCHEMA_NAME: &str = "mysql";
pub const INFORMATION_SCHEMA_NAME: &str = "information_schema";
pub const PERFORMANCE_SCHEMA_DB_NAME: &str = "performance_schema";
/// `DD_VERSION`
const DD_VERSION: u32 = 90200;

/// `is_dd_schema_name`
pub fn is_dd_schema_name(name: &str) -> bool {
    name == MYSQL_SCHEMA_NAME
}

fn failed(text: &str) -> Logged {
    log_err!(ERROR_LEVEL, ER_LOG_PRINTF_MSG, text);
    log_err!(ERROR_LEVEL, ER_DD_INIT_FAILED);
    Logged
}

fn storage_failed(error: StorageError) -> Logged {
    failed(&match error {
        StorageError::Read(path, e) | StorageError::Write(path, e) => format!("{}: {e}", path.display()),
        StorageError::Invalid(path, reason) => format!("{}: {reason:?}", path.display()),
    })
}

/// The session in which the server sets up its dictionary.
pub fn new_bootstrap_session(initialize: bool) -> Thd {
    let mut thd = Thd::from_shared(Arc::new(ThdShared::new_system(1)));
    thd.system_thread = if initialize {
        ThreadType::DdInitialize
    } else {
        ThreadType::DdRestart
    };
    thd.set_time();
    thd
}

/// `Dictionary_impl::init`: with `initialize` for an empty data directory (`DD_INITIALIZE`), else on what is there
/// (`DD_RESTART_OR_UPGRADE`).
pub fn init(datadir: &Path, initialize: bool) -> Result<(), Logged> {
    let files = if initialize {
        SdiFiles::create(datadir)
    } else {
        SdiFiles::open(datadir)
    };
    let dictionary = files.and_then(|files| Dictionary::new(Box::new(files)));
    set_dictionary(dictionary.map_err(storage_failed)?);
    let mut thd = new_bootstrap_session(initialize);
    let done = if initialize {
        initialize_dictionary(&mut thd, datadir)
    } else {
        restart_dictionary(&mut thd)
    };
    let result = done.map_err(|Reported { .. }| {
        let text = thd.da().error().map(|e| e.message_text.clone()).unwrap_or_default();
        failed(&String::from_utf8_lossy(&text))
    });
    error_log::set_thread_id(0);
    result
}

/// `create_dd_schema` and what makes the other schemas that every server has.
///
/// shortcut: `sys` is made by the first statement of MySQL's `sys_schema` scripts, which need its tables' engine. Until
/// they run it is made here.
fn initialize_dictionary(thd: &mut Thd, datadir: &Path) -> Result<(), Reported> {
    let schemas: [(&str, &CharsetInfo, bool); 4] = [
        (MYSQL_SCHEMA_NAME, my_charset_utf8mb4_0900_ai_ci, true),
        (INFORMATION_SCHEMA_NAME, system_charset_info, false),
        (PERFORMANCE_SCHEMA_DB_NAME, my_charset_utf8mb4_0900_ai_ci, true),
        ("sys", my_charset_utf8mb4_0900_ai_ci, true),
    ];
    for (name, charset, has_directory) in schemas {
        if has_directory {
            let made = std::fs::create_dir(datadir.join(name));
            made.map_err(|e| {
                let errno = e.raw_os_error().unwrap_or(0);
                let text = error_log::my_strerror(&e);
                let args = [name.into(), errno.into(), (&text).into()];
                thd.my_error(errors::ER_SCHEMA_DIR_CREATE_FAILED, &args)
            })?;
        }
        create_schema(thd, name, charset, false)?;
    }
    DictionaryClient::commit_modified_objects(thd)?;
    log_err!(INFORMATION_LEVEL, ER_DD_VERSION_INSTALLED, DD_VERSION);
    Ok(())
}

/// `restart_dictionary`
fn restart_dictionary(thd: &mut Thd) -> Result<(), Reported> {
    if DictionaryClient::fetch_global_component_names(thd, Kind::Schema).is_empty() {
        return Err(thd.my_error(errors::ER_BAD_DB_ERROR, &[MYSQL_SCHEMA_NAME.into()]));
    }
    log_err!(INFORMATION_LEVEL, ER_DD_VERSION_FOUND, DD_VERSION);
    Ok(())
}
