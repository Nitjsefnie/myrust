// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/innobase/srv/srv0mon.cc (innodb_counter_info, srv_mon_set_module_control),
// storage/innobase/handler/i_s.cc (i_s_metrics_fill), storage/innobase/handler/ha_innodb.cc (innodb_monitor_validate, innodb_monitor_update).

//! The counters of `information_schema.INNODB_METRICS`, and the variables that switch them.
//!
//! shortcut: nothing counts yet, so that each shows 0; to be filled when the modules of InnoDB have them.

use auth::check_global_access;
use perfschema::{Row, StateTable, Value, register, text};
use session::auth_acls::PROCESS_ACL;
use session::set_var::{Refusal, SetValue, SetVar};
use session::sys_vars::Value as SysVarValue;
use session::sys_vars_hooks::{register_check, register_update};
use session::{GLOBAL, Reported, Severity, Thd};
use std::sync::{LazyLock, Mutex, MutexGuard};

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

/// `monitor_set_tbl` and the times of `monitor_value_t`, in seconds; 0: not yet
#[derive(Clone, Copy, Default)]
struct MonitorState {
    is_on: bool,
    start_time: i64,
    stop_time: i64,
    reset_time: i64,
}

/// `mon_option_t`
#[derive(Clone, Copy, PartialEq, Eq)]
enum MonOption {
    TurnOn,
    TurnOff,
    Reset,
    ResetAll,
}

/// By the numbers that the counters have in the list; those that are on at the start are (`srv_mon_default_on`).
static STATES: LazyLock<Mutex<Vec<MonitorState>>> = LazyLock::new(|| {
    let at_start = |m: MonitorInfo| match m.is("default_on") {
        true => MonitorState {
            is_on: true,
            start_time: now(),
            ..MonitorState::default()
        },
        false => MonitorState::default(),
    };
    Mutex::new(innodb_counter_info().map(at_start).collect())
});

fn now() -> i64 {
    (session::my_micro_time() / 1_000_000) as i64
}

fn states() -> MutexGuard<'static, Vec<MonitorState>> {
    STATES.lock().unwrap_or_else(|e| e.into_inner())
}

impl MonitorState {
    fn set(&mut self, option: MonOption) {
        match option {
            MonOption::TurnOn => (self.is_on, self.start_time) = (true, now()),
            MonOption::TurnOff => (self.is_on, self.stop_time) = (false, now()),
            MonOption::Reset => self.reset_time = now(),
            // Not of one that is on.
            MonOption::ResetAll if self.is_on => {}
            MonOption::ResetAll => *self = MonitorState::default(),
        }
    }
}

/// `srv_mon_set_module_control`: all counters of a module, or of all modules.
fn set_module(module: usize, option: MonOption) {
    let all: Vec<MonitorInfo> = innodb_counter_info().collect();
    let is_all = all[module].monitor_name == "all";
    let of_group = all[module].is("group_module");
    let start = match () {
        () if is_all => 1,
        () if of_group => module,
        () => module + 1,
    };
    let mut states = states();
    for i in start..all.len() {
        if all[i].is("module") && !(of_group && i == module) {
            if !is_all {
                break;
            }
            if !all[i].is("group_module") {
                continue;
            }
        }
        if !(states[i].is_on && option == MonOption::TurnOn) {
            states[i].set(option);
        }
    }
}

fn matches(name: &str, pattern: &[u8]) -> bool {
    let cs = strings::my_charset_utf8mb3_general_ci;
    cs.wildcmp(name.as_bytes(), pattern, b'\\'.into(), b'_'.into(), b'%'.into()) == 0
}

/// `innodb_monitor_id_by_name_get`, for a name without a wildcard
fn id_by_name(name: &[u8]) -> Option<usize> {
    innodb_counter_info().position(|m| m.monitor_name.as_bytes().eq_ignore_ascii_case(name))
}

/// `innodb_monitor_validate`: the variable gets the name as the counter has it, and keeps what it was for a pattern.
fn innodb_monitor_validate(_: &mut Thd, set: &mut SetVar) -> Result<(), Refusal> {
    let SetValue::Str(name) = &set.value else {
        return match set.value {
            SetValue::Default => Ok(()),
            _ => Err(Refusal::WrongValue),
        };
    };
    if name.contains(&b'%') {
        let old = match set.var.name {
            "innodb_monitor_enable" => GLOBAL.innodb_monitor_enable.get(),
            "innodb_monitor_disable" => GLOBAL.innodb_monitor_disable.get(),
            "innodb_monitor_reset" => GLOBAL.innodb_monitor_reset.get(),
            _ => GLOBAL.innodb_monitor_reset_all.get(),
        };
        set.save = old.map_or(SysVarValue::Null, SysVarValue::Str);
        let is_any = innodb_counter_info().any(|m| matches(m.monitor_name, name));
        return if is_any { Ok(()) } else { Err(Refusal::WrongValue) };
    }
    let found = id_by_name(name).and_then(|id| innodb_counter_info().nth(id));
    match found {
        Some(m) if m.is("module") || !m.is("group_module") => {
            set.save = SysVarValue::Str(m.monitor_name.as_bytes().into());
            Ok(())
        }
        _ => Err(Refusal::WrongValue),
    }
}

/// `innodb_monitor_update`, `innodb_monitor_update_wildcard`
fn innodb_monitor_update(name: &[u8], option: MonOption) {
    if name.contains(&b'%') {
        for (i, m) in innodb_counter_info().enumerate() {
            if matches(m.monitor_name, name) {
                if m.is("group_module") {
                    set_module(i, option);
                } else if !m.is("module") {
                    states()[i].set(option);
                }
            }
        }
        return;
    }
    let Some(id) = id_by_name(name) else { return };
    let is_module = innodb_counter_info().nth(id).is_some_and(|m| m.is("module"));
    let is_on = states()[id].is_on;
    match is_module {
        // One that is on has to be turned off before.
        _ if is_on && option == MonOption::TurnOn => {}
        true => set_module(id, option),
        false => states()[id].set(option),
    }
}

fn update(thd: &mut Thd, set: &SetVar, option: MonOption) -> Result<(), Reported> {
    if let SetValue::Str(name) = &set.value {
        innodb_monitor_update(name, option);
    } else {
        let text = "Default value is not defined for this set option. Please specify correct counter or module name.";
        thd.push_warning_text(Severity::Warning, errors::ER_NO_DEFAULT, text.into());
    }
    Ok(())
}

pub fn init() {
    LazyLock::force(&STATES);
    register("INNODB_METRICS", StateTable::readonly(i_s_metrics_fill));
    register_check("innodb_monitor_validate", innodb_monitor_validate);
    register_update("innodb_enable_monitor_update", |thd, set, _| {
        update(thd, set, MonOption::TurnOn)
    });
    register_update("innodb_disable_monitor_update", |thd, set, _| {
        update(thd, set, MonOption::TurnOff)
    });
    register_update("innodb_reset_monitor_update", |thd, set, _| {
        update(thd, set, MonOption::Reset)
    });
    register_update("innodb_reset_all_monitor_update", |thd, set, _| {
        update(thd, set, MonOption::ResetAll)
    });
    // `innodb_enable_monitor_at_startup`
    if let Some(names) = GLOBAL.innodb_monitor_enable.get() {
        for name in names.split(|c| b" ;,".contains(c)).filter(|name| !name.is_empty()) {
            innodb_monitor_update(name, MonOption::TurnOn);
        }
    }
}

fn i_s_metrics_fill(thd: &mut Thd) -> Result<Vec<Row>, Reported> {
    check_global_access(thd, PROCESS_ACL)?;
    let (now, states) = (now(), states().clone());
    let all = innodb_counter_info().zip(states);
    let shown = all.filter(|(m, _)| !(m.is("module") || m.is("hidden")));
    Ok(shown.map(|(m, state)| metric(&m, state, now)).collect())
}

fn metric(m: &MonitorInfo, state: MonitorState, now: i64) -> Row {
    let has_average = !(m.is("no_average") || m.is("set_owner") || m.is("display_current"));
    let until = if state.is_on { now } else { state.stop_time };
    let since = |start: i64| (start != 0).then_some(until - start);
    let average = |time: Option<i64>| match time {
        Some(1..) if has_average => Value::Double(0.0),
        _ => Value::Null,
    };
    let when = |shown: bool, time: i64| match shown && time != 0 {
        true => Value::Datetime(time),
        false => Value::Null,
    };
    let zero = Value::Int(0);
    let elapsed = since(state.start_time);
    let mut row = vec![text(m.monitor_name), text(m.monitor_module)];
    row.extend([zero.clone(), Value::Null, Value::Null, average(elapsed)]);
    row.extend([zero, Value::Null, Value::Null, average(since(state.reset_time))]);
    row.extend([when(true, state.start_time), when(!state.is_on, state.stop_time)]);
    row.extend([
        elapsed.map_or(Value::Null, Value::Int),
        when(state.is_on, state.reset_time),
    ]);
    row.push(text(if state.is_on { "enabled" } else { "disabled" }));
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
