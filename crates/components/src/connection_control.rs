// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, components/connection_control/*.cc, plugin/connection_control/*.cc.

//! Who fails to log in several times waits longer each time. The component and the older plugin are two installations of the same: each has
//! its variables and its own list of the accounts.

use crate::{Component, Parts};
use error_log::{WARNING_LEVEL, log_plugin_message};
use errors::{ER_CONNECTION_CONTROL_VARIABLE_REGISTRATION_FAILED, ER_SERVER_WARN_DEPRECATED};
use parking_lot::RwLock;
use perfschema::{LoadableTable, Row, StateTable, add_table, remove_table, text};
use session::services::CONNECTION_EVENTS;
use session::set_var::{Refusal, SetVar, VarType};
use session::stages::stage_waiting_in_connection_control_plugin;
use session::sys_vars::ArgType::{OptArg, ReqArg};
use session::sys_vars::{CellBool, CellI64, P, Value};
use session::sys_vars_hooks::{register_check, register_update};
use session::{Reported, Thd, loadable_variables};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
use std::time::Duration;

const MIN_DELAY: i64 = 1000;
const MAX: i64 = i32::MAX as i64;

loadable_variables! {
    ComponentVariables, COMPONENT_VARIABLES, COMPONENT_DEFINITIONS, "component_connection_control", "component_connection_control.";
    exempt_unknown_users: Bool() = false, P.cmd(OptArg),
        "Skip delay for unknown users (like load balancer checking service availability). Default is OFF.";
    failed_connections_threshold: Longlong(0, MAX, 1) = 3,
        P.cmd(ReqArg).check("connection_control::check").update("connection_control::threshold_update"),
        "Failed connection threshold to trigger delay. Default is 3.";
    max_connection_delay: Longlong(MIN_DELAY, MAX, 1) = MAX, P.cmd(ReqArg).check("connection_control::check"),
        "Maximum delay in msec to be introduced. Default is 2147483647.";
    min_connection_delay: Longlong(MIN_DELAY, MAX, 1) = MIN_DELAY, P.cmd(ReqArg).check("connection_control::check"),
        "Maximum delay in msec to be introduced. Default is 1000.";
}

loadable_variables! {
    PluginVariables, PLUGIN_VARIABLES, PLUGIN_DEFINITIONS, "CONNECTION_CONTROL", "connection_control_";
    exempt_unknown_users: Bool() = false, P.cmd(OptArg),
        "Skip delay for unknown users (like load balancer checking service availability). Default is OFF.";
    failed_connections_threshold: Longlong(0, MAX, 1) = 3,
        P.cmd(ReqArg).check("connection_control::check").update("connection_control::threshold_update"),
        "Failed connection threshold to trigger delay. Default is 3.";
    max_connection_delay: Longlong(MIN_DELAY, MAX, 1) = MAX, P.cmd(ReqArg).check("connection_control::check"),
        "Maximum delay to be introduced. Default is 2147483647.";
    min_connection_delay: Longlong(MIN_DELAY, MAX, 1) = MIN_DELAY, P.cmd(ReqArg).check("connection_control::check"),
        "Maximum delay to be introduced. Default is 1000.";
}

/// One of the two: `Connection_delay_action`, `Failed_attempts_list_imp`, the statistics
struct Installation {
    threshold: &'static CellI64,
    min_delay: &'static CellI64,
    max_delay: &'static CellI64,
    exempt_unknown_users: &'static CellBool,
    delay_generated: AtomicI64,
    exempted_users: AtomicI64,
    failed_attempts: RwLock<BTreeMap<String, u64>>,
}

static OF_COMPONENT: Installation = Installation {
    threshold: &COMPONENT_VARIABLES.failed_connections_threshold,
    min_delay: &COMPONENT_VARIABLES.min_connection_delay,
    max_delay: &COMPONENT_VARIABLES.max_connection_delay,
    exempt_unknown_users: &COMPONENT_VARIABLES.exempt_unknown_users,
    delay_generated: AtomicI64::new(0),
    exempted_users: AtomicI64::new(0),
    failed_attempts: RwLock::new(BTreeMap::new()),
};

static OF_PLUGIN: Installation = Installation {
    threshold: &PLUGIN_VARIABLES.failed_connections_threshold,
    min_delay: &PLUGIN_VARIABLES.min_connection_delay,
    max_delay: &PLUGIN_VARIABLES.max_connection_delay,
    exempt_unknown_users: &PLUGIN_VARIABLES.exempt_unknown_users,
    delay_generated: AtomicI64::new(0),
    exempted_users: AtomicI64::new(0),
    failed_attempts: RwLock::new(BTreeMap::new()),
};

/// How often a connection was delayed (`opt_option_tracker_usage_connection_control_component`)
static USAGE: AtomicI64 = AtomicI64::new(0);

pub static COMPONENT: Component = Component {
    file: "component_connection_control",
    name: "mysql:connection_control",
    provides: &["event_tracking_connection.connection_control"],
    requires: &[],
    registration_failed: ER_CONNECTION_CONTROL_VARIABLE_REGISTRATION_FAILED,
    parts: Parts {
        owner: "component_connection_control",
        system_variables: COMPONENT_DEFINITIONS,
        status_variables: &[
            ("Component_connection_control_delay_generated", || {
                Value::Int(OF_COMPONENT.delay_generated.load(Relaxed))
            }),
            ("Component_connection_control_exempted_unknown_users", || {
                Value::Int(OF_COMPONENT.exempted_users.load(Relaxed))
            }),
            ("option_tracker_usage:Connection control component", || {
                Value::Int(USAGE.load(Relaxed))
            }),
        ],
        instruments: &[
            "wait/synch/mutex/conn_delay/connection_delay_mutex",
            "wait/synch/rwlock/conn_delay/connection_event_delay_lock",
            "wait/synch/cond/conn_delay/connection_delay_wait_condition",
            "memory/connection_control/component",
        ],
        init: |_| {
            CONNECTION_EVENTS.register("component_connection_control", |thd, status| {
                if OF_COMPONENT.notify_event(thd, status) {
                    USAGE.fetch_add(1, Relaxed);
                }
            });
            add_table(&COMPONENT_TABLE);
            Ok(())
        },
        deinit: |_| {
            remove_table(&COMPONENT_TABLE);
            CONNECTION_EVENTS.unregister("component_connection_control");
            OF_COMPONENT.reset();
        },
    },
};

pub static PLUGIN: Parts = Parts {
    owner: "CONNECTION_CONTROL",
    system_variables: PLUGIN_DEFINITIONS,
    status_variables: &[
        ("Connection_control_delay_generated", || {
            Value::Int(OF_PLUGIN.delay_generated.load(Relaxed))
        }),
        ("Connection_control_exempted_unknown_users", || {
            Value::Int(OF_PLUGIN.exempted_users.load(Relaxed))
        }),
    ],
    instruments: &[
        "wait/synch/mutex/conn_delay/connection_delay_mutex",
        "wait/synch/rwlock/conn_delay/connection_event_delay_lock",
        "wait/synch/cond/conn_delay/connection_delay_wait_condition",
        "stage/conn_delay/Waiting in connection_control plugin",
    ],
    init: |_| {
        let args = [
            "connection_control plugin".into(),
            "component_connection_control".into(),
        ];
        log_plugin_message(WARNING_LEVEL, ER_SERVER_WARN_DEPRECATED, "CONNECTION_CONTROL", &args);
        CONNECTION_EVENTS.register("CONNECTION_CONTROL", |thd, status| {
            OF_PLUGIN.notify_event(thd, status);
        });
        Ok(())
    },
    deinit: |_| {
        CONNECTION_EVENTS.unregister("CONNECTION_CONTROL");
        OF_PLUGIN.reset();
    },
};

static COMPONENT_TABLE: LoadableTable = LoadableTable {
    schema: "performance_schema",
    name: "connection_control_failed_login_attempts",
    definition: "(USERHOST VARCHAR(6553) NOT NULL, FAILED_ATTEMPTS INT NOT NULL) CHARSET=utf8mb4",
};

static PLUGIN_TABLE: LoadableTable = LoadableTable {
    schema: "information_schema",
    name: "CONNECTION_CONTROL_FAILED_LOGIN_ATTEMPTS",
    definition: "(USERHOST VARCHAR(357) NOT NULL DEFAULT '', FAILED_ATTEMPTS INT UNSIGNED NOT NULL DEFAULT 0) CHARSET=utf8mb3",
};

/// The plugin that has nothing but the table
pub static PLUGIN_OF_TABLE: Parts = Parts {
    owner: PLUGIN_TABLE.name,
    system_variables: &[],
    status_variables: &[],
    instruments: &[],
    init: |_| {
        add_table(&PLUGIN_TABLE);
        Ok(())
    },
    deinit: |_| remove_table(&PLUGIN_TABLE),
};

impl Installation {
    /// The accounts that have failed to log in, and how often
    fn rows(&self) -> Vec<Row> {
        let row = |(userhost, count): (&String, &u64)| vec![text(userhost), perfschema::Value::Uint(*count)];
        self.failed_attempts.read().iter().map(row).collect()
    }
}

fn of(set: &SetVar) -> &'static Installation {
    match set.var.name.starts_with("component_") {
        true => &OF_COMPONENT,
        false => &OF_PLUGIN,
    }
}

/// `check_failed_connections_threshold`, `check_min_connection_delay`, `check_max_connection_delay`: a value out of range is an error, and
/// the least delay is not above the greatest.
fn check(_: &mut Thd, set: &mut SetVar) -> Result<(), Refusal> {
    let given = match &set.value {
        session::set_var::SetValue::Int(v) => *v,
        session::set_var::SetValue::Uint(v) => i64::try_from(*v).unwrap_or(i64::MAX),
        _ => match set.save {
            Value::Int(v) => v,
            _ => return Err(Refusal::WrongValue),
        },
    };
    let of = of(set);
    let allowed = match set.var.name {
        name if name.ends_with("threshold") => 0..=MAX,
        name if name.ends_with("min_connection_delay") => MIN_DELAY..=of.max_delay.get(),
        _ => of.min_delay.get()..=MAX,
    };
    if !allowed.contains(&given) {
        return Err(Refusal::WrongValue);
    }
    set.save = Value::Int(given);
    Ok(())
}

/// A new threshold begins to count anew.
fn threshold_update(_: &mut Thd, set: &SetVar, _: VarType) -> Result<(), Reported> {
    of(set).reset();
    Ok(())
}

pub(crate) fn init() {
    register_check("connection_control::check", check);
    register_update("connection_control::threshold_update", threshold_update);
    perfschema::register(COMPONENT_TABLE.name, StateTable::readonly(|_| Ok(OF_COMPONENT.rows())));
    perfschema::register(PLUGIN_TABLE.name, StateTable::readonly(|_| Ok(OF_PLUGIN.rows())));
}

/// `make_hash_key`: the account that was found, or else what the client said
fn userhost(thd: &Thd) -> String {
    let ctx = &thd.security_ctx;
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    if !ctx.proxy_user.is_empty() {
        return text(&ctx.proxy_user);
    }
    let (user, host) = match (&ctx.priv_user[..], &ctx.priv_host[..]) {
        (b"", b"") if ctx.host.is_empty() => (&ctx.user, &ctx.ip),
        (b"", b"") => (&ctx.user, &ctx.host),
        _ => (&ctx.priv_user, &ctx.priv_host),
    };
    format!("'{}'@'{}'", text(user), text(host))
}

impl Installation {
    fn reset(&self) {
        self.failed_attempts.write().clear();
        self.delay_generated.store(0, Relaxed);
        self.exempted_users.store(0, Relaxed);
    }

    /// `Connection_delay_action::notify_event`. Returns whether the client has waited.
    fn notify_event(&self, thd: &mut Thd, status: u32) -> bool {
        let threshold = self.threshold.get();
        if threshold <= 0 {
            return false;
        }
        let ctx = &thd.security_ctx;
        // `is_unauthenticated_connection`
        let is_unknown = [&ctx.proxy_user, &ctx.priv_user, &ctx.user]
            .iter()
            .all(|user| user.is_empty());
        if status != 0 && self.exempt_unknown_users.get() && is_unknown {
            self.exempted_users.fetch_add(1, Relaxed);
            return false;
        }
        let userhost = userhost(thd);
        let count = self.failed_attempts.read().get(&userhost).copied().unwrap_or(0) as i64;
        let waits = count >= threshold;
        if waits {
            self.delay_generated.fetch_add(1, Relaxed);
            // `get_wait_time`
            let wanted = (count + 1 - threshold).saturating_mul(1000);
            let delay = wanted.clamp(self.min_delay.get(), self.max_delay.get().max(self.min_delay.get()));
            thd.sleep_unless_killed(
                stage_waiting_in_connection_control_plugin,
                Duration::from_millis(delay as u64),
            );
        }
        let mut attempts = self.failed_attempts.write();
        match status {
            0 => {
                attempts.remove(&userhost);
            }
            _ => *attempts.entry(userhost).or_default() += 1,
        }
        waits
    }
}
