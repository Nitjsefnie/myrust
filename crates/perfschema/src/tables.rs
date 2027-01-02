// Copyright (c) 2008, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/table_{global,session}_{status,variables}.cc, table_persisted_variables.cc, table_threads.cc,
// table_processlist.cc, table_variables_info.cc.

//! The tables whose rows come from the sessions and from the system variables, and those that are empty.

use crate::setup::{name_of, only};
use crate::{Row, StateTable, Texts, Value, register, text, yes_or_no};
use errors::HaError;
use handler::HaResult;
use session::system_variables::enumerate_sys_vars;
use session::thd_manager::THD_MANAGER;
use session::{Reported, Thd, status_vars};
use std::collections::HashMap;

type Rows = Result<Vec<Row>, Reported>;

pub fn init() {
    for (name, rows) in [
        ("global_variables", global_variables as fn(&mut Thd) -> Rows),
        ("session_variables", session_variables),
        ("persisted_variables", persisted_variables),
        ("processlist", processlist),
    ] {
        register(name, StateTable::readonly(rows));
    }
    for (name, rows) in [
        ("global_status", global_status as fn(&mut Thd) -> Rows),
        ("session_status", session_status),
    ] {
        let table = StateTable::readonly(rows);
        register(
            name,
            StateTable {
                truncate: Some(reset_status),
                ..table
            },
        );
    }
    let table = StateTable::readonly(threads);
    register(
        "threads",
        StateTable {
            change: Some(change_thread),
            ..table
        },
    );
    let known = crate::pfs_tables().map(|t| t.name);
    let empty = StateTable {
        truncate: Some(|_| Ok(())),
        ..StateTable::readonly(|_| Ok(Vec::new()))
    };
    for name in known.filter(|name| !crate::is_registered(name)) {
        // shortcut: what these show is not measured yet, or belongs to what is not there yet (replication, components): no rows.
        register(name, empty);
    }
}

/// `reset_global_status`: the sessions and their sum keep what they have.
fn reset_status(_: &mut Thd) -> Result<(), Reported> {
    status_vars::flush_global_status();
    Ok(())
}

fn or_null(value: &[u8]) -> Value {
    if value.is_empty() { Value::Null } else { text(value) }
}

fn persisted_variables(_: &mut Thd) -> Rows {
    let all = session::persisted_variable::persisted_variables().into_iter();
    Ok(all.map(|(name, v)| vec![text(name), text(v.value)]).collect())
}

/// Seconds since the thread began what it does
fn seconds(start_time: u64) -> Value {
    match start_time {
        0 => Value::Null,
        start => Value::Int((session::my_micro_time() / 1_000_000) as i64 - (start / 1_000_000) as i64),
    }
}

/// `table_threads`
fn threads(_: &mut Thd) -> Rows {
    let sessions = THD_MANAGER.all_thds().into_iter();
    let sessions: HashMap<u64, _> = sessions.map(|t| (t.thread_id.into(), t)).collect();
    let row = |pfs: &std::sync::Arc<psi::PfsThread>| {
        let optional = |id: Option<u64>| id.map_or(Value::Null, Value::Uint);
        let processlist_id = pfs.processlist_id();
        let is_foreground = processlist_id.is_some();
        let mut row = vec![
            Value::Uint(pfs.thread_internal_id),
            text(pfs.class.map_or("", |class| class.name)),
            text(if is_foreground { "FOREGROUND" } else { "BACKGROUND" }),
            optional(processlist_id),
        ];
        let mut connection = Value::Null;
        match processlist_id.and_then(|id| sessions.get(&id)) {
            None => row.extend([const { Value::Null }; 7]),
            Some(t) => {
                let data = t.data();
                let is_client = pfs.class.is_some_and(psi::ThreadClass::is_user);
                if is_client {
                    connection = text(match data.peer_port {
                        _ if data.ssl.is_some() || data.plugin_has_tls => "SSL/TLS",
                        0 => "Socket",
                        _ => "TCP/IP",
                    });
                }
                row.extend([or_null(&data.user), or_null(data.host_or_ip())]);
                row.push(data.db.as_ref().map_or(Value::Null, text));
                row.extend([text(t.command().name(false)), seconds(t.start_time())]);
                row.push(t.state_info().map_or(Value::Null, text));
                row.push(data.query.as_ref().map_or(Value::Null, text));
            }
        }
        row.extend([optional(pfs.parent_thread_internal_id), Value::Null]);
        row.extend([yes_or_no(pfs.is_enabled()), yes_or_no(pfs.has_history()), connection]);
        row.push(optional(Some(pfs.thread_os_id()).filter(|&id| id != 0)));
        row.push(text(if is_foreground { "USR_default" } else { "SYS_default" }));
        row.push(text("PRIMARY"));
        row.extend([const { Value::Uint(0) }; 4]);
        row.push(text("NO"));
        row
    };
    Ok(psi::threads().iter().map(row).collect())
}

/// INSTRUMENTED and HISTORY
fn change_thread(_: &mut Thd, old: Option<&Texts>, new: Option<&Texts>) -> HaResult<()> {
    let new = only(old, new, &[13, 14])?;
    let id: u64 = name_of(new).parse().unwrap_or(0);
    let all = psi::threads();
    let thread = all.iter().find(|t| t.thread_internal_id == id);
    let thread = thread.ok_or(HaError::RECORD_DELETED)?;
    thread.set_enabled(new[13].as_deref() == Some(b"YES"));
    thread.set_history(new[14].as_deref() == Some(b"YES"));
    Ok(())
}

/// `table_processlist`
fn processlist(thd: &mut Thd) -> Rows {
    let ctx = &thd.security_ctx;
    let (sees_all, user) = (ctx.check_access(session::auth_acls::PROCESS_ACL), ctx.priv_user.clone());
    let mut all = THD_MANAGER.all_thds();
    all.sort_by_key(|t| t.thread_id);
    let mut rows = Vec::new();
    for t in all {
        let data = t.data();
        if !sees_all && data.user != user {
            continue;
        }
        let host = match data.peer_port {
            port if port != 0 && !data.host_or_ip().is_empty() => {
                [data.host_or_ip(), format!(":{port}").as_bytes()].concat()
            }
            _ => data.host_or_ip().to_vec(),
        };
        rows.push(vec![
            Value::Uint(t.thread_id.into()),
            text(data.user_name()),
            or_null(&host),
            data.db.as_ref().map_or(Value::Null, text),
            text(t.command().name(false)),
            seconds(t.start_time()),
            t.state_info().map_or(Value::Null, text),
            data.query.as_ref().map_or(Value::Null, text),
            text("PRIMARY"),
        ]);
    }
    Ok(rows)
}

pub(crate) fn status_text(value: session::Value) -> Vec<u8> {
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
