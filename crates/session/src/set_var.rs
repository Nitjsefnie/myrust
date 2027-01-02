// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/set_var.cc, sql/sys_vars.h (do_check), mysys/my_getopt.cc (…_limit_value),
// sql/strfunc.cc, mysys/typelib.cc.

//! `SET`: checks a value against its variable and stores it, with MySQL's errors and warnings.

use crate::charset::CollationId;
use crate::keycaches::{DEFAULT_KEY_CACHE, KEY_CACHE_VARIABLES};
use crate::persisted_variable::persist_variable;
use crate::sql_error::{Reported, Severity, SqlCondition};
use crate::sql_mode::MODE_STRICT_ALL_TABLES;
use crate::sys_str::Str;
use crate::sys_vars::{Kind, Names, SysVar, Value};
use crate::sys_vars_hooks as hooks;
use crate::system_variables::{VariableSource, find_sys_var, global_system_variables};
use crate::thd::Thd;
use std::time::{SystemTime, UNIX_EPOCH};

/// `enum_var_type`: the scope that the statement names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VarType {
    /// The next transaction only (`SET transaction_isolation` and `SET TRANSACTION` without a scope).
    Default,
    Session,
    Global,
    Persist,
    PersistOnly,
}

/// The value as an expression gave it; which of them it is decides whether the variable takes it (`Item_result`).
#[derive(Clone, Debug, PartialEq)]
pub enum SetValue {
    Default,
    Null,
    Int(i64),
    Uint(u64),
    Real(f64),
    Decimal(f64),
    /// In `system_charset_info`.
    Str(Vec<u8>),
}

/// Why a check says no: MySQL's functions return `true` with or without an error of their own.
#[derive(Debug)]
pub enum Refusal {
    Reported(Reported),
    /// Becomes `ER_WRONG_VALUE_FOR_VAR`.
    WrongValue,
}

impl From<Reported> for Refusal {
    fn from(r: Reported) -> Refusal {
        Refusal::Reported(r)
    }
}

/// `set_var`: one assignment of a SET statement. `resolve` all of a statement first, then `check` all, then `update`.
#[derive(Debug)]
pub struct SetVar {
    pub var: &'static SysVar,
    pub var_type: VarType,
    pub value: SetValue,
    /// `save_result`: the checked value, as it will be stored.
    pub save: Value,
    /// `SET GLOBAL hot.key_buffer_size`: the key cache that is meant; empty is the default one.
    pub keycache_name: String,
}

impl std::fmt::Debug for SysVar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name)
    }
}

impl SetVar {
    /// `name` may have a key cache before it, `hot.key_buffer_size`. The value can be filled in later, before `check`:
    /// a statement evaluates its expressions after it has resolved all of its assignments.
    pub fn new(thd: &mut Thd, var_type: VarType, name: &[u8], value: SetValue) -> Result<SetVar, Reported> {
        let (cache, var) = find_tracked(thd, name)?;
        Ok(SetVar {
            var,
            var_type,
            value,
            save: Value::Null,
            keycache_name: cache,
        })
    }

    pub fn is_global_persist(&self) -> bool {
        matches!(self.var_type, VarType::Global | VarType::Persist | VarType::PersistOnly)
    }

    fn on_global(&self) -> bool {
        self.is_global_persist() || self.var.is_global()
    }

    fn incorrect(&self, thd: &mut Thd, how: &str) -> Reported {
        thd.my_error(
            errors::ER_INCORRECT_GLOBAL_LOCAL_VAR,
            &[self.var.name.into(), how.into()],
        )
    }

    /// `set_var::resolve`: may this variable be set in this scope by this user?
    pub fn resolve(&self, thd: &mut Thd) -> Result<(), Reported> {
        let var = self.var;
        do_deprecated_warning(thd, var);
        let only = self.var_type == VarType::PersistOnly;
        if var.is_readonly() {
            if !only {
                return Err(self.incorrect(thd, "read only"));
            }
            if var.is_non_persistent() {
                return Err(self.incorrect(thd, "non persistent read only"));
            }
        }
        self.check_scope(thd)?;
        if self.is_global_persist() {
            check_priv(thd, only)?;
        }
        if matches!(self.var_type, VarType::Persist | VarType::PersistOnly) && var.is_non_persistent() {
            return Err(self.incorrect(thd, "non persistent"));
        }
        Ok(())
    }

    /// `sys_var::check_scope`
    pub fn check_scope(&self, thd: &mut Thd) -> Result<(), Reported> {
        let var = self.var;
        let scope_fits = if self.is_global_persist() {
            !var.is_session_only()
        } else {
            !var.is_global()
        };
        if !scope_fits {
            let code = if self.is_global_persist() {
                errors::ER_LOCAL_VARIABLE
            } else {
                errors::ER_GLOBAL_VARIABLE
            };
            return Err(thd.my_error(code, &[var.name.into()]));
        }
        Ok(())
    }

    /// `check_update_type`
    fn takes(&self) -> bool {
        use SetValue::*;
        match self.var.kind {
            Kind::Int(..)
            | Kind::Uint(..)
            | Kind::Long(..)
            | Kind::Ulong(..)
            | Kind::Longlong(..)
            | Kind::Ulonglong(..) => matches!(self.value, Int(_) | Uint(_)),
            Kind::Double(..) => matches!(self.value, Int(_) | Uint(_) | Real(_) | Decimal(_)),
            Kind::Str() | Kind::Engine() | Kind::TimeZone() | Kind::Gtid() => matches!(self.value, Str(_) | Null),
            _ => matches!(self.value, Int(_) | Uint(_) | Str(_) | Null),
        }
    }

    pub fn check_update_type(&self, thd: &mut Thd) -> Result<(), Reported> {
        match self.takes() {
            true => Ok(()),
            false => Err(thd.my_error(errors::ER_WRONG_TYPE_FOR_VAR, &[self.var.name.into()])),
        }
    }

    /// `set_var::check`; for DEFAULT, MySQL checks as part of the update.
    pub fn check(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        if self.value == SetValue::Default {
            return Ok(());
        }
        self.check_update_type(thd)?;
        if self.var_type == VarType::PersistOnly {
            Ok(())
        } else {
            self.check_value(thd)
        }
    }

    /// `sys_var::check`
    fn check_value(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        // The check function of a plugin's variable is there in place of the one of its type.
        const OWN: [&str; 5] = [
            "innobase_commit_concurrency_validate",
            "caching_sha2_digest_round_check",
            "caching_sha2_enforce_format_check",
            "check_compression_level_range",
            "connection_control::check",
        ];
        let own = self.var.props.check.is_some_and(|c| OWN.contains(&c));
        let done = if self.value == SetValue::Default || own {
            Ok(())
        } else {
            self.do_check(thd)
        };
        match done.and_then(|()| hooks::on_check(thd, self)) {
            Ok(()) => Ok(()),
            Err(Refusal::Reported(r)) => Err(r),
            Err(Refusal::WrongValue) => {
                let text = self.value_text();
                Err(self.wrong_value(thd, &text))
            }
        }
    }

    pub(crate) fn wrong_value(&self, thd: &mut Thd, text: &[u8]) -> Reported {
        wrong_value(thd, self.var.name, text)
    }

    pub(crate) fn value_text(&self) -> Vec<u8> {
        match &self.value {
            SetValue::Default => b"DEFAULT".to_vec(),
            SetValue::Null => b"NULL".to_vec(),
            SetValue::Int(v) => v.to_string().into_bytes(),
            SetValue::Uint(v) => v.to_string().into_bytes(),
            SetValue::Real(v) | SetValue::Decimal(v) => double_text(*v),
            SetValue::Str(s) => s.clone(),
        }
    }

    fn do_check(&mut self, thd: &mut Thd) -> Result<(), Refusal> {
        // An old name checks as the variable that it stands for.
        let var = self.var.base();
        self.save = match var.kind {
            Kind::Int(..) | Kind::Long(..) | Kind::Longlong(..) => {
                let v = match self.value {
                    SetValue::Uint(v) => i64::try_from(v).unwrap_or(i64::MAX),
                    SetValue::Int(v) => v,
                    _ => return Err(Refusal::WrongValue),
                };
                let mut fixed = limit_signed(var, v);
                if let Some(max) = self.maximum() {
                    let max = max.as_u64() as i64;
                    fixed = fixed.clamp(max.wrapping_neg().min(max), max);
                }
                let given = self.value_text();
                throw_bounds_warning(
                    thd,
                    var.name,
                    fixed != v || matches!(self.value, SetValue::Uint(u) if u != v as u64),
                    &given,
                )?;
                Value::Int(fixed)
            }
            Kind::Uint(..) | Kind::Ulong(..) | Kind::Ulonglong(..) => {
                let v = match self.value {
                    SetValue::Uint(v) => v,
                    SetValue::Int(v) => v.max(0) as u64,
                    _ => return Err(Refusal::WrongValue),
                };
                let mut fixed = limit_unsigned(var, v);
                if let Some(max) = self.maximum() {
                    fixed = fixed.min(max.as_u64());
                }
                let changed = fixed != v || matches!(self.value, SetValue::Int(i) if i < 0);
                let given = self.value_text();
                throw_bounds_warning(thd, var.name, changed, &given)?;
                Value::Uint(fixed)
            }
            Kind::Double(min, max) => {
                let v = match self.value {
                    SetValue::Int(v) => v as f64,
                    SetValue::Uint(v) => v as f64,
                    SetValue::Real(v) | SetValue::Decimal(v) => v,
                    _ => return Err(Refusal::WrongValue),
                };
                let fixed = limit_double(min, max, v);
                throw_bounds_warning(thd, var.name, fixed != v, &double_text(v))?;
                Value::Double(fixed)
            }
            Kind::Bool() | Kind::Bit(..) => Value::Bool(self.index_in(&["OFF", "ON"])? != 0),
            Kind::Enum(names) => Value::Uint(self.index_in(names)?),
            Kind::MultiEnum(names, more) => match &self.value {
                SetValue::Str(s) => {
                    let named = |n: &&(&str, u64)| n.0.as_bytes().eq_ignore_ascii_case(s);
                    let also = more.iter().find(named).map(|n| n.1);
                    Value::Uint(
                        find_type(names, s, false)
                            .map(|i| i as u64)
                            .or(also)
                            .ok_or(Refusal::WrongValue)?,
                    )
                }
                _ => Value::Uint(self.index_in(names)?),
            },
            Kind::Set(names) => Value::Uint(match &self.value {
                SetValue::Str(s) => match find_set(names, s) {
                    Ok(set) => set,
                    Err(wrong) => return Err(wrong_value(thd, var.name, &wrong).into()),
                },
                _ => self.bits_of(names)?,
            }),
            Kind::Flagset(names) => Value::Uint(match &self.value {
                SetValue::Str(s) => {
                    let (current, default) = if self.on_global() {
                        (var.stored_global_value(), var.compiled_default())
                    } else {
                        (var.session_value(thd), var.stored_global_value())
                    };
                    match find_set_from_flags(names, current.as_u64(), default.as_u64(), s) {
                        Ok(set) => set,
                        Err(wrong) => return Err(wrong_value(thd, var.name, &wrong).into()),
                    }
                }
                _ => self.bits_of(names)?,
            }),
            Kind::Str() | Kind::Gtid() => match &self.value {
                SetValue::Str(s) => Value::Str(s.as_slice().into()),
                _ => Value::Null,
            },
            Kind::Engine() => match &self.value {
                SetValue::Str(s) => match hooks::resolve_engine(s) {
                    Some(name) => Value::Str(Str::Static(name)),
                    None => {
                        let text = err_conv_string(s);
                        return Err(thd
                            .my_error(errors::ER_UNKNOWN_STORAGE_ENGINE, &[(&text).into()])
                            .into());
                    }
                },
                _ => return Err(Refusal::WrongValue),
            },
            Kind::TimeZone() => match &self.value {
                SetValue::Str(s) => match hooks::my_tz_find(s) {
                    Some(name) => Value::Str(name),
                    None => {
                        let text = err_conv_string(s);
                        return Err(thd.my_error(errors::ER_UNKNOWN_TIME_ZONE, &[(&text).into()]).into());
                    }
                },
                _ => return Err(Refusal::WrongValue),
            },
            // Their check functions convert the value.
            Kind::Csname() | Kind::Collation() | Kind::Locale() | Kind::Have() | Kind::NoValue() => Value::Null,
        };
        Ok(())
    }

    fn maximum(&self) -> Option<Value> {
        // Only a variable with both values has one.
        if self.var.is_global() || self.var.is_session_only() {
            None
        } else {
            let given = self.var.state().maximum;
            given.or_else(|| {
                self.var
                    .range()
                    .map(|r| r.1)
                    .filter(|_| self.var.props.plugin.is_empty())
            })
        }
    }

    /// `Sys_var_typelib::do_check`
    fn index_in(&self, names: Names) -> Result<u64, Refusal> {
        let index = match &self.value {
            SetValue::Str(s) => find_type(names, s, false).map(|i| i as u64),
            SetValue::Int(v) => u64::try_from(*v).ok(),
            SetValue::Uint(v) => Some(*v),
            _ => None,
        };
        index.filter(|&i| i < names.len() as u64).ok_or(Refusal::WrongValue)
    }

    fn bits_of(&self, names: Names) -> Result<u64, Refusal> {
        let all = u64::MAX >> (64 - names.len());
        let bits = match self.value {
            SetValue::Int(v) => u64::try_from(v).ok(),
            SetValue::Uint(v) => Some(v),
            _ => None,
        };
        bits.filter(|&b| b <= all).ok_or(Refusal::WrongValue)
    }

    /// `set_var::update`. What SET PERSIST adds comes after all assignments of the statement: `sql_set_variables`.
    pub fn update(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        if self.var_type == VarType::PersistOnly {
            return Ok(());
        }
        if self.value == SetValue::Default {
            self.save_default();
            self.check_value(thd)?;
        }
        hooks::pre_update(thd, self)?;
        if hooks::update_named_keycache(thd, self) {
        } else if self.on_global() {
            // Two threads that set variables wait for each other, so that a check hook sees no half-done change.
            let _one = hooks::LOCK_GLOBAL_SYSTEM_VARIABLES
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            self.var.store_global(&self.save);
            hooks::on_update(thd, self, VarType::Global)?;
        } else if !hooks::special_update(thd, self)? {
            // The one-shot form leaves the session's value alone: the transaction's owner takes it from `save`.
            if self.var_type == VarType::Session || !self.var.is_trilevel() {
                self.var.store_in(&mut thd.variables, &self.save);
            }
            hooks::on_update(thd, self, self.var_type)?;
        }
        if !self.on_global() && (self.var_type == VarType::Session || !self.var.is_trilevel()) {
            thd.changed_sysvars.push(self.var.name);
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_micros() as u64);
        let (user, host) = (thd.security_ctx.user.clone(), thd.security_ctx.host.clone());
        self.var.change_state(|state| {
            state.source = VariableSource::Dynamic;
            state.path = String::new();
            state.user = user;
            state.host = host;
            state.timestamp = now;
        });
        Ok(())
    }

    /// `global_save_default`, `session_save_default`: the session's default is the global value, a text's the compiled one.
    fn save_default(&mut self) {
        self.save = match self.var.kind {
            _ if self.on_global() => self.var.compiled_default(),
            Kind::Str() | Kind::Gtid() if self.var.props.plugin.is_empty() => self.var.compiled_default(),
            // The bit as it stands in the global options, not what it means: OFF for `foreign_key_checks`.
            Kind::Bit(mask, _) => Value::Bool(global_system_variables().option_bits & mask != 0),
            _ => self.var.stored_global_value(),
        };
    }
}

/// `System_variable_tracker::make_tracker` and `access_system_variable`: the variable by a name of one or two parts, and the
/// key cache that it is a part of.
pub fn find_tracked(thd: &mut Thd, name: &[u8]) -> Result<(String, &'static SysVar), Reported> {
    let (cache, plain) = match name.iter().position(|&c| c == b'.') {
        // The name of a component's variable has two parts itself.
        Some(dot) if find_sys_var(name).is_none() => (&name[..dot], &name[dot + 1..]),
        _ => (&b""[..], name),
    };
    let is_keycache = |v: &&SysVar| cache.is_empty() || KEY_CACHE_VARIABLES.contains(&v.name);
    let Some(var) = find_sys_var(plain).filter(is_keycache) else {
        return Err(thd.my_error(errors::ER_UNKNOWN_SYSTEM_VARIABLE, &[name.into()]));
    };
    if var.is_sensitive() && !thd.security_ctx.has_global_grant("SENSITIVE_VARIABLES_OBSERVER") {
        let what = "SENSITIVE_VARIABLES_OBSERVER";
        return Err(thd.my_error(errors::ER_SPECIFIC_ACCESS_DENIED_ERROR, &[what.into()]));
    }
    Ok((String::from_utf8_lossy(cache).into_owned(), var))
}

/// `@@x` in an expression, as `get_system_variable` finds it. `Item_func_get_system_var` keeps one.
#[derive(Clone, Debug)]
pub struct SystemVariableRef {
    pub var: &'static SysVar,
    pub keycache_name: String,
    /// `@@global.x`, or `@@x` of a variable without a session value.
    pub global: bool,
}

impl PartialEq for SystemVariableRef {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.var, other.var) && self.keycache_name == other.keycache_name
    }
}

/// What a variable is to an expression (`Item_func_get_system_var::resolve_type`). Text is in `system_charset_info` with
/// `DERIVATION_SYSCONST`, a `Double` has 6 decimals, a `Bool` is a BIGINT of length 1. All of them can be NULL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SysVarType {
    Bool,
    Int,
    Uint,
    Double,
    Text,
}

impl SystemVariableRef {
    /// `scope`: `Session`, `Global`, or `Default` when the expression names none. `name` may have two parts.
    pub fn new(thd: &mut Thd, scope: VarType, name: &[u8]) -> Result<SystemVariableRef, Reported> {
        let (keycache_name, var) = find_tracked(thd, name)?;
        let global = match scope {
            VarType::Default => var.is_global(),
            VarType::Session => false,
            _ => true,
        };
        if if global { var.is_session_only() } else { var.is_global() } {
            let other = if global { "SESSION" } else { "GLOBAL" };
            let args = [var.name.into(), other.into()];
            return Err(thd.my_error(errors::ER_INCORRECT_GLOBAL_LOCAL_VAR, &args));
        }
        do_deprecated_warning(thd, var);
        Ok(SystemVariableRef {
            var,
            keycache_name,
            global,
        })
    }

    /// The type of the values of `read`.
    pub fn sql_type(&self) -> SysVarType {
        match self.var.kind {
            Kind::Bool() | Kind::Bit(..) | Kind::NoValue() => SysVarType::Bool,
            Kind::Int(..) | Kind::Long(..) | Kind::Longlong(..) => SysVarType::Int,
            Kind::Uint(..) | Kind::Ulong(..) | Kind::Ulonglong(..) => SysVarType::Uint,
            Kind::Double(..) => SysVarType::Double,
            _ => SysVarType::Text,
        }
    }

    /// `value_ptr`. An expression asks once in a statement, and keeps the answer (`used_query_id`).
    pub fn read(&self, thd: &mut Thd) -> Value {
        if !self.keycache_name.is_empty() {
            let (cache, name) = (&self.keycache_name, self.var.name);
            let text = format!("@@global.{cache}.{name} syntax is deprecated and will be removed in a future release");
            thd.push_warning_text(Severity::Warning, errors::ER_WARN_DEPRECATED_SYNTAX, text.into_bytes());
            if cache != DEFAULT_KEY_CACHE {
                return Value::Uint(crate::keycaches::key_cache_parameter(cache, name));
            }
        }
        let raw = if self.global {
            self.var.global_value(thd)
        } else {
            self.var.session_value(thd)
        };
        self.var.to_sql(raw)
    }
}

/// `set_var_base`: one assignment of a SET statement, to a system variable, a user variable, a password, ….
pub trait SetVarBase {
    fn resolve(&mut self, thd: &mut Thd) -> Result<(), Reported>;
    /// Evaluates the value, too.
    fn check(&mut self, thd: &mut Thd) -> Result<(), Reported>;
    fn update(&mut self, thd: &mut Thd) -> Result<(), Reported>;
    /// The assignment, if it is one to a system variable.
    fn as_set_var(&self) -> Option<&SetVar> {
        None
    }
}

impl SetVarBase for SetVar {
    fn resolve(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        SetVar::resolve(self, thd)
    }
    fn check(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        SetVar::check(self, thd)
    }
    fn update(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        SetVar::update(self, thd)
    }
    fn as_set_var(&self) -> Option<&SetVar> {
        Some(self)
    }
}

/// `set_var_collation_client`: SET NAMES and SET CHARACTER SET. `None` as the results' character set is no conversion.
pub struct SetVarCollationClient {
    pub character_set_client: CollationId,
    pub character_set_results: CollationId,
    pub collation_connection: CollationId,
}

impl SetVarBase for SetVarCollationClient {
    fn resolve(&mut self, _: &mut Thd) -> Result<(), Reported> {
        Ok(())
    }
    fn check(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        match self.character_set_client.get() {
            Some(cs) if cs.mbminlen > 1 => {
                let args = ["character_set_client".into(), cs.csname.into()];
                Err(thd.my_error(errors::ER_WRONG_VALUE_FOR_VAR, &args))
            }
            _ => Ok(()),
        }
    }
    fn update(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        thd.variables.character_set_client = self.character_set_client;
        thd.variables.character_set_results = self.character_set_results;
        thd.variables.collation_connection = self.collation_connection;
        let changed = [
            "character_set_client",
            "character_set_results",
            "character_set_connection",
        ];
        thd.changed_sysvars.extend(changed);
        Ok(())
    }
}

/// `sql_set_variables`: all assignments are resolved, then all are checked, then all are made; the first error ends it.
pub fn sql_set_variables(thd: &mut Thd, list: &mut [Box<dyn SetVarBase + '_>]) -> Result<(), Reported> {
    for var in list.iter_mut() {
        var.resolve(thd)?;
    }
    thd.check_error()?;
    for var in list.iter_mut() {
        var.check(thd)?;
        if let Some(set) = var.as_set_var() {
            check_null_is_persistable(thd, set)?;
        }
    }
    thd.check_error()?;
    for var in list.iter_mut() {
        var.update(thd)?;
    }
    let persisted = |s: &&SetVar| matches!(s.var_type, VarType::Persist | VarType::PersistOnly);
    for set in list.iter().filter_map(|v| v.as_set_var()).filter(persisted) {
        persist_variable(thd, set)?;
    }
    for set in list.iter().filter_map(|v| v.as_set_var()) {
        if matches!(set.var_type, VarType::Global | VarType::Persist) {
            set.var.change_state(|s| s.attributes.clear());
        }
    }
    Ok(())
}

/// A text that the command line cannot leave out cannot be NULL in `mysqld-auto.cnf`.
fn check_null_is_persistable(thd: &mut Thd, set: &SetVar) -> Result<(), Reported> {
    const EXCEPTIONS: [&str; 27] = [
        "basedir",
        "character_sets_dir",
        "ft_stopword_file",
        "lc_messages_dir",
        "plugin_dir",
        "relay_log",
        "replica_load_tmpdir",
        "socket",
        "tmpdir",
        "init_file",
        "admin_ssl_ca",
        "admin_ssl_capath",
        "admin_ssl_cert",
        "admin_ssl_cipher",
        "admin_tls_ciphersuites",
        "admin_ssl_key",
        "admin_ssl_crl",
        "admin_ssl_crlpath",
        "ssl_ca",
        "ssl_capath",
        "ssl_cert",
        "ssl_cipher",
        "tls_ciphersuites",
        "ssl_key",
        "ssl_crl",
        "ssl_crlpath",
        "group_replication_recovery_tls_ciphersuites",
    ];
    let var = set.var;
    let at_start = var.is_persist_readonly() || var.is_readonly() || var.is_parse_early();
    let is_null = match set.value {
        SetValue::Null => true,
        SetValue::Default => matches!(var.kind, Kind::Str()) && var.compiled_default() == Value::Null,
        _ => false,
    };
    let persists = matches!(set.var_type, VarType::Persist | VarType::PersistOnly);
    if persists && at_start && is_null && !EXCEPTIONS.contains(&var.name) {
        return Err(thd.my_error(errors::ER_NULL_CANT_BE_PERSISTED_FOR_READONLY, &[var.name.into()]));
    }
    Ok(())
}

/// `sql_set_variables` for one assignment of a system variable.
pub fn set_variable(thd: &mut Thd, var_type: VarType, name: &[u8], value: SetValue) -> Result<(), Reported> {
    let set = SetVar::new(thd, var_type, name, value)?;
    sql_set_variables(thd, &mut [Box::new(set)])
}

/// `sys_var::do_deprecated_warning`
pub fn do_deprecated_warning(thd: &mut Thd, var: &SysVar) {
    let Some(instead) = var.props.deprecated else { return };
    let name = format!("@@{}", var.name);
    let code = if instead.is_empty() {
        errors::ER_DEPRECATE_MSG_NO_REPLACEMENT
    } else {
        errors::ER_DEPRECATE_MSG_WITH_REPLACEMENT
    };
    let text = errors::format(errors::text(code), &[(&name).into(), instead.into()]);
    thd.push_warning_text(Severity::Warning, errors::ER_WARN_DEPRECATED_SYNTAX, text);
}

fn wrong_value(thd: &mut Thd, name: &str, text: &[u8]) -> Reported {
    let text = err_conv_string(text);
    thd.my_error(errors::ER_WRONG_VALUE_FOR_VAR, &[name.into(), (&text).into()])
}

/// `check_priv`
pub(crate) fn check_priv(thd: &mut Thd, persist_only: bool) -> Result<(), Reported> {
    let ctx = &thd.security_ctx;
    let admin = ctx.has_global_grant("SYSTEM_VARIABLES_ADMIN");
    if persist_only {
        if !(admin && ctx.has_global_grant("PERSIST_RO_VARIABLES_ADMIN")) {
            let what = "SYSTEM_VARIABLES_ADMIN and PERSIST_RO_VARIABLES_ADMIN";
            return Err(thd.my_error(errors::ER_PERSIST_ONLY_ACCESS_DENIED_ERROR, &[what.into()]));
        }
    } else if !(admin || ctx.check_access(crate::security_ctx::SUPER_ACL)) {
        let what = "SUPER or SYSTEM_VARIABLES_ADMIN";
        return Err(thd.my_error(errors::ER_SPECIFIC_ACCESS_DENIED_ERROR, &[what.into()]));
    }
    Ok(())
}

/// `throw_bounds_warning`: an error when the session is strict.
pub fn throw_bounds_warning(thd: &mut Thd, name: &str, fixed: bool, given: &[u8]) -> Result<(), Reported> {
    if fixed {
        if thd.variables.sql_mode & MODE_STRICT_ALL_TABLES != 0 {
            return Err(thd.my_error(errors::ER_WRONG_VALUE_FOR_VAR, &[name.into(), given.into()]));
        }
        thd.push_warning(
            Severity::Warning,
            errors::ER_TRUNCATED_WRONG_VALUE,
            &[name.into(), given.into()],
        );
    }
    Ok(())
}

fn type_max(kind: Kind) -> u64 {
    match kind {
        Kind::Int(..) => i32::MAX as u64,
        Kind::Uint(..) => u32::MAX as u64,
        Kind::Long(..) | Kind::Longlong(..) => i64::MAX as u64,
        _ => u64::MAX,
    }
}

/// `getopt_ll_limit_value`
pub fn limit_signed(var: &SysVar, value: i64) -> i64 {
    let Some((Value::Int(min), Value::Int(max))) = var.range() else {
        return value;
    };
    let mut num = value;
    if num > 0 && num as u64 > max as u64 && max != 0 {
        num = max;
    }
    num = num.min(type_max(var.kind) as i64);
    // As in the C++, the division is unsigned.
    let block = var.block_size();
    num = (num as u64 / block * block) as i64;
    num.max(min)
}

/// `getopt_ull_limit_value`
pub fn limit_unsigned(var: &SysVar, value: u64) -> u64 {
    let Some((min, max)) = var.range() else { return value };
    let (min, max) = (min.as_u64(), max.as_u64());
    let mut num = value;
    if num > max && max != 0 {
        num = max;
    }
    num = num.min(type_max(var.kind));
    num -= num % var.block_size();
    num.max(min)
}

/// `getopt_double_limit_value`
pub fn limit_double(min: f64, max: f64, value: f64) -> f64 {
    let value = if max != 0.0 && value > max { max } else { value };
    if value < min { min } else { value }
}

/// `find_type`: the index of a name in any case, or with `part` of its only beginning.
pub fn find_type(names: Names, wanted: &[u8], part: bool) -> Option<usize> {
    if let Some(i) = names.iter().position(|n| n.as_bytes().eq_ignore_ascii_case(wanted)) {
        return Some(i);
    }
    let begins = |n: &&str| n.len() >= wanted.len() && n.as_bytes()[..wanted.len()].eq_ignore_ascii_case(wanted);
    let mut found = names.iter().enumerate().filter(|(_, n)| part && begins(n));
    match (found.next(), found.next()) {
        (Some((i, _)), None) => Some(i),
        _ => None,
    }
}

/// `find_set`; the first name that is none is the error.
pub fn find_set(names: Names, text: &[u8]) -> Result<u64, Vec<u8>> {
    let end = text.iter().rposition(|&c| c != b' ').map_or(0, |i| i + 1);
    let mut set = 0;
    if end > 0 {
        for name in text[..end].split(|&c| c == b',') {
            match find_type(names, name, false) {
                Some(i) => set |= 1 << i,
                // An empty name is not found either, but has no text to complain about.
                None if name.is_empty() => {}
                None => return Err(name.to_vec()),
            }
        }
    }
    Ok(set)
}

/// `find_set_from_flags`: "a=on,b=off,default"; the rest of the text from the wrong flag on is the error.
pub fn find_set_from_flags(names: Names, current: u64, default: u64, text: &[u8]) -> Result<u64, Vec<u8>> {
    let (mut set, mut clear, mut defaults) = (0, 0, false);
    let mut rest = text;
    while !rest.is_empty() {
        let wrong = || rest.to_vec();
        let end = rest.iter().position(|&c| c == b',').unwrap_or(rest.len());
        let (flag, value) = match rest[..end].iter().position(|&c| c == b'=') {
            Some(i) => (&rest[..i], Some(&rest[i + 1..end])),
            None => (&rest[..end], None),
        };
        let i = find_type(names, flag, true).ok_or_else(wrong)?;
        if i == names.len() - 1 {
            if defaults || value.is_some() {
                return Err(wrong());
            }
            defaults = true;
        } else {
            let bit = 1 << i;
            if (set | clear) & bit != 0 {
                return Err(wrong());
            }
            // "o" could be both "off" and "on", which the C++ takes for "default".
            let value = value.and_then(|v| match v {
                b"o" | b"O" => Some(2),
                _ => find_type(&["off", "on", "default"], v, true),
            });
            let value = value.ok_or_else(wrong)?;
            if value == 1 || value == 2 && default & bit != 0 {
                set |= bit
            } else {
                clear |= bit
            }
        }
        // A comma that nothing follows is wrong, with nothing to show.
        if end + 1 == rest.len() {
            return Err(Vec::new());
        }
        rest = &rest[(end + 1).min(rest.len())..];
    }
    Ok((if defaults { default } else { current } | set) & !clear)
}

/// `ErrConvString(double)`
pub(crate) fn double_text(v: f64) -> Vec<u8> {
    let mut text = [0; 63];
    let (len, _) = mysys::dtoa::my_gcvt(v, mysys::dtoa::GcvtArg::Double, text.len(), &mut text);
    text[..len].to_vec()
}

/// `ErrConvString`: a text for an error message, with what is no character as `\xNN`.
pub fn err_conv_string(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    for chunk in text.utf8_chunks() {
        out.extend_from_slice(chunk.valid().as_bytes());
        for b in chunk.invalid() {
            out.extend_from_slice(format!("\\x{b:02X}").as_bytes());
        }
    }
    out
}

impl Thd {
    /// `push_warning` with a text that is not the one of its number.
    pub fn push_warning_text(&mut self, severity: Severity, code: u32, text: Vec<u8>) {
        self.raise(SqlCondition::new(code, severity, text));
    }
}
