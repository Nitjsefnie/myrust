// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/system_variables.h (System_status_var), include/mysql/status_var.h, sql/sql_show.cc.

//! The status variables: `status_vars!` makes a counter and a line of the list from one definition. A session's counters
//! stand in `ThdShared`, so that `SHOW GLOBAL STATUS` can add them up while the sessions run.

pub use crate::status_vars_def::{COM_NAMES, GLOBAL_STATUS, GlobalStatus, SessionStatus};

use crate::sql_plugin::find_plugin;
use crate::status_vars_def::COUNTERS;
use crate::sys_vars::{CellF64, Value};
use crate::thd::Thd;
use std::collections::HashMap;
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// A counter that any thread may count up.
#[derive(Debug, Default)]
pub struct Counter(AtomicU64);

impl Counter {
    pub const fn new() -> Counter {
        Counter(AtomicU64::new(0))
    }
    pub fn get(&self) -> u64 {
        self.0.load(Relaxed)
    }
    pub fn set(&self, n: u64) {
        self.0.store(n, Relaxed)
    }
    pub fn add(&self, n: u64) {
        self.0.fetch_add(n, Relaxed);
    }
    pub fn sub(&self, n: u64) {
        self.0.fetch_sub(n, Relaxed);
    }
    pub fn raise_to(&self, n: u64) {
        self.0.fetch_max(n, Relaxed);
    }
}

/// A counter of one session: only its own thread counts, others read. So counting is a load and a store, no locked add.
#[derive(Debug, Default)]
pub struct SessionCounter(AtomicU64);

impl SessionCounter {
    pub const fn new() -> SessionCounter {
        SessionCounter(AtomicU64::new(0))
    }
    pub fn get(&self) -> u64 {
        self.0.load(Relaxed)
    }
    pub fn add(&self, n: u64) {
        self.0.store(self.0.load(Relaxed).wrapping_add(n), Relaxed)
    }
    pub fn set(&self, n: u64) {
        self.0.store(n, Relaxed)
    }
}

/// `enum_mysql_show_scope`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShowScope {
    Global,
    Session,
    All,
}

#[derive(Clone, Copy)]
pub(crate) enum Source {
    Session(fn(&SessionStatus) -> &SessionCounter),
    /// `true`: FLUSH STATUS sets it to 0.
    Global(fn(&GlobalStatus) -> &Counter, bool),
    /// `SHOW_FUNC`: a function that its owner registers.
    Read,
}

pub struct StatusVar {
    pub name: &'static str,
    pub scope: ShowScope,
    pub(crate) source: Source,
}

/// - `session`: a counter of `SessionStatus`;
/// - `global`: a counter of `GLOBAL_STATUS`, and whether FLUSH STATUS clears it;
/// - `read`: computed when it is asked for;
/// - `com`: the statements, `Com_…`.
macro_rules! status_vars {
    (
        session { $($s:ident: $ss:ident, $sn:literal;)* }
        global { $($g:ident: $gs:ident, $gn:literal, $gf:literal;)* }
        read { $($rn:literal: $rs:ident;)* }
        com { $($c:literal,)* }
    ) => {
        pub const COM_NAMES: &[&str] = &[$($c),*];

        /// `System_status_var`
        #[derive(Debug)]
        pub struct SessionStatus {
            $(pub $s: SessionCounter,)*
            /// By the place in `COM_NAMES`: `com_index`.
            pub com: [SessionCounter; COM_NAMES.len()],
            pub(crate) query_cost: crate::sys_vars::CellF64,
        }

        impl SessionStatus {
            pub const fn new() -> SessionStatus {
                SessionStatus {
                    $($s: SessionCounter::new(),)*
                    com: [const { SessionCounter::new() }; COM_NAMES.len()],
                    query_cost: crate::sys_vars::CellF64::new(0.0),
                }
            }
        }

        /// The counters of the whole server.
        #[derive(Debug)]
        pub struct GlobalStatus {
            $(pub $g: Counter,)*
        }

        pub static GLOBAL_STATUS: GlobalStatus = GlobalStatus { $($g: Counter::new(),)* };

        pub(crate) static COUNTERS: &[StatusVar] = &[
            $(StatusVar { name: $sn, scope: ShowScope::$ss, source: Source::Session(|s| &s.$s) },)*
            $(StatusVar { name: $gn, scope: ShowScope::$gs, source: Source::Global(|s| &s.$g, $gf) },)*
            $(StatusVar { name: $rn, scope: ShowScope::$rs, source: Source::Read },)*
        ];
    };
}
pub(crate) use status_vars;

impl Default for SessionStatus {
    fn default() -> Self {
        SessionStatus::new()
    }
}

/// The place of `Com_NAME` in `SessionStatus::com`.
pub const fn com_index(name: &str) -> usize {
    let mut i = 0;
    while i < COM_NAMES.len() {
        let (a, b) = (COM_NAMES[i].as_bytes(), name.as_bytes());
        let mut same = a.len() == b.len();
        let mut j = 0;
        while same && j < a.len() {
            same = a[j] == b[j];
            j += 1;
        }
        if same {
            return i;
        }
        i += 1;
    }
    panic!("no such Com_ counter")
}

impl SessionStatus {
    /// `Last_query_cost`, the one that is no whole number.
    pub fn last_query_cost(&self) -> &CellF64 {
        &self.query_cost
    }

    fn counters(&self) -> impl Iterator<Item = &SessionCounter> {
        let named = COUNTERS
            .iter()
            .filter(|v| v.scope == ShowScope::All)
            .filter_map(|v| match v.source {
                Source::Session(get) => Some(get(self)),
                _ => None,
            });
        named.chain(&self.com)
    }

    /// `add_to_status`: counts these into `sum`, which one thread at a time may change.
    pub fn add_to(&self, sum: &SessionStatus) {
        for (from, to) in self.counters().zip(sum.counters()) {
            to.add(from.get());
        }
    }

    pub fn clear(&self) {
        self.counters().for_each(|c| c.set(0));
    }
}

pub type StatusReadFn = fn(&mut Thd) -> Value;
static READERS: RwLock<Option<HashMap<&'static str, StatusReadFn>>> = RwLock::new(None);

/// Brings the function of a computed status variable; without one it is 0.
pub fn register_status(name: &'static str, f: StatusReadFn) {
    assert!(COUNTERS.iter().any(|v| v.name == name), "{name} is no status variable");
    READERS
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_default()
        .insert(name, f);
}

/// A status variable that comes and goes with a component or plugin
pub type LoadableStatus = (&'static str, fn() -> Value);

static LOADED: RwLock<Vec<(&'static str, &'static [LoadableStatus])>> = RwLock::new(Vec::new());

/// `register_variable`, `unregister_variable` of a component: `vars` from now on, or none any more.
pub fn set_loadable_status(owner: &'static str, vars: &'static [LoadableStatus]) {
    let mut loaded = LOADED.write().unwrap_or_else(|e| e.into_inner());
    loaded.retain(|(o, _)| *o != owner);
    if !vars.is_empty() {
        loaded.push((owner, vars));
    }
}

/// The status variables of a scope, in the order of SHOW STATUS. In global scope a session's counters are the ones of
/// `sum`: the finished sessions and all that run.
pub fn show_status(thd: &mut Thd, sum: Option<&SessionStatus>) -> Vec<(String, Value)> {
    let shared = thd.shared.clone();
    let own = sum.unwrap_or(&shared.status);
    let mut rows = Vec::with_capacity(COUNTERS.len() + COM_NAMES.len());
    // A session sees the global ones too.
    // A plugin that is switched off has none.
    let is_mysqlx_off = find_plugin("mysqlx").is_some_and(|plugin| !plugin.is_active());
    for var in COUNTERS
        .iter()
        .filter(|v| sum.is_none() || v.scope != ShowScope::Session)
        .filter(|v| !is_mysqlx_off || !v.name.starts_with("Mysqlx_"))
    {
        let value = match var.source {
            Source::Session(_) if var.name == "Last_query_cost" => Value::Double(own.query_cost.get()),
            Source::Session(get) => Value::Uint(get(own).get()),
            Source::Global(get, _) => Value::Uint(get(&GLOBAL_STATUS).get()),
            Source::Read => {
                let read = READERS
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .and_then(|r| r.get(var.name).copied());
                read.map_or(Value::Uint(0), |f| f(thd))
            }
        };
        rows.push((var.name.to_string(), value));
    }
    rows.extend(
        COM_NAMES
            .iter()
            .zip(&own.com)
            .map(|(n, c)| (format!("Com_{n}"), Value::Uint(c.get()))),
    );
    let loaded = LOADED.read().unwrap_or_else(|e| e.into_inner()).clone();
    let loaded = loaded.iter().flat_map(|(_, vars)| *vars);
    rows.extend(loaded.map(|(name, read)| (name.to_string(), read())));
    rows.sort_by_cached_key(|r| list_name(&r.0));
    rows
}

/// The counters that every session has: what `status_by_thread` and the like show.
pub fn session_counters(of: &SessionStatus) -> Vec<(String, Value)> {
    let own = COUNTERS.iter().filter_map(|var| match var.source {
        Source::Session(_) if var.name == "Last_query_cost" => None,
        Source::Session(get) => Some((var.name.to_string(), Value::Uint(get(of).get()))),
        _ => None,
    });
    let commands = COM_NAMES.iter().zip(&of.com);
    own.chain(commands.map(|(n, c)| (format!("Com_{n}"), Value::Uint(c.get()))))
        .collect()
}

/// MySQL sorts the outer list only: an array such as `Com` stands in it under its own name and keeps its order.
fn list_name(name: &str) -> String {
    let arrays = ["Com", "Innodb", "Mysqlx", "Performance_schema"];
    let array = arrays
        .iter()
        .find(|a| name.strip_prefix(*a).is_some_and(|r| r.starts_with('_')));
    let array = array.filter(|_| name != "Com_stmt_reprepare");
    array.copied().unwrap_or(name).to_string()
}

/// FLUSH STATUS, for the counters of the server.
pub fn flush_global_status() {
    for var in COUNTERS {
        if let Source::Global(get, true) = var.source {
            get(&GLOBAL_STATUS).set(0);
        }
    }
}
