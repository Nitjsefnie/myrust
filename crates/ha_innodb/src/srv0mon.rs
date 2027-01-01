// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/srv/srv0mon.cc (innodb_counter_info), storage/innobase/handler/i_s.cc (i_s_metrics_fill).

//! The counters of `information_schema.INNODB_METRICS`.
//!
//! shortcut: nothing counts yet and `innodb_monitor_enable` and its like switch nothing, so that each shows 0 and what MySQL's are at the
//! start; to be filled when the modules of InnoDB have them.

use auth::check_global_access;
use perfschema::{Row, StateTable, Value, register, text};
use session::auth_acls::PROCESS_ACL;
use session::{Reported, Thd};
use std::sync::OnceLock;

/// `monitor_info_t`
struct MonitorInfo {
    monitor_name: &'static str,
    monitor_module: &'static str,
    monitor_type: &'static str,
    monitor_desc: &'static str,
}

impl MonitorInfo {
    fn is(&self, flag: &str) -> bool {
        self.monitor_type.split(' ').any(|f| f == flag)
    }
}

fn innodb_counter_info() -> impl Iterator<Item = MonitorInfo> {
    include_str!("innodb_metrics.tsv").lines().map(|line| {
        let mut parts = line.split('\t');
        let mut part = || parts.next().expect("four values");
        MonitorInfo {
            monitor_name: part(),
            monitor_module: part(),
            monitor_type: part(),
            monitor_desc: part(),
        }
    })
}

/// When those that count from the start were switched on
static STARTED: OnceLock<i64> = OnceLock::new();

pub fn init() {
    STARTED.get_or_init(|| (session::my_micro_time() / 1_000_000) as i64);
    register("INNODB_METRICS", StateTable::readonly(i_s_metrics_fill));
}

fn i_s_metrics_fill(thd: &mut Thd) -> Result<Vec<Row>, Reported> {
    check_global_access(thd, PROCESS_ACL)?;
    let started = *STARTED.get_or_init(|| 0);
    let elapsed = (session::my_micro_time() / 1_000_000) as i64 - started;
    let shown = innodb_counter_info().filter(|m| !(m.is("module") || m.is("hidden")));
    Ok(shown.map(|m| metric(&m, started, elapsed)).collect())
}

fn metric(m: &MonitorInfo, started: i64, elapsed: i64) -> Row {
    let is_on = m.is("default_on");
    let average = match is_on && elapsed > 0 && !(m.is("no_average") || m.is("set_owner") || m.is("display_current")) {
        true => Value::Double(0.0),
        false => Value::Null,
    };
    let zero = Value::Int(0);
    let mut row = vec![text(m.monitor_name), text(m.monitor_module)];
    row.extend([zero.clone(), Value::Null, Value::Null, average]);
    row.extend([zero, Value::Null, Value::Null, Value::Null]);
    let when = |on: bool, value: Value| if on { value } else { Value::Null };
    row.extend([when(is_on, Value::Datetime(started)), Value::Null]);
    row.extend([when(is_on, Value::Int(elapsed)), Value::Null]);
    row.push(text(if is_on { "enabled" } else { "disabled" }));
    row.push(text(match () {
        () if m.is("set_owner") => "set_owner",
        () if m.is("set_member") => "set_member",
        () if m.is("existing") => "status_counter",
        () if m.is("display_current") => "value",
        () => "counter",
    }));
    row.push(text(m.monitor_desc));
    row
}
