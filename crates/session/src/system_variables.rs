// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/system_variables.h, sql/set_var.cc, sql/sql_plugin.cc.

//! The registry: finds a variable by its name, knows where its value came from, and reads it.

pub use crate::sys_vars_def::{GLOBAL, GlobalVariables, SystemVariables};

use crate::sql_plugin::find_plugin;
use crate::sys_vars::{Access, Kind, SysVar, Value};
use crate::sys_vars_def::{ALIASES, DEFINITIONS};
use crate::sys_vars_hooks::read_special;
use crate::thd::Thd;
use std::collections::HashMap;
use std::sync::{LazyLock, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// A new session starts with the global values.
impl Default for SystemVariables {
    fn default() -> Self {
        global_system_variables().clone()
    }
}

static GLOBAL_SYSTEM_VARIABLES: RwLock<SystemVariables> = RwLock::new(SystemVariables::DEFAULT);

/// The global values of the variables that have a session value too (`global_system_variables`).
pub fn global_system_variables() -> RwLockReadGuard<'static, SystemVariables> {
    GLOBAL_SYSTEM_VARIABLES.read().unwrap_or_else(|e| e.into_inner())
}

pub fn global_system_variables_mut() -> RwLockWriteGuard<'static, SystemVariables> {
    GLOBAL_SYSTEM_VARIABLES.write().unwrap_or_else(|e| e.into_inner())
}

/// `enum_variable_source`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VariableSource {
    #[default]
    Compiled,
    Global,
    Server,
    Explicit,
    Extra,
    User,
    Login,
    CommandLine,
    Persisted,
    Dynamic,
}

impl VariableSource {
    pub fn name(self) -> &'static str {
        const NAMES: [&str; 10] = [
            "COMPILED",
            "GLOBAL",
            "SERVER",
            "EXPLICIT",
            "EXTRA",
            "USER",
            "LOGIN",
            "COMMAND_LINE",
            "PERSISTED",
            "DYNAMIC",
        ];
        NAMES[self as usize]
    }
}

/// What of a variable changes while the server runs, its value aside.
#[derive(Clone, Debug, Default)]
pub struct VarState {
    pub source: VariableSource,
    pub path: String,
    pub user: Vec<u8>,
    pub host: Vec<u8>,
    /// Microseconds since 1970; 0 as long as nobody has set it.
    pub timestamp: u64,
    /// `update_default`: a default computed at the start.
    pub default: Option<Value>,
    /// `--maximum-NAME`: the greatest value a session may take (`max_system_variables`).
    pub maximum: Option<Value>,
    /// `m_global_attributes`
    pub attributes: Vec<(String, String)>,
}

struct Registry {
    vars: Vec<SysVar>,
    by_name: HashMap<&'static str, usize>,
    states: Vec<RwLock<VarState>>,
}

/// The variables of components and plugins that INSTALL brings: known from the start, there as long as their owner is.
static LOADABLE: RwLock<Vec<&'static [SysVar]>> = RwLock::new(Vec::new());

/// Who of them is installed
static INSTALLED: RwLock<Vec<&'static str>> = RwLock::new(Vec::new());

/// Before anything reads a variable.
pub fn add_loadable(vars: &'static [SysVar]) {
    LOADABLE.write().unwrap_or_else(|e| e.into_inner()).push(vars);
}

/// The variables of an owner appear, or go.
pub fn set_installed(owner: &'static str, is_installed: bool) {
    let mut installed = INSTALLED.write().unwrap_or_else(|e| e.into_inner());
    installed.retain(|o| *o != owner);
    if is_installed {
        installed.push(owner);
    }
}

pub fn is_installed(owner: &str) -> bool {
    INSTALLED.read().unwrap_or_else(|e| e.into_inner()).contains(&owner)
}

/// The variables of one owner, whether it is installed or not, in the order in which it registers them
pub fn variables_of(owner: &'static str) -> impl Iterator<Item = &'static SysVar> {
    let loadable = LOADABLE.read().unwrap_or_else(|e| e.into_inner()).clone();
    let own = loadable.into_iter().flatten().filter(move |v| v.props.plugin == owner);
    own.filter_map(|v| find_definition(v.name))
}

static REGISTRY: LazyLock<Registry> = LazyLock::new(|| {
    let mut vars = DEFINITIONS.to_vec();
    let loadable = LOADABLE.read().unwrap_or_else(|e| e.into_inner());
    vars.extend(loadable.iter().copied().flatten().cloned());
    for &(name, base) in ALIASES {
        let mut alias = vars
            .iter()
            .find(|v| v.name == base)
            .expect("an alias has a base")
            .clone();
        alias.name = name;
        alias.alias_of = Some(base);
        alias.props.deprecated = Some(base);
        alias.comment = format!("This option is deprecated. Use {base} instead.").into();
        vars.push(alias);
    }
    vars.sort_by_key(|v| v.name);
    let by_name = vars.iter().enumerate().map(|(i, v)| (v.name, i)).collect();
    let states = vars.iter().map(|_| RwLock::default()).collect();
    Registry { vars, by_name, states }
});

/// The variables of a plugin that is not active are options only, as those of the NDB engine, which is not here.
fn is_active(var: &SysVar) -> bool {
    let plugin = var.props.plugin;
    !var.is_option_only()
        && (plugin.is_empty() || find_plugin(plugin).is_some_and(|p| p.is_active()) || is_installed(plugin))
}

/// Every definition, hidden ones and options of inactive plugins too, sorted by name: for the command line.
pub fn all_definitions() -> &'static [SysVar] {
    &REGISTRY.vars
}

/// A definition by its lower-case name, hidden or not.
pub fn find_definition(name: &str) -> Option<&'static SysVar> {
    REGISTRY.by_name.get(name).map(|&i| &REGISTRY.vars[i])
}

/// `intern_find_sys_var`: in any case; `None` for what SQL cannot name.
pub fn find_sys_var(name: &[u8]) -> Option<&'static SysVar> {
    let name = std::str::from_utf8(name).ok()?.to_ascii_lowercase();
    find_definition(&name).filter(|v| is_active(v) && !v.not_visible())
}

/// `enumerate_sys_vars`, sorted: for a session all variables, for `global` those with a global value.
pub fn enumerate_sys_vars(global: bool) -> impl Iterator<Item = &'static SysVar> {
    REGISTRY
        .vars
        .iter()
        .filter(move |v| is_active(v) && !v.not_visible() && !(global && v.is_session_only()))
}

impl SysVar {
    /// The variable itself, for an alias of one: source, user and default are kept there.
    pub fn base(&'static self) -> &'static SysVar {
        self.alias_of.and_then(find_definition).unwrap_or(self)
    }

    fn state_lock(&'static self) -> &'static RwLock<VarState> {
        &REGISTRY.states[REGISTRY.by_name[self.base().name]]
    }

    pub fn state(&'static self) -> VarState {
        self.state_lock().read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn change_state(&'static self, change: impl FnOnce(&mut VarState)) {
        change(&mut self.state_lock().write().unwrap_or_else(|e| e.into_inner()))
    }

    /// `get_default`
    pub fn compiled_default(&'static self) -> Value {
        let state = self.state_lock().read().unwrap_or_else(|e| e.into_inner());
        state.default.clone().unwrap_or_else(|| self.default.clone())
    }

    /// `global_value_ptr`, as it is stored.
    pub fn global_value(&'static self, thd: &mut Thd) -> Value {
        match self.access {
            // `gtid_purged`: the binary log knows it.
            Access::Global { .. } if matches!(self.kind, Kind::Gtid()) => read_special(self, thd, true),
            Access::Global { .. } | Access::Session { .. } => self.stored_global_value(),
            Access::Special => read_special(self, thd, true),
        }
    }

    /// The global value of a variable that has a place of its own.
    pub fn stored_global_value(&self) -> Value {
        match self.access {
            Access::Global { get, .. } => get(),
            Access::Session { get, .. } => self.unpack(get(&global_system_variables())),
            Access::Special => Value::Null,
        }
    }

    /// `session_value_ptr`; the global value where the session has none.
    pub fn session_value(&'static self, thd: &mut Thd) -> Value {
        match self.access {
            Access::Session { get, .. } => self.unpack(get(&thd.variables)),
            Access::Global { .. } => self.global_value(thd),
            Access::Special => read_special(self, thd, false),
        }
    }

    /// Puts a checked value into its place, without `on_update`.
    pub fn store_global(&self, value: &Value) {
        match self.access {
            Access::Global { put, .. } => put(value),
            Access::Session { .. } => self.store_in(&mut global_system_variables_mut(), value),
            Access::Special => {}
        }
    }

    /// The same for the value of one session.
    pub fn store_in(&self, vars: &mut SystemVariables, value: &Value) {
        let Access::Session { put, .. } = self.access else {
            return;
        };
        match self.kind {
            Kind::Bit(mask, reverse) => {
                let on = (value.as_u64() != 0) != reverse;
                let bits = vars.option_bits;
                put(vars, &Value::Uint(if on { bits | mask } else { bits & !mask }));
            }
            _ => put(vars, value),
        }
    }
}
