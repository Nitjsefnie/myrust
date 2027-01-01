// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/handler.cc (ha_show_status, showstat_handlerton, stat_print), sql/sql_show.cc (Sql_cmd_show_engine_…).

//! SHOW ENGINE … LOGS, MUTEX and STATUS: what the engines say of themselves.

use super::empty_string;
use crate::handler::ha_resolve_by_name;
use crate::sql_parse::Command;
use ::auth::check_global_access;
use ::handler::{HaStatType, Handlerton, installed_engines};
use errors::ER_UNKNOWN_STORAGE_ENGINE;
use parser::LexString;
use protocol::{SEND_EOF, SEND_NUM_ROWS};
use session::Reported;
use session::auth_acls::{FILE_ACL, PROCESS_ACL};
use std::sync::Arc;

pub fn show_engine(command: Command, engine: Option<LexString>, stat: HaStatType) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    let engines: Vec<Arc<dyn Handlerton>> = match engine {
        None => installed_engines(),
        Some(name) => {
            let name = String::from_utf8_lossy(&name).into_owned();
            let Some(engine) = ha_resolve_by_name(thd, &name, false) else {
                return Err(thd.my_error(ER_UNKNOWN_STORAGE_ENGINE, &[(&name).into()]));
            };
            vec![engine]
        }
    };
    let acl = if stat == HaStatType::EngineLogs {
        FILE_ACL
    } else {
        PROCESS_ACL
    };
    check_global_access(thd, acl)?;
    let columns = [
        empty_string(b"Type", 10),
        empty_string(b"Name", 512),
        empty_string(b"Status", 10),
    ];
    protocol.send_result_metadata(thd, columns.into_iter(), SEND_NUM_ROWS | SEND_EOF)?;
    for engine in engines {
        for (name, status) in engine.show_status(thd, stat) {
            protocol.start_row();
            for text in [engine.name(), &name, &status] {
                protocol.store_string(text.as_bytes(), strings::my_charset_utf8mb3_general_ci);
            }
            protocol.end_row(thd)?;
        }
    }
    thd.my_eof();
    Ok(())
}
