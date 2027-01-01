// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/table_variables_info.cc, table_variables_metadata.cc, table_global_variable_attributes.cc,
// table_status_by_{account,host,thread,user}.cc, table_session_connect.cc, table_variables_by_thread.cc.

//! The tables of `performance_schema` about variables and about the sessions.

use crate::{Row, StateTable, Value, register, text};
use session::status_vars::SessionStatus;
use session::sys_vars::DataType;
use session::system_variables::enumerate_sys_vars;
use session::thd_manager::THD_MANAGER;
use session::{Reported, Thd, ThdShared, status_vars};
use std::collections::BTreeMap;
use std::sync::Arc;

type Rows = Result<Vec<Row>, Reported>;

pub(crate) fn init() {
    type Table = (&'static str, fn(&mut Thd) -> Rows);
    let tables: [Table; 6] = [
        ("variables_info", variables_info),
        ("variables_metadata", variables_metadata),
        ("global_variable_attributes", attributes),
        ("variables_by_thread", variables_by_thread),
        ("session_connect_attrs", |_| Ok(connect_attrs(None))),
        ("session_account_connect_attrs", |thd| {
            let ctx = &thd.security_ctx;
            Ok(connect_attrs(Some((ctx.user.clone(), ctx.host_or_ip().to_vec()))))
        }),
    ];
    for (name, rows) in tables {
        register(name, StateTable::readonly(rows));
    }
    let truncate: fn(&mut Thd) -> Result<(), Reported> = |_| {
        // `reset_pfs_status_stats`: what the sessions have counted goes into the sum.
        for thd in THD_MANAGER.all_thds() {
            THD_MANAGER.add_to_finished(&thd.status);
            thd.status.clear();
        }
        Ok(())
    };
    let tables: [Table; 4] = [
        ("status_by_thread", |_| {
            let rows = sessions()
                .into_iter()
                .map(|(id, t)| status(vec![Value::Uint(id)], &[t]));
            Ok(rows.flatten().collect())
        }),
        ("status_by_account", |_| Ok(status_by(true, true))),
        ("status_by_user", |_| Ok(status_by(true, false))),
        ("status_by_host", |_| Ok(status_by(false, true))),
    ];
    for (name, rows) in tables {
        register(
            name,
            StateTable {
                truncate: Some(truncate),
                ..StateTable::readonly(rows)
            },
        );
    }
}

/// The sessions with the numbers of their threads
fn sessions() -> Vec<(u64, Arc<ThdShared>)> {
    let threads = psi::threads();
    let id = |t: &Arc<ThdShared>| {
        let thread = threads.iter().find(|p| p.processlist_id == Some(t.thread_id.into()));
        thread.map(|p| p.thread_internal_id)
    };
    let mut all: Vec<_> = THD_MANAGER
        .all_thds()
        .into_iter()
        .filter_map(|t| Some((id(&t)?, t)))
        .collect();
    all.sort_by_key(|(id, _)| *id);
    all
}

fn status(who: Row, of: &[Arc<ThdShared>]) -> Vec<Row> {
    let sum = SessionStatus::default();
    of.iter().for_each(|t| t.status.add_to(&sum));
    let values = status_vars::session_counters(&sum).into_iter();
    values
        .map(|(name, value)| [who.clone(), vec![text(name), text(crate::tables::status_text(value))]].concat())
        .collect()
}

fn status_by(with_user: bool, with_host: bool) -> Vec<Row> {
    let mut all: BTreeMap<(Vec<u8>, Vec<u8>), Vec<Arc<ThdShared>>> = BTreeMap::new();
    for (_, t) in sessions() {
        let data = t.data();
        let key = |with: bool, name: &Vec<u8>| if with { name.clone() } else { Vec::new() };
        let key = (key(with_user, &data.user), key(with_host, &data.host));
        drop(data);
        all.entry(key).or_default().push(t);
    }
    let mut rows = Vec::new();
    for ((user, host), sessions) in all {
        let who = with_user
            .then(|| text(user))
            .into_iter()
            .chain(with_host.then(|| text(host)))
            .collect();
        rows.extend(status(who, &sessions));
    }
    rows
}

fn variables_info(_: &mut Thd) -> Rows {
    let row = |var: &'static session::sys_vars::SysVar| {
        let state = var.state();
        let (min, max) = var.range_text().unwrap_or_else(|| ("0".into(), "0".into()));
        let set = |value: Value| if state.timestamp == 0 { Value::Null } else { value };
        let name = |name: &[u8]| if name.is_empty() { Value::Null } else { text(name) };
        vec![
            text(var.name),
            text(state.source.name()),
            text(&state.path),
            text(min),
            text(max),
            set(Value::Micros(state.timestamp)),
            set(name(&state.user)),
            set(name(&state.host)),
        ]
    };
    Ok(enumerate_sys_vars(false).map(row).collect())
}

fn variables_metadata(_: &mut Thd) -> Rows {
    let row = |var: &'static session::sys_vars::SysVar| {
        let (min, max) = var.range_text().unwrap_or_default();
        let scope = match () {
            () if var.is_session_only() => "SESSION_ONLY",
            () if var.is_global() => "GLOBAL",
            () => "SESSION",
        };
        let data_type = match var.data_type() {
            DataType::Integer => "Integer",
            DataType::Numeric => "Numeric",
            DataType::String => "String",
            DataType::Enumeration => "Enumeration",
            DataType::Boolean => "Boolean",
            DataType::Set => "Set",
        };
        vec![
            text(var.name),
            text(scope),
            text(data_type),
            text(min),
            text(max),
            text(&*var.comment),
        ]
    };
    Ok(enumerate_sys_vars(false).map(row).collect())
}

fn attributes(_: &mut Thd) -> Rows {
    let of = |var: &'static session::sys_vars::SysVar| {
        let attributes = var.state().attributes.into_iter();
        attributes
            .map(|(name, value)| vec![text(var.name), text(name), text(value)])
            .collect::<Vec<Row>>()
    };
    Ok(enumerate_sys_vars(true).flat_map(of).collect())
}

/// shortcut: of the session that asks only, since no other can see the variables of a session.
fn variables_by_thread(thd: &mut Thd) -> Rows {
    let Some(thread) = psi::current_thread() else {
        return Ok(Vec::new());
    };
    let row = |var: &'static session::sys_vars::SysVar| {
        let value = var.session_value(thd);
        vec![
            Value::Uint(thread.thread_internal_id),
            text(var.name),
            text(var.to_text(value)),
        ]
    };
    let own = enumerate_sys_vars(false).filter(|var| !var.is_global());
    Ok(own.map(row).collect())
}

/// `parse_length_encoded_string`, over the names and values that a client sent
fn connect_attrs(account: Option<(Vec<u8>, Vec<u8>)>) -> Vec<Row> {
    fn take<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
        let (&first, tail) = rest.split_first()?;
        let (length, tail) = match first {
            ..=250 => (usize::from(first), tail),
            252 => (
                usize::from(u16::from_le_bytes(tail.get(..2)?.try_into().ok()?)),
                &tail[2..],
            ),
            _ => return None,
        };
        let (text, tail) = tail.split_at_checked(length)?;
        *rest = tail;
        Some(text)
    }
    let mut rows = Vec::new();
    for thread in psi::threads() {
        let Some(id) = thread.processlist_id else { continue };
        let is_own = |(user, host): &(Vec<u8>, Vec<u8>)| {
            let is = |name: &Option<Box<[u8]>>, own: &[u8]| name.as_deref() == Some(own);
            thread.with_account(|a| a.is_some_and(|a| is(&a.user_name, user) && is(&a.host_name, host)))
        };
        if account.as_ref().is_some_and(|account| !is_own(account)) {
            continue;
        }
        let (attrs, cs) = &*thread.connect_attrs.lock();
        let mut rest = &attrs[..];
        let mut position = 0;
        while let (Some(name), value) = (take(&mut rest), take(&mut rest)) {
            let utf8 = |bytes: &[u8]| text(crate::events::in_utf8mb4(bytes, *cs));
            rows.push(vec![
                Value::Uint(id),
                utf8(name),
                value.filter(|v| !v.is_empty()).map_or(Value::Null, utf8),
                Value::Int(position),
            ]);
            position += 1;
        }
    }
    rows
}
