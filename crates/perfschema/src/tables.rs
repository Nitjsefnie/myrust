// Copyright (c) 2008, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/table_{global,session}_{status,variables}.cc.

//! The tables whose rows come from the sessions and from the system variables.

use crate::{StateTable, register, text};
use session::system_variables::enumerate_sys_vars;
use session::thd_manager::THD_MANAGER;
use session::{Reported, Thd, status_vars};

type Rows = Result<Vec<crate::Row>, Reported>;

pub fn init() {
    for (name, rows) in [
        ("global_status", global_status as fn(&mut Thd) -> Rows),
        ("session_status", session_status),
        ("global_variables", global_variables),
        ("session_variables", session_variables),
    ] {
        register(name, StateTable::readonly(rows));
    }
}

fn status_text(value: session::Value) -> Vec<u8> {
    match value {
        session::Value::Double(v) => format!("{v:.6}").into_bytes(),
        session::Value::Uint(v) => v.to_string().into_bytes(),
        session::Value::Int(v) => v.to_string().into_bytes(),
        session::Value::Bool(v) => if v { "ON" } else { "OFF" }.into(),
        other => other.as_bytes().unwrap_or_default().to_vec(),
    }
}

fn status(thd: &mut Thd, is_global: bool) -> Rows {
    let sum = is_global.then(|| THD_MANAGER.sum_of_all_status());
    let rows = status_vars::show_status(thd, sum.as_ref()).into_iter();
    Ok(rows
        .map(|(name, value)| vec![text(name), text(status_text(value))])
        .collect())
}

fn global_status(thd: &mut Thd) -> Rows {
    status(thd, true)
}

fn session_status(thd: &mut Thd) -> Rows {
    status(thd, false)
}

fn variables(thd: &mut Thd, is_global: bool) -> Rows {
    let row = |var: &'static session::sys_vars::SysVar| {
        let raw = match is_global {
            true => var.global_value(thd),
            false => var.session_value(thd),
        };
        vec![text(var.name), text(var.to_text(raw))]
    };
    Ok(enumerate_sys_vars(is_global).map(row).collect())
}

fn global_variables(thd: &mut Thd) -> Rows {
    variables(thd, true)
}

fn session_variables(thd: &mut Thd) -> Rows {
    variables(thd, false)
}
