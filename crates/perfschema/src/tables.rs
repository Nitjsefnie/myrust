// Copyright (c) 2008, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/table_{global,session}_{status,variables}.cc, table_persisted_variables.cc, table_threads.cc,
// table_processlist.cc, table_variables_info.cc.

//! The tables whose rows come from the sessions and from the system variables, and those that are empty.

use crate::{Row, StateTable, Value, register, text};
use session::system_variables::enumerate_sys_vars;
use session::thd_manager::THD_MANAGER;
use session::{Reported, Thd, status_vars};

type Rows = Result<Vec<Row>, Reported>;

pub fn init() {
    for (name, rows) in [
        ("global_status", global_status as fn(&mut Thd) -> Rows),
        ("session_status", session_status),
        ("global_variables", global_variables),
        ("session_variables", session_variables),
        ("persisted_variables", persisted_variables),
        ("threads", threads),
        ("processlist", processlist),
    ] {
        register(name, StateTable::readonly(rows));
    }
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

/// `table_threads`. The sessions alone: no other thread is known yet, and a session has one number for both.
fn threads(_: &mut Thd) -> Rows {
    let mut all = THD_MANAGER.all_thds();
    all.sort_by_key(|t| t.thread_id);
    let row = |t: &std::sync::Arc<session::ThdShared>| {
        let data = t.data();
        let id = Value::Uint(t.thread_id.into());
        let connection = if data.peer_port != 0 { "TCP/IP" } else { "Socket" };
        let mut row = vec![id.clone(), text("thread/sql/one_connection"), text("FOREGROUND"), id];
        row.extend([or_null(&data.user), or_null(&data.host)]);
        row.push(data.db.as_ref().map_or(Value::Null, text));
        row.extend([text(t.command().name(false)), seconds(t.start_time())]);
        row.push(t.stage().name().map_or(Value::Null, text));
        row.push(data.query.as_ref().map_or(Value::Null, text));
        row.extend([Value::Null, Value::Null, text("YES"), text("YES"), text(connection)]);
        row.extend([Value::Null, text("USR_default"), text("PRIMARY")]);
        row.extend([const { Value::Uint(0) }; 4]);
        row.push(text("NO"));
        row
    };
    Ok(all.iter().map(row).collect())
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
            0 => data.host.to_vec(),
            port => [&data.host[..], format!(":{port}").as_bytes()].concat(),
        };
        rows.push(vec![
            Value::Uint(t.thread_id.into()),
            or_null(&data.user),
            or_null(&host),
            data.db.as_ref().map_or(Value::Null, text),
            text(t.command().name(false)),
            seconds(t.start_time()),
            t.stage().name().map_or(Value::Null, text),
            data.query.as_ref().map_or(Value::Null, text),
            text("PRIMARY"),
        ]);
    }
    Ok(rows)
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
