// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/set_var.cc, sql/sys_vars.h (do_check), mysys/my_getopt.cc (…_limit_value),
// sql/strfunc.cc, mysys/typelib.cc.

//! `SET`: checks a value against its variable and stores it, with MySQL's errors and warnings.

use crate::persisted_variable::persist_variable;
use crate::sql_error::{Reported, Severity, SqlCondition};
use crate::sql_mode::MODE_STRICT_ALL_TABLES;
use crate::sys_str::Str;
use crate::sys_vars::{Kind, Names, SysVar, Value};
use crate::sys_vars_hooks as hooks;
use crate::system_variables::{VariableSource, find_sys_var};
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
}

impl std::fmt::Debug for SysVar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name)
    }
}

impl SetVar {
    pub fn new(thd: &mut Thd, var_type: VarType, name: &[u8], value: SetValue) -> Result<SetVar, Reported> {
        let Some(var) = find_sys_var(name) else {
            return Err(thd.my_error(errors::ER_UNKNOWN_SYSTEM_VARIABLE, &[name.into()]));
        };
        Ok(SetVar {
            var,
            var_type,
            value,
            save: Value::Null,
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
        if self.is_global_persist() {
            check_priv(thd, only)?;
        }
        if matches!(self.var_type, VarType::Persist | VarType::PersistOnly) && var.is_non_persistent() {
            return Err(self.incorrect(thd, "non persistent"));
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

    /// `set_var::check`; for DEFAULT, MySQL checks as part of the update.
    pub fn check(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        if self.value == SetValue::Default {
            return Ok(());
        }
        if !self.takes() {
            return Err(thd.my_error(errors::ER_WRONG_TYPE_FOR_VAR, &[self.var.name.into()]));
        }
        if self.var_type == VarType::PersistOnly {
            Ok(())
        } else {
            self.check_value(thd)
        }
    }

    /// `sys_var::check`
    fn check_value(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        let done = if self.value == SetValue::Default {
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
        let text = err_conv_string(text);
        thd.my_error(errors::ER_WRONG_VALUE_FOR_VAR, &[self.var.name.into(), (&text).into()])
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
        let var = self.var;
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
                    fixed = fixed.clamp(max.saturating_neg(), max);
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
                let given = self.value_text();
                throw_bounds_warning(thd, var.name, fixed != v, &given)?;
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
                    Err(wrong) => return Err(self.wrong_value(thd, &wrong).into()),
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
                        Err(wrong) => return Err(self.wrong_value(thd, &wrong).into()),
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
                SetValue::Str(s) => match hooks::my_tz_find(thd, s) {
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
            self.var.state().maximum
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

    /// `set_var::update`
    pub fn update(&mut self, thd: &mut Thd) -> Result<(), Reported> {
        if self.var_type == VarType::PersistOnly {
            return persist_variable(thd, self);
        }
        if self.value == SetValue::Default {
            self.save_default();
            self.check_value(thd)?;
        }
        hooks::pre_update(thd, self)?;
        if self.on_global() {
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
        if self.var_type == VarType::Persist {
            persist_variable(thd, self)?;
        }
        Ok(())
    }

    /// `global_save_default`, `session_save_default`: the session's default is the global value, a text's the compiled one.
    fn save_default(&mut self) {
        self.save = match self.var.kind {
            _ if self.on_global() => self.var.compiled_default(),
            Kind::Str() | Kind::Gtid() => self.var.compiled_default(),
            _ => self.var.stored_global_value(),
        };
    }
}

/// `sql_set_variables` for one assignment of a system variable.
pub fn set_variable(thd: &mut Thd, var_type: VarType, name: &[u8], value: SetValue) -> Result<(), Reported> {
    let mut set = SetVar::new(thd, var_type, name, value)?;
    set.resolve(thd)?;
    set.check(thd)?;
    set.update(thd)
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
