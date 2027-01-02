// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sys_vars.cc, sql/ssl_init_callback.cc (check_tls_version).

//! The check, update and read functions of the variables, under MySQL's names. Those that need a higher crate (the binary
//! log, the event scheduler, InnoDB, …) are registered by it; until then such a variable takes every value of its type, and
//! setting it changes the value only. `unported_hooks` lists them.

use crate::charset::*;
use crate::query_options::*;
use crate::security_ctx::SUPER_ACL;
use crate::set_var::{Refusal, SetValue, SetVar, VarType, double_text, err_conv_string, throw_bounds_warning};
use crate::sql_error::{Reported, Severity};
use crate::sql_locale::{Locale, my_locale_by_name, my_locale_by_number};
use crate::sql_mode::*;
use crate::sys_str::Str;
use crate::sys_vars::{CellBool, HA_POS_ERROR, Kind, SysVar, Value};
use crate::system_variables::{
    GLOBAL, SystemVariables, all_definitions, find_sys_var, global_system_variables, global_system_variables_mut,
};
use crate::thd::*;
use crate::{innodb_sys_vars, keycaches};
use binlog_event::gtid::{GtidSet, GtidSpecification, OwnedGtid};
use errors::*;
use std::collections::HashMap;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Mutex, RwLock};

pub type Checked = Result<(), Refusal>;
pub type CheckFn = fn(&mut Thd, &mut SetVar) -> Checked;
pub type UpdateFn = fn(&mut Thd, &SetVar, VarType) -> Result<(), Reported>;
pub type PreUpdateFn = fn(&mut Thd, &SetVar) -> Result<(), Reported>;
pub type ReadFn = fn(&mut Thd, bool) -> Value;

/// `LOCK_global_system_variables`: held while a global value is set and its update function runs.
pub static LOCK_GLOBAL_SYSTEM_VARIABLES: Mutex<()> = Mutex::new(());
/// `TEST_CORE_ON_SIGNAL`: `--core-file`
pub static CORE_FILE: CellBool = CellBool::new(false);

#[derive(Default)]
struct Hooks {
    check: HashMap<&'static str, CheckFn>,
    update: HashMap<&'static str, UpdateFn>,
    read: HashMap<&'static str, ReadFn>,
    /// What comes before the value is stored, and can keep it from being so.
    pre_update: HashMap<&'static str, PreUpdateFn>,
}

static HOOKS: RwLock<Option<Hooks>> = RwLock::new(None);

fn with_hooks(change: impl FnOnce(&mut Hooks)) {
    change(HOOKS.write().unwrap_or_else(|e| e.into_inner()).get_or_insert_default());
}

fn hook<T: Copy>(find: impl FnOnce(&Hooks) -> Option<T>) -> Option<T> {
    HOOKS.read().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(find)
}

/// Brings a check function; it runs in place of the one here, if there is one.
pub fn register_check(name: &'static str, f: CheckFn) {
    with_hooks(|h| {
        h.check.insert(name, f);
    });
}

/// Brings an update function; it runs after the one here, if there is one.
pub fn register_update(name: &'static str, f: UpdateFn) {
    with_hooks(|h| {
        h.update.insert(name, f);
    });
}

/// Brings what a variable asks before it is stored, by the variable's name.
pub fn register_pre_update(name: &'static str, f: PreUpdateFn) {
    with_hooks(|h| {
        h.pre_update.insert(name, f);
    });
}

/// Brings the reader of a variable without a value of its own (`gtid_executed`, `gtid_owned`), by the variable's name.
pub fn register_read(name: &'static str, f: ReadFn) {
    with_hooks(|h| {
        h.read.insert(name, f);
    });
}

/// The functions of `sys_vars.cc` and the plugins that no crate has brought yet.
pub fn unported_hooks() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = Vec::new();
    for var in all_definitions() {
        names.extend(
            var.props
                .check
                .filter(|n| find_builtin_check(n).is_none() && hook(|h| h.check.get(n).copied()).is_none()),
        );
        names.extend(
            var.props
                .update
                .filter(|n| find_builtin_update(n).is_none() && hook(|h| h.update.get(n).copied()).is_none()),
        );
    }
    names.sort_unstable();
    names.dedup();
    names
}

fn find_builtin_check(name: &str) -> Option<CheckFn> {
    builtin_check(name).or_else(|| innodb_sys_vars::builtin_check(name))
}

fn find_builtin_update(name: &str) -> Option<UpdateFn> {
    builtin_update(name).or_else(|| innodb_sys_vars::builtin_update(name))
}

pub(crate) fn on_check(thd: &mut Thd, set: &mut SetVar) -> Checked {
    let Some(name) = set.var.props.check else { return Ok(()) };
    match hook(|h| h.check.get(name).copied()).or_else(|| find_builtin_check(name)) {
        Some(check) => check(thd, set),
        None => Ok(()),
    }
}

/// What comes before the value is stored and can keep it from being so: `pre_update`, and the `global_update` of the
/// classes that have one of their own.
pub(crate) fn pre_update(thd: &mut Thd, set: &SetVar) -> Result<(), Reported> {
    let new = set.save.as_u64();
    if let Some(ask) = hook(|h| h.pre_update.get(set.var.name).copied()) {
        ask(thd, set)?;
    }
    match set.var.name {
        // `pre_autocommit`: leaving a transaction by `SET autocommit = 1` commits it, before the bit changes.
        "autocommit" => {
            let leaves = !set.is_global_persist() && thd.variables.option_bits & OPTION_NOT_AUTOCOMMIT != 0 && new != 0;
            match hook(|h| h.update.get("pre_autocommit").copied()) {
                Some(commit) if leaves => commit(thd, set, VarType::Session),
                _ => Ok(()),
            }
        }
        "key_buffer_size" if new == 0 && is_default_keycache(set) => {
            Err(thd.my_error(ER_WARN_CANT_DROP_DEFAULT_KEYCACHE, &[]))
        }
        // What replication channels and transactions say to it is the binary log's to add.
        "gtid_mode" => {
            let old = GLOBAL.gtid_mode.get();
            if new.abs_diff(old) > 1 {
                return Err(thd.my_error(ER_GTID_MODE_CAN_ONLY_CHANGE_ONE_STEP_AT_A_TIME, &[]));
            }
            if new == GTID_MODE_ON && old != new {
                if GLOBAL.sql_replica_skip_counter.get() > 0 {
                    thd.push_warning(
                        Severity::Warning,
                        ER_SQL_REPLICA_SKIP_COUNTER_USED_WITH_GTID_MODE_ON,
                        &[],
                    );
                }
                if GLOBAL.enforce_gtid_consistency.get() != 1 {
                    let args = ["ON".into(), "ENFORCE_GTID_CONSISTENCY is not ON".into()];
                    return Err(thd.my_error(ER_CANT_SET_GTID_MODE, &args));
                }
            }
            Ok(())
        }
        "enforce_gtid_consistency" if new != 1 && GLOBAL.gtid_mode.get() == GTID_MODE_ON => {
            Err(thd.my_error(ER_GTID_MODE_ON_REQUIRES_ENFORCE_GTID_CONSISTENCY_ON, &[]))
        }
        // There is no keyring yet.
        "binlog_encryption" if new != 0 && !GLOBAL.binlog_encryption.get() => {
            Err(thd.my_error(ER_RPL_ENCRYPTION_MASTER_KEY_RECOVERY_FAILED, &[]))
        }
        _ => innodb_sys_vars::pre_update(thd, set),
    }
}

fn is_default_keycache(set: &SetVar) -> bool {
    set.keycache_name.is_empty() || set.keycache_name == keycaches::DEFAULT_KEY_CACHE
}

/// `Sys_var_keycache::global_update` for a cache with a name; the caches themselves are MyISAM's. `false`: it is the variable itself.
pub(crate) fn update_named_keycache(thd: &mut Thd, set: &SetVar) -> bool {
    let (cache, var) = (&set.keycache_name, set.var.name);
    if cache.is_empty() {
        return false;
    }
    let text = format!("{cache}.{var} syntax is deprecated and will be removed in a future release");
    thd.push_warning_text(Severity::Warning, ER_WARN_DEPRECATED_SYNTAX, text.into_bytes());
    if is_default_keycache(set) {
        return false;
    }
    if let Some(place) = keycaches::KEY_CACHE_VARIABLES.iter().position(|v| *v == var) {
        keycaches::set_key_cache_parameter(cache, place, set.save.as_u64());
    }
    true
}

pub(crate) fn on_update(thd: &mut Thd, set: &SetVar, var_type: VarType) -> Result<(), Reported> {
    match set.var.base().name {
        "lc_messages" if var_type == VarType::Session => {
            thd.message_language = my_locale_by_number(set.save.as_u64()).map_or("eng", Locale::language);
        }
        "log_timestamps" => error_log::set_local_time(set.save.as_u64() != 0),
        "transaction_isolation" | "transaction_read_only" if var_type != VarType::Global => tx_update(thd, set),
        _ => {}
    }
    let Some(name) = set.var.props.update else {
        return Ok(());
    };
    if let Some(update) = find_builtin_update(name) {
        update(thd, set, var_type)?;
    }
    match hook(|h| h.update.get(name).copied()) {
        Some(update) => update(thd, set, var_type),
        None => Ok(()),
    }
}

/// `Sys_var_transaction_isolation::session_update`, `Sys_var_transaction_read_only::session_update`
fn tx_update(thd: &mut Thd, set: &SetVar) {
    let one_shot = set.var_type == VarType::Default;
    if one_shot || !(thd.in_active_multi_stmt_transaction() || thd.in_sub_stmt != 0) {
        let n = set.save.as_u64();
        if set.var.name == "transaction_isolation" {
            thd.tx_isolation = n;
        } else {
            thd.tx_read_only = n != 0;
        }
    }
}

fn need(thd: &mut Thd, granted: bool, what: &str) -> Checked {
    if granted {
        return Ok(());
    }
    Err(thd.my_error(ER_SPECIFIC_ACCESS_DENIED_ERROR, &[what.into()]).into())
}

fn has(thd: &Thd, privilege: &str) -> bool {
    thd.security_ctx.has_global_grant(privilege)
}

fn is_super(thd: &Thd) -> bool {
    thd.security_ctx.check_access(SUPER_ACL)
}

/// `check_session_admin_privileges_only`: `true` when the session may.
fn session_admin(thd: &Thd, set: &SetVar) -> bool {
    set.is_global_persist() || has(thd, "SESSION_VARIABLES_ADMIN") || has(thd, "SYSTEM_VARIABLES_ADMIN")
}

pub fn check_session_admin(thd: &mut Thd, set: &mut SetVar) -> Checked {
    let may = session_admin(thd, set) || is_super(thd);
    need(thd, may, "SUPER, SYSTEM_VARIABLES_ADMIN or SESSION_VARIABLES_ADMIN")
}

fn innodb_check_session_admin(thd: &mut Thd, set: &mut SetVar) -> Checked {
    let may = session_admin(thd, set) || is_super(thd);
    need(thd, may, "SYSTEM_VARIABLES_ADMIN or SESSION_VARIABLES_ADMIN")
}

fn check_session_admin_no_super(thd: &mut Thd, set: &mut SetVar) -> Checked {
    let may = session_admin(thd, set);
    need(thd, may, "SYSTEM_VARIABLES_ADMIN or SESSION_VARIABLES_ADMIN")
}

pub fn check_session_admin_or_replication_applier(thd: &mut Thd, set: &mut SetVar) -> Checked {
    let may = session_admin(thd, set) || has(thd, "REPLICATION_APPLIER") || is_super(thd);
    need(
        thd,
        may,
        "SUPER, SYSTEM_VARIABLES_ADMIN, SESSION_VARIABLES_ADMIN or REPLICATION_APPLIER",
    )
}

fn not_settable(thd: &mut Thd, set: &SetVar, code: u32) -> Checked {
    Err(thd.my_error(code, &[set.var.name.into()]).into())
}

pub fn check_outside_trx(thd: &mut Thd, set: &mut SetVar) -> Checked {
    if thd.in_active_multi_stmt_transaction() {
        return not_settable(thd, set, ER_VARIABLE_NOT_SETTABLE_IN_TRANSACTION);
    }
    if thd.owned_gtid != OwnedGtid::None {
        let owned = thd.owned_gtid.to_string();
        let args = [set.var.name.into(), (&owned).into()];
        return Err(thd.my_error(ER_CANT_SET_VARIABLE_WHEN_OWNING_GTID, &args).into());
    }
    Ok(())
}

fn check_session_admin_outside_trx_outside_sf(thd: &mut Thd, set: &mut SetVar) -> Checked {
    if thd.in_sub_stmt != 0 {
        return not_settable(thd, set, ER_VARIABLE_NOT_SETTABLE_IN_SF_OR_TRIGGER);
    }
    check_outside_trx(thd, set)?;
    if set.var.is_global() {
        Ok(())
    } else {
        check_session_admin(thd, set)
    }
}

fn check_session_admin_outside_trx_outside_sf_outside_sp(thd: &mut Thd, set: &mut SetVar) -> Checked {
    check_session_admin_outside_trx_outside_sf(thd, set)?;
    if thd.in_stored_program {
        return not_settable(thd, set, ER_VARIABLE_NOT_SETTABLE_IN_SP);
    }
    Ok(())
}

fn check_explicit_defaults_for_timestamp(thd: &mut Thd, set: &mut SetVar) -> Checked {
    if thd.variables.explicit_defaults_for_timestamp && set.save.as_u64() == 0 {
        let text = format(
            text_in(ER_WARN_DEPRECATED_SYNTAX_NO_REPLACEMENT, thd.message_language),
            &[set.var.name.into()],
        );
        thd.push_warning_text(Severity::Warning, ER_WARN_DEPRECATED_SYNTAX, text);
    }
    if thd.in_sub_stmt != 0 {
        return not_settable(thd, set, ER_VARIABLE_NOT_SETTABLE_IN_SF_OR_TRIGGER);
    }
    // One that owns a GTID may set it: mysqlbinlog writes it between the GTID and the statement.
    if thd.in_active_multi_stmt_transaction() {
        return not_settable(thd, set, ER_VARIABLE_NOT_SETTABLE_IN_TRANSACTION);
    }
    Ok(())
}

fn prevent_global_rbr_exec_mode_idempotent(thd: &mut Thd, set: &mut SetVar) -> Checked {
    if set.is_global_persist() {
        not_settable(thd, set, ER_LOCAL_VARIABLE)
    } else {
        Ok(())
    }
}

/// The value that a check of one variable compares with the one of another, in the scope being set.
fn of_scope(thd: &Thd, set: &SetVar, read: impl Fn(&SystemVariables) -> u64) -> u64 {
    if set.is_global_persist() {
        read(&global_system_variables())
    } else {
        read(&thd.variables)
    }
}

/// Who knows the temporary tables and the replication channels looks first.
pub fn binlog_format_check(thd: &mut Thd, set: &mut SetVar) -> Checked {
    check_session_admin(thd, set)?;
    if !set.is_global_persist() {
        if thd.in_sub_stmt != 0 {
            return Err(thd
                .my_error(ER_STORED_FUNCTION_PREVENTS_SWITCH_BINLOG_FORMAT, &[])
                .into());
        }
        if thd.in_active_multi_stmt_transaction() {
            return Err(thd
                .my_error(ER_INSIDE_TRANSACTION_PREVENTS_SWITCH_BINLOG_FORMAT, &[])
                .into());
        }
    }
    const BINLOG_FORMAT_STMT: u64 = 1;
    if set.save.as_u64() == BINLOG_FORMAT_STMT && of_scope(thd, set, |v| v.binlog_row_value_options) != 0 {
        let args = ["binlog_format=STATEMENT".into(), "PARTIAL_JSON".into()];
        thd.push_warning(Severity::Warning, ER_WARN_BINLOG_PARTIAL_UPDATES_DISABLED, &args);
    }
    Ok(())
}

fn check_binlog_row_image(thd: &mut Thd, set: &mut SetVar) -> Checked {
    check_session_admin(thd, set)?;
    const BINLOG_ROW_IMAGE_FULL: u64 = 2;
    if set.save.as_u64() == BINLOG_ROW_IMAGE_FULL && of_scope(thd, set, |v| v.binlog_row_value_options) != 0 {
        let args = ["binlog_row_image=FULL".into(), "PARTIAL_JSON".into()];
        thd.push_warning(
            Severity::Warning,
            ER_WARN_BINLOG_PARTIAL_UPDATES_SUGGESTS_PARTIAL_IMAGES,
            &args,
        );
    }
    Ok(())
}

fn check_binlog_trx_compression(thd: &mut Thd, set: &mut SetVar) -> Checked {
    check_session_admin(thd, set)?;
    if set.is_global_persist() {
        Ok(())
    } else {
        check_outside_trx(thd, set)
    }
}

fn binlog_direct_check(thd: &mut Thd, set: &mut SetVar) -> Checked {
    check_session_admin(thd, set)?;
    let code = match (
        set.is_global_persist(),
        thd.in_sub_stmt != 0,
        thd.in_active_multi_stmt_transaction(),
    ) {
        (false, true, _) => ER_STORED_FUNCTION_PREVENTS_SWITCH_BINLOG_DIRECT,
        (false, false, true) => ER_INSIDE_TRANSACTION_PREVENTS_SWITCH_BINLOG_DIRECT,
        _ => return Ok(()),
    };
    Err(thd.my_error(code, &[]).into())
}

fn check_sql_log_bin(thd: &mut Thd, set: &mut SetVar) -> Checked {
    check_session_admin(thd, set)?;
    let code = match (thd.in_sub_stmt != 0, thd.in_active_multi_stmt_transaction()) {
        (true, _) => ER_STORED_FUNCTION_PREVENTS_SWITCH_SQL_LOG_BIN,
        (false, true) => ER_INSIDE_TRANSACTION_PREVENTS_SWITCH_SQL_LOG_BIN,
        _ => return Ok(()),
    };
    Err(thd.my_error(code, &[]).into())
}

fn deprecated(thd: &mut Thd, old: &str, new: &str) {
    thd.push_warning(Severity::Warning, ER_WARN_DEPRECATED_SYNTAX, &[old.into(), new.into()]);
}

/// `warn_on_deprecated_charset`
pub fn warn_on_deprecated_charset(thd: &mut Thd, cs: &CharsetInfo, alias: &[u8]) {
    if CollationId(cs.number as u16) == UTF8MB3_GENERAL_CI {
        if alias.eq_ignore_ascii_case(b"utf8") {
            thd.push_warning(Severity::Warning, ER_DEPRECATED_UTF8_ALIAS, &[]);
        } else {
            deprecated(thd, "utf8mb3", "utf8mb4");
        }
    } else if is_deprecated(cs.csname) {
        deprecated(thd, cs.csname, "utf8mb4");
    }
}

/// `warn_on_deprecated_collation`
pub fn warn_on_deprecated_collation(thd: &mut Thd, cs: &CharsetInfo) {
    if cs.csname == "utf8mb3" {
        thd.push_warning(
            Severity::Warning,
            ER_WARN_DEPRECATED_UTF8MB3_COLLATION,
            &[cs.m_coll_name.into()],
        );
    } else if is_deprecated(cs.csname) {
        let args = [cs.m_coll_name.into(), cs.csname.into(), "utf8mb4".into()];
        thd.push_warning(Severity::Warning, ER_WARN_DEPRECATED_COLLATION, &args);
    }
}

fn check_charset(thd: &mut Thd, set: &mut SetVar) -> Checked {
    let (found, given) = match &set.value {
        SetValue::Default => return Ok(()),
        SetValue::Str(s) => (
            get_charset_by_csname(s).or_else(|| get_old_charset_by_name(s)),
            s.clone(),
        ),
        SetValue::Int(n) => (
            CollationId(u16::try_from(*n).unwrap_or(0)).get(),
            n.to_string().into_bytes(),
        ),
        SetValue::Uint(n) => (
            CollationId(u16::try_from(*n).unwrap_or(0)).get(),
            // The message has the number with a sign.
            (*n as i64).to_string().into_bytes(),
        ),
        _ => {
            set.save = Value::Uint(NO_COLLATION.0.into());
            return Ok(());
        }
    };
    let Some(cs) = found else {
        let given = err_conv_string(&given);
        return Err(thd.my_error(ER_UNKNOWN_CHARACTER_SET, &[(&given).into()]).into());
    };
    warn_on_deprecated_charset(
        thd,
        cs,
        if matches!(set.value, SetValue::Str(_)) {
            &given
        } else {
            cs.m_coll_name.as_bytes()
        },
    );
    set.save = Value::Uint(cs.number.into());
    Ok(())
}

fn check_not_null(set: &SetVar) -> Checked {
    if set.value == SetValue::Null {
        Err(Refusal::WrongValue)
    } else {
        Ok(())
    }
}

fn check_charset_not_null(thd: &mut Thd, set: &mut SetVar) -> Checked {
    check_charset(thd, set)?;
    check_not_null(set)
}

/// `SET character_set_database = DEFAULT` takes the character set of the current database, which its owner registers.
fn check_charset_db(thd: &mut Thd, set: &mut SetVar) -> Checked {
    check_session_admin(thd, set)?;
    check_charset_not_null(thd, set)
}

fn check_cs_client(thd: &mut Thd, set: &mut SetVar) -> Checked {
    check_charset_not_null(thd, set)?;
    match CollationId(set.save.as_u64() as u16).get() {
        Some(cs) if cs.mbminlen > 1 => Err(Refusal::WrongValue),
        _ => Ok(()),
    }
}

fn check_collation_not_null(thd: &mut Thd, set: &mut SetVar) -> Checked {
    let (found, given) = match &set.value {
        SetValue::Default => return Ok(()),
        SetValue::Str(s) => (get_charset_by_name(s), s.clone()),
        SetValue::Int(n) => (
            CollationId(u16::try_from(*n).unwrap_or(0)).get(),
            n.to_string().into_bytes(),
        ),
        SetValue::Uint(n) => (
            CollationId(u16::try_from(*n).unwrap_or(0)).get(),
            // The message has the number with a sign.
            (*n as i64).to_string().into_bytes(),
        ),
        _ => return Err(Refusal::WrongValue),
    };
    let Some(cs) = found else {
        let given = err_conv_string(&given);
        return Err(thd.my_error(ER_UNKNOWN_COLLATION, &[(&given).into()]).into());
    };
    warn_on_deprecated_collation(thd, cs);
    set.save = Value::Uint(cs.number.into());
    Ok(())
}

fn check_default_collation_for_utf8mb4(thd: &mut Thd, set: &mut SetVar) -> Checked {
    check_collation_not_null(thd, set)?;
    if set.value == SetValue::Default {
        set.save = set.var.compiled_default();
    }
    let id = CollationId(set.save.as_u64() as u16);
    if id == UTF8MB4_0900_AI_CI || id == UTF8MB4_GENERAL_CI {
        return Ok(());
    }
    let name = id.get().map_or("", |c| c.m_coll_name);
    Err(thd
        .my_error(ER_INVALID_DEFAULT_UTF8MB4_COLLATION, &[name.into()])
        .into())
}

fn check_locale(thd: &mut Thd, set: &mut SetVar) -> Checked {
    let (found, given) = match &set.value {
        SetValue::Default => return Ok(()),
        SetValue::Int(n) => (
            u64::try_from(*n).ok().and_then(my_locale_by_number),
            n.to_string().into_bytes(),
        ),
        SetValue::Uint(n) => (my_locale_by_number(*n), (*n as i64).to_string().into_bytes()),
        // `my_locales_deprecated`
        SetValue::Str(s) if s.eq_ignore_ascii_case(b"sr_YU") => {
            deprecated(thd, "sr_YU", "sr_RS");
            (my_locale_by_name(b"sr_RS"), Vec::new())
        }
        SetValue::Str(s) => (my_locale_by_name(s), s.clone()),
        _ => return Err(Refusal::WrongValue),
    };
    let Some(locale) = found else {
        let given = err_conv_string(&given);
        return Err(thd.my_error(ER_UNKNOWN_LOCALE, &[(&given).into()]).into());
    };
    set.save = Value::Uint(locale.number.into());
    Ok(())
}

/// `expand_sql_mode`: the modes that stand for others, and the warning about half of the strict mode.
pub fn expand_sql_mode(mode: SqlMode, thd: &mut Thd) -> SqlMode {
    let (mode, merged) = expansion(mode);
    if merged {
        thd.push_warning(Severity::Warning, ER_SQL_MODE_MERGED, &[]);
    }
    mode
}

/// The same for the value of the command line, which nobody can be warned about.
pub fn expand_sql_mode_silently(mode: SqlMode) -> SqlMode {
    expansion(mode).0
}

fn expansion(mut mode: SqlMode) -> (SqlMode, bool) {
    if mode & MODE_ANSI != 0 {
        mode |=
            MODE_REAL_AS_FLOAT | MODE_PIPES_AS_CONCAT | MODE_ANSI_QUOTES | MODE_IGNORE_SPACE | MODE_ONLY_FULL_GROUP_BY;
    }
    const SUB: SqlMode = MODE_NO_ZERO_IN_DATE | MODE_NO_ZERO_DATE | MODE_ERROR_FOR_DIVISION_BY_ZERO;
    const STRICT: SqlMode = MODE_STRICT_TRANS_TABLES | MODE_STRICT_ALL_TABLES;
    if mode & MODE_TRADITIONAL != 0 {
        mode |= STRICT | SUB | MODE_NO_ENGINE_SUBSTITUTION;
    }
    let merged = mode & (STRICT | SUB) != 0 && (mode & SUB != SUB || mode & STRICT == 0);
    (mode, merged)
}

fn check_sql_mode(thd: &mut Thd, set: &mut SetVar) -> Checked {
    let mut mode = expand_sql_mode(set.save.as_u64(), thd);
    let unknown = mode & !(MODE_ALLOWED_MASK | MODE_IGNORED_MASK);
    let removed = mode & !MODE_ALLOWED_MASK;
    let replays = thd.variables.pseudo_replica_mode && !thd.in_stored_program;
    if unknown != 0 || removed != 0 && !replays {
        let bits = if unknown != 0 { unknown } else { removed };
        return Err(thd.my_error(ER_UNSUPPORTED_SQL_MODE, &[bits.into()]).into());
    }
    if removed != 0 {
        thd.push_warning(Severity::Warning, ER_WARN_REMOVED_SQL_MODE, &[removed.into()]);
        mode &= MODE_ALLOWED_MASK;
    }
    if mode & MODE_PAD_CHAR_TO_FULL_LENGTH != 0 {
        thd.push_warning(
            Severity::Warning,
            ER_WARN_DEPRECATED_SQLMODE,
            &["PAD_CHAR_TO_FULL_LENGTH".into()],
        );
    }
    set.save = Value::Uint(mode);
    Ok(())
}

fn session_readonly(thd: &mut Thd, set: &mut SetVar) -> Checked {
    if set.is_global_persist() {
        return Ok(());
    }
    Err(thd
        .my_error(
            ER_VARIABLE_IS_READONLY,
            &["SESSION".into(), set.var.name.into(), "GLOBAL".into()],
        )
        .into())
}

fn check_log_error_services(thd: &mut Thd, set: &mut SetVar) -> Checked {
    use error_log::LogErrorStackError::*;
    let Some(text) = set.save.as_bytes().map(|t| String::from_utf8_lossy(t).into_owned()) else {
        return Err(Refusal::WrongValue);
    };
    let name = set.var.name;
    if text.is_empty() {
        thd.push_warning(
            Severity::Warning,
            ER_EMPTY_PIPELINE_FOR_ERROR_LOG_SERVICE,
            &[name.into()],
        );
        return Ok(());
    }
    match error_log::check_services(&text) {
        Ok(()) => {}
        Err(NoPfsSupport) => thd.push_warning(Severity::Note, ER_DA_ERROR_LOG_TABLE_DISABLED, &[]),
        Err(MultipleFilters) => thd.push_warning(Severity::Note, ER_DA_ERROR_LOG_MULTIPLE_FILTERS, &[]),
        Err(Wrong(at)) => {
            let args = [name.into(), text[at..].into()];
            thd.push_warning(Severity::Warning, ER_CANT_SET_ERROR_LOG_SERVICE, &args);
            return Err(Refusal::WrongValue);
        }
    }
    Ok(())
}

fn check_log_error_suppression_list(thd: &mut Thd, set: &mut SetVar) -> Checked {
    let Some(text) = set.save.as_bytes().map(|t| String::from_utf8_lossy(t).into_owned()) else {
        return Err(Refusal::WrongValue);
    };
    error_log::parse_suppression_list(&text, false).map_err(|at| {
        let args = [set.var.name.into(), text[at..].into()];
        thd.push_warning(Severity::Warning, ER_CANT_SET_ERROR_SUPPRESSION_LIST, &args);
        Refusal::WrongValue
    })
}

fn below_limit(thd: &mut Thd, below: bool) -> Checked {
    if below {
        let args = ["max_allowed_packet".into(), "net_buffer_length".into()];
        thd.push_warning(Severity::Warning, WARN_OPTION_BELOW_LIMIT, &args);
    }
    Ok(())
}

fn check_max_allowed_packet(thd: &mut Thd, set: &mut SetVar) -> Checked {
    session_readonly(thd, set)?;
    let below = set.save.as_u64() < global_system_variables().net_buffer_length;
    below_limit(thd, below)
}

fn check_net_buffer_length(thd: &mut Thd, set: &mut SetVar) -> Checked {
    session_readonly(thd, set)?;
    let below = set.save.as_u64() > global_system_variables().max_allowed_packet;
    below_limit(thd, below)
}

fn check_max_delayed_threads(thd: &mut Thd, set: &mut SetVar) -> Checked {
    check_session_admin_no_super(thd, set)?;
    let n = set.save.as_u64();
    if !set.is_global_persist() && n != 0 && n != global_system_variables().max_delayed_threads {
        return Err(Refusal::WrongValue);
    }
    Ok(())
}

fn limit_parser_max_mem_size(thd: &mut Thd, set: &mut SetVar) -> Checked {
    let most = global_system_variables().parser_max_mem_size;
    let given = set.save.as_u64();
    if set.is_global_persist() || given <= most || is_super(thd) {
        return Ok(());
    }
    set.save = Value::Uint(most);
    Ok(throw_bounds_warning(
        thd,
        "parser_max_mem_size",
        true,
        given.to_string().as_bytes(),
    )?)
}

fn check_optimizer_switch(thd: &mut Thd, set: &mut SetVar) -> Checked {
    const HYPERGRAPH_OPTIMIZER: u64 = 1 << 24;
    if set.save.as_u64() & HYPERGRAPH_OPTIMIZER != 0 && thd.variables.optimizer_switch & HYPERGRAPH_OPTIMIZER == 0 {
        let what = "this build configuration; to enable it, build with CMake option WITH_HYPERGRAPH_OPTIMIZER=ON";
        return Err(thd.my_error(ER_HYPERGRAPH_NOT_SUPPORTED_YET, &[what.into()]).into());
    }
    Ok(())
}

/// Whether the session has locked tables is their owner's to add.
fn check_read_only(thd: &mut Thd, _: &mut SetVar) -> Checked {
    if thd.in_active_multi_stmt_transaction() {
        return Err(thd.my_error(ER_LOCK_OR_ACTIVE_TRANSACTION, &[]).into());
    }
    Ok(())
}

fn check_tx_characteristics(thd: &mut Thd, set: &mut SetVar) -> Checked {
    if set.var_type == VarType::Default && (thd.in_active_multi_stmt_transaction() || thd.in_sub_stmt != 0) {
        return Err(thd.my_error(ER_CANT_CHANGE_TX_CHARACTERISTICS, &[]).into());
    }
    Ok(())
}

fn check_timestamp(thd: &mut Thd, set: &mut SetVar) -> Checked {
    // TYPE_TIMESTAMP_MIN_VALUE, TYPE_TIMESTAMP_MAX_VALUE
    let v = set.save.as_f64();
    if set.value == SetValue::Default || v == 0.0 || (1.0..=f64::from(i32::MAX)).contains(&v) {
        return Ok(());
    }
    Err(set.wrong_value(thd, &double_text(v)).into())
}

fn check_init_string(_: &mut Thd, set: &mut SetVar) -> Checked {
    if set.save == Value::Null {
        set.save = Value::Str(Str::Static(""));
    }
    Ok(())
}

fn check_not_empty_set(_: &mut Thd, set: &mut SetVar) -> Checked {
    if set.save.as_u64() == 0 {
        Err(Refusal::WrongValue)
    } else {
        Ok(())
    }
}

fn check_slow_log_extra(thd: &mut Thd, _: &mut SetVar) -> Checked {
    const LOG_FILE: u64 = 2;
    if GLOBAL.log_output.get() & LOG_FILE == 0 {
        thd.push_warning(
            Severity::Warning,
            ER_SLOW_LOG_MODE_IGNORED_WHEN_NOT_LOGGING_TO_FILE,
            &[],
        );
    }
    Ok(())
}

fn check_replica_allow_higher_version_source(thd: &mut Thd, _: &mut SetVar) -> Checked {
    let may = has(thd, "REPLICATION_SLAVE_ADMIN") || is_super(thd);
    need(
        thd,
        may,
        "SYSTEM_VARIABLES_ADMIN plus REPLICATION_SLAVE_ADMIN, or SUPER",
    )
}

fn check_offline_mode(thd: &mut Thd, _: &mut SetVar) -> Checked {
    let may = has(thd, "CONNECTION_ADMIN") || is_super(thd);
    need(thd, may, "SYSTEM_VARIABLES_ADMIN plus CONNECTION_ADMIN or SUPER")
}

fn check_keyring_access(thd: &mut Thd, _: &mut SetVar) -> Checked {
    if is_super(thd) || has(thd, "ENCRYPTION_KEY_ADMIN") {
        return Ok(());
    }
    Err(thd
        .my_error(
            ER_KEYRING_ACCESS_DENIED_ERROR,
            &["SUPER or ENCRYPTION_KEY_ADMIN".into()],
        )
        .into())
}

fn check_binlog_encryption_admin(thd: &mut Thd, _: &mut SetVar) -> Checked {
    let may = has(thd, "BINLOG_ENCRYPTION_ADMIN") || is_super(thd);
    need(thd, may, "SUPER or BINLOG_ENCRYPTION_ADMIN")
}

fn check_group_replication_consistency(thd: &mut Thd, set: &mut SetVar) -> Checked {
    if matches!(set.var_type, VarType::Global | VarType::Persist) {
        let may = is_super(thd) || has(thd, "GROUP_REPLICATION_ADMIN");
        need(thd, may, "SUPER or GROUP_REPLICATION_ADMIN")?;
    }
    check_outside_trx(thd, set)
}

fn check_set_default_table_encryption_access(thd: &mut Thd, set: &mut SetVar) -> Checked {
    let same = !set.is_global_persist() && set.save.as_u64() == u64::from(thd.variables.default_table_encryption);
    let admin = has(thd, "SYSTEM_VARIABLES_ADMIN") && has(thd, "TABLE_ENCRYPTION_ADMIN");
    let may = same || is_super(thd) || admin;
    need(thd, may, "SUPER or SYSTEM_VARIABLES_ADMIN and TABLE_ENCRYPTION_ADMIN")
}

fn check_set_table_encryption_privilege_access(thd: &mut Thd, _: &mut SetVar) -> Checked {
    let may = is_super(thd);
    need(thd, may, "SUPER")
}

fn check_set_require_row_format(thd: &mut Thd, set: &mut SetVar) -> Checked {
    let leaves = thd.variables.require_row_format && set.save.as_u64() == 0;
    let may = !leaves || is_super(thd) || has(thd, "SYSTEM_VARIABLES_ADMIN") || has(thd, "SESSION_VARIABLES_ADMIN");
    need(thd, may, "SUPER or SYSTEM_VARIABLES_ADMIN or SESSION_VARIABLES_ADMIN")
}

/// `validate_compression_attributes`: one to three of the known algorithms.
fn check_set_protocol_compression_algorithms(thd: &mut Thd, set: &mut SetVar) -> Checked {
    let Some(list) = set.save.as_bytes().map(<[u8]>::to_vec) else {
        return Err(Refusal::WrongValue);
    };
    let names: Vec<&[u8]> = list.split(|&c| c == b',').filter(|n| !n.is_empty()).collect();
    if names.is_empty() {
        return Err(Refusal::WrongValue);
    }
    if names.len() > 3 {
        return Err(thd.my_error(ER_WRONG_COMPRESSION_ALGORITHM_CLIENT, &["".into()]).into());
    }
    for name in names {
        if ![&b"zlib"[..], b"zstd", b"uncompressed"]
            .iter()
            .any(|n| n.eq_ignore_ascii_case(name))
        {
            return Err(Refusal::WrongValue);
        }
    }
    Ok(())
}

fn check_tls_version(_: &mut Thd, set: &mut SetVar) -> Checked {
    let Some(list) = set.save.as_bytes() else {
        return Err(Refusal::WrongValue);
    };
    match validate_tls_version(list) {
        true => Ok(()),
        false => Err(Refusal::WrongValue),
    }
}

/// `validate_tls_version`: `true` when the server knows all of them.
pub fn validate_tls_version(list: &[u8]) -> bool {
    let known = |v: &[u8]| v.eq_ignore_ascii_case(b"TLSv1.2") || v.eq_ignore_ascii_case(b"TLSv1.3");
    // `getline` gives no token after a last comma.
    let list = list.strip_suffix(b",").unwrap_or(list);
    list.is_empty() || list.split(|&c| c == b',').all(known)
}

fn with_note(thd: &mut Thd, name: &str, note: &str) {
    thd.push_warning(
        Severity::Warning,
        ER_WARN_DEPRECATED_WITH_NOTE,
        &[name.into(), note.into()],
    );
}

fn restrict_fk_on_non_standard_key_check(thd: &mut Thd, set: &mut SetVar) -> Checked {
    if set.save.as_u64() == 0 {
        let note = "Foreign key referring to non-unique or partial keys is unsafe and may break replication.";
        with_note(thd, set.var.name, note);
    } else {
        thd.push_warning(
            Severity::Warning,
            ER_WARN_DEPRECATED_SYNTAX_NO_REPLACEMENT,
            &[set.var.name.into()],
        );
    }
    Ok(())
}

fn enable_cascade_triggers_check(thd: &mut Thd, set: &mut SetVar) -> Checked {
    if set.save.as_u64() == 0 {
        with_note(
            thd,
            set.var.name,
            "Triggers on child table will not fire during foreign key cascade.",
        );
    } else if GLOBAL.innodb_native_foreign_keys.get() {
        let note = "Enabling trigger execution on child table is supported only with SQL Foreign Key handling \
                    (i.e with innodb_native_foreign_keys = OFF).";
        with_note(thd, set.var.name, note);
    } else {
        thd.push_warning(
            Severity::Warning,
            ER_WARN_DEPRECATED_SYNTAX_NO_REPLACEMENT,
            &[set.var.name.into()],
        );
    }
    Ok(())
}

fn event_scheduler_check(thd: &mut Thd, set: &mut SetVar) -> Checked {
    const EVENTS_DISABLED: u64 = 2;
    if set.save.as_u64() == EVENTS_DISABLED {
        return Err(Refusal::WrongValue);
    }
    if GLOBAL.event_scheduler.get() == EVENTS_DISABLED {
        let option = "--event-scheduler=DISABLED or --skip-grant-tables";
        return Err(thd.my_error(ER_OPTION_PREVENTS_STATEMENT, &[option.into()]).into());
    }
    Ok(())
}

/// Of a session that replays no log; the replication has the rest.
pub fn check_pseudo_replica_mode(thd: &mut Thd, set: &mut SetVar) -> Checked {
    check_session_admin_or_replication_applier(thd, set)?;
    check_outside_trx(thd, set)?;
    let text = match (thd.variables.pseudo_replica_mode, set.save.as_u64() != 0) {
        (false, false) => "'pseudo_replica_mode' change was ineffective.",
        (true, false) => "Replica applier execution mode not active, statement ineffective.",
        _ => return Ok(()),
    };
    thd.push_warning_text(Severity::Warning, ER_WRONG_VALUE_FOR_VAR, text.into());
    Ok(())
}

fn check_external_table_storage_engine(thd: &mut Thd, set: &mut SetVar) -> Checked {
    let SetValue::Str(name) = &set.value else { return Ok(()) };
    // No engine here takes external tables.
    let code = if resolve_engine(name).is_some() {
        ER_EXTERNAL_TABLE_ENGINE_NOT_SUPPORTED
    } else {
        ER_UNKNOWN_STORAGE_ENGINE
    };
    Err(thd.my_error(code, &[name.into()]).into())
}

fn check_storage_engine(thd: &mut Thd, set: &mut SetVar) -> Checked {
    check_not_null(set)?;
    // HTON_NO_DEFAULT_ENGINE_SUPPORT
    match set.save.as_bytes() {
        Some(name @ b"PERFORMANCE_SCHEMA") => Err(thd.my_error(ER_ENGINE_CANNOT_BE_DEFAULT, &[name.into()]).into()),
        _ => Ok(()),
    }
}

fn builtin_check(name: &str) -> Option<CheckFn> {
    macro_rules! table {
        ($($f:ident)*; $($n:literal => $g:ident,)*) => {
            match name {
                $(stringify!($f) => Some($f as CheckFn),)*
                $($n => Some($g as CheckFn),)*
                _ => None,
            }
        };
    }
    table! {
        check_session_admin check_session_admin_no_super check_session_admin_or_replication_applier check_outside_trx
        check_session_admin_outside_trx_outside_sf check_session_admin_outside_trx_outside_sf_outside_sp
        check_explicit_defaults_for_timestamp prevent_global_rbr_exec_mode_idempotent binlog_format_check
        check_binlog_row_image check_binlog_trx_compression binlog_direct_check check_sql_log_bin check_charset
        check_charset_not_null check_charset_db check_cs_client check_collation_not_null
        check_default_collation_for_utf8mb4 check_locale check_sql_mode session_readonly check_max_allowed_packet
        check_net_buffer_length check_max_delayed_threads limit_parser_max_mem_size check_optimizer_switch check_read_only
        check_timestamp check_init_string check_not_empty_set check_slow_log_extra
        check_replica_allow_higher_version_source check_offline_mode check_keyring_access check_binlog_encryption_admin
        check_group_replication_consistency check_set_default_table_encryption_access
        check_set_table_encryption_privilege_access check_set_require_row_format
        check_set_protocol_compression_algorithms check_tls_version restrict_fk_on_non_standard_key_check
        enable_cascade_triggers_check event_scheduler_check check_pseudo_replica_mode
        check_external_table_storage_engine check_storage_engine check_log_error_services
        check_log_error_suppression_list check_authentication_policy check_binlog_row_value_options check_ftb_syntax
        check_gtid_next check_gtid_purged check_log_path check_resultset_metadata check_slave_skip_counter
        check_track_session_sys_vars check_tls12_ciphers check_tls13_ciphers caching_sha2_digest_round_check
        caching_sha2_enforce_format_check check_compression_level_range sysvar_check_authid_string;
        "check_cs_filesystem" => check_charset_db,
        "check_collation_db" => check_collation_not_null,
        "check_admin_tls_version" => check_tls_version,
        "check_transaction_isolation" => check_tx_characteristics,
        "check_transaction_read_only" => check_tx_characteristics,
        "innodb_check_session_admin" => innodb_check_session_admin,
        "check_require_secure_transport" => nothing_to_check,
    }
}

fn check_authentication_policy(_: &mut Thd, set: &mut SetVar) -> Checked {
    let text = set.save.as_bytes().ok_or(Refusal::WrongValue)?;
    match parse_authentication_policy(&String::from_utf8_lossy(text)) {
        Some(_) => Ok(()),
        None => Err(Refusal::WrongValue),
    }
}

/// One factor of `authentication_policy`: the plugin that has to be used, or the one that is taken when an account names
/// none. Neither stands for "any", an empty factor for "none is needed".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Factor {
    pub mandatory: Option<String>,
    pub default: Option<String>,
    pub optional: bool,
}

/// `Policy::parse`, `Policy::validate`: `None` for a list that is not allowed.
pub fn parse_authentication_policy(list: &str) -> Option<Vec<Factor>> {
    const MAX_AUTH_FACTORS: usize = 3;
    // A plugin that keeps its secret in the account, and may come first; the others have to be loaded.
    let internal = |name: &str| ["caching_sha2_password", "sha256_password"].contains(&name);
    let external = |name: &str| ["auth_socket"].contains(&name);
    let mut factors: Vec<Factor> = Vec::new();
    for spec in list.split(',') {
        let (mandatory, default) = match spec.split_once(':') {
            Some((m, d)) => (m.trim(), Some(d.trim())),
            None => (spec.trim(), None),
        };
        let first = factors.is_empty();
        let factor = match (mandatory, default) {
            ("", None) if !first => Factor {
                optional: true,
                ..Factor::default()
            },
            ("", _) => return None,
            _ if factors.iter().any(|f| f.optional) => return None,
            ("*", None) => Factor::default(),
            ("*", Some(name)) if !name.is_empty() && !name.contains(['*', ':']) => Factor {
                default: Some(name.into()),
                ..Factor::default()
            },
            (name, None) if !name.contains('*') => Factor {
                mandatory: Some(name.into()),
                ..Factor::default()
            },
            _ => return None,
        };
        let known = match factor.mandatory.as_ref().or(factor.default.as_ref()) {
            Some(name) if first => internal(name) || external(name),
            Some(name) => external(name),
            None => true,
        };
        if !known {
            return None;
        }
        factors.push(factor);
    }
    (factors.len() <= MAX_AUTH_FACTORS).then_some(factors)
}

fn check_binlog_row_value_options(thd: &mut Thd, set: &mut SetVar) -> Checked {
    check_session_admin_outside_trx_outside_sf_outside_sp(thd, set)?;
    if set.save.as_u64() == 0 {
        return Ok(());
    }
    const BINLOG_FORMAT_STMT: u64 = 1;
    const BINLOG_ROW_IMAGE_FULL: u64 = 2;
    let session = !set.is_global_persist();
    let mut code = ER_WARN_BINLOG_PARTIAL_UPDATES_DISABLED;
    let what = match () {
        () if !GLOBAL.log_bin.get() => "the binary log is closed",
        () if session && !thd.variables.sql_log_bin => "the binary log is disabled",
        () if of_scope(thd, set, |v| v.binlog_format) == BINLOG_FORMAT_STMT => "binlog_format=STATEMENT",
        () if of_scope(thd, set, |v| v.binlog_row_image) == BINLOG_ROW_IMAGE_FULL => {
            code = ER_WARN_BINLOG_PARTIAL_UPDATES_SUGGESTS_PARTIAL_IMAGES;
            "binlog_row_image=FULL"
        }
        () => return Ok(()),
    };
    thd.push_warning(Severity::Warning, code, &[what.into(), "PARTIAL_JSON".into()]);
    Ok(())
}

/// `ft_boolean_check_syntax_string`
fn check_ftb_syntax(_: &mut Thd, set: &mut SetVar) -> Checked {
    let text = set.save.as_bytes().ok_or(Refusal::WrongValue)?;
    let twice = |(i, c): (usize, &u8)| text[..i].iter().enumerate().any(|(j, d)| c == d && (i, j) != (11, 10));
    let good = text.len() == 14
        && (text[0] == b' ' || text[1] == b' ')
        && !text.iter().any(|c| *c > 127 || c.is_ascii_alphanumeric())
        && !text.iter().enumerate().any(twice);
    if good { Ok(()) } else { Err(Refusal::WrongValue) }
}

/// The parts that look at an XA transaction are its owner's to add.
fn check_gtid_next(thd: &mut Thd, set: &mut SetVar) -> Checked {
    if thd.in_sub_stmt != 0 {
        return not_settable(thd, set, ER_VARIABLE_NOT_SETTABLE_IN_SF_OR_TRIGGER);
    }
    if thd.in_active_multi_stmt_transaction() {
        return not_settable(thd, set, ER_VARIABLE_NOT_SETTABLE_IN_TRANSACTION);
    }
    let text = set.save.as_bytes().map(<[u8]>::to_vec);
    if set.value != SetValue::Default && text.is_none() {
        return Err(Refusal::WrongValue);
    }
    let text = text.unwrap_or_default();
    let spec = GtidSpecification::parse(&text);
    if spec.as_ref().is_ok_and(GtidSpecification::is_tagged) {
        let may = (session_admin(thd, set) || has(thd, "REPLICATION_APPLIER")) && has(thd, "TRANSACTION_GTID_TAG");
        let what = "the TRANSACTION_GTID_TAG and at least one of the: SYSTEM_VARIABLES_ADMIN, SESSION_VARIABLES_ADMIN or \
                    REPLICATION_APPLIER";
        if !may {
            return Err(thd.my_error(ER_SPECIFIC_ACCESS_DENIED, &[what.into()]).into());
        }
    } else {
        check_session_admin_or_replication_applier(thd, set)?;
    }
    // Gtid_specification::parse, in the update there.
    let Ok(spec) = spec else {
        let args = [(&text).into()];
        return Err(thd.my_error(ER_MALFORMED_GTID_SPECIFICATION, &args).into());
    };
    set.save = Value::Str(spec.to_string().as_bytes().into());
    Ok(())
}

/// The part that asks for group replication is its owner's to add.
fn check_gtid_purged(thd: &mut Thd, set: &mut SetVar) -> Checked {
    if set.value == SetValue::Default {
        return Err(thd.my_error(ER_NO_DEFAULT, &[set.var.name.into()]).into());
    }
    let valid = set.save.as_bytes().is_some_and(|text| GtidSet::parse(text).is_ok());
    if !valid {
        return Err(Refusal::WrongValue);
    }
    check_session_admin_outside_trx_outside_sf(thd, set)
}

fn check_log_path(thd: &mut Thd, set: &mut SetVar) -> Checked {
    const FN_REFLEN: usize = 512;
    const FN_LEN: usize = 256;
    if set.value == SetValue::Default {
        return Ok(());
    }
    let name = set.save.as_bytes().ok_or(Refusal::WrongValue)?.to_vec();
    let ends = |tail: &[u8]| name.len() > 3 && name[name.len() - 4..].eq_ignore_ascii_case(tail);
    if name.is_empty() || ends(b".ini") || ends(b".cnf") {
        return Err(Refusal::WrongValue);
    }
    let slash = name.iter().rposition(|&c| c == b'/').map_or(0, |i| i + 1);
    let too_long = |thd: &mut Thd| Err(thd.my_error(ER_PATH_LENGTH, &[set.var.name.into()]).into());
    if name.len() > FN_REFLEN {
        return too_long(thd);
    }
    let path = std::path::Path::new(std::ffi::OsStr::from_bytes(&name));
    if let Ok(meta) = std::fs::metadata(path) {
        let good = meta.is_file() && meta.mode() & 0o200 != 0;
        return if good { Ok(()) } else { Err(Refusal::WrongValue) };
    }
    if name.len() - slash >= FN_LEN {
        return too_long(thd);
    }
    let dir = std::path::Path::new(std::ffi::OsStr::from_bytes(&name[..slash]));
    let writable = |m: std::fs::Metadata| m.is_dir() && m.mode() & 0o222 != 0;
    if slash == 0 || std::fs::metadata(dir).is_ok_and(writable) {
        Ok(())
    } else {
        Err(Refusal::WrongValue)
    }
}

fn check_resultset_metadata(thd: &mut Thd, set: &mut SetVar) -> Checked {
    const RESULTSET_METADATA_FULL: u64 = 1;
    const CLIENT_OPTIONAL_RESULTSET_METADATA: u32 = 1 << 25;
    if set.save.as_u64() != RESULTSET_METADATA_FULL && thd.client_capabilities & CLIENT_OPTIONAL_RESULTSET_METADATA == 0
    {
        let what = "optional metadata transfer";
        return Err(thd.my_error(ER_CLIENT_DOES_NOT_SUPPORT, &[what.into()]).into());
    }
    Ok(())
}

const GTID_MODE_ON: u64 = 3;

fn check_slave_skip_counter(thd: &mut Thd, set: &mut SetVar) -> Checked {
    if GLOBAL.gtid_mode.get() == GTID_MODE_ON && set.save.as_u64() > 0 {
        thd.push_warning(
            Severity::Warning,
            ER_SQL_REPLICA_SKIP_COUNTER_USED_WITH_GTID_MODE_ON,
            &[],
        );
    }
    Ok(())
}

/// `Session_sysvars_tracker::check`: the list may name what is no variable.
fn check_track_session_sys_vars(thd: &mut Thd, set: &mut SetVar) -> Checked {
    let Some(list) = set.save.as_bytes().map(<[u8]>::to_vec) else {
        return Ok(());
    };
    let mut seen: Vec<String> = Vec::new();
    if list == b"*" {
        return Ok(());
    }
    for token in list.split(|&c| c == b',') {
        let name = token.trim_ascii();
        if name.is_empty() {
            continue;
        }
        if find_sys_var(name).is_none() {
            let token = String::from_utf8_lossy(token);
            let text = format!("{token} is not a valid system variable and will be ignored.");
            thd.push_warning_text(Severity::Warning, ER_WRONG_VALUE_FOR_VAR, text.into_bytes());
            continue;
        }
        let key = String::from_utf8_lossy(name).to_ascii_lowercase();
        if seen.contains(&key) {
            return Err(thd.my_error(ER_DUP_LIST_ENTRY, &[name.into()]).into());
        }
        seen.push(key);
    }
    Ok(())
}

pub const DEFAULT_TLS13_CIPHERS: &str =
    "TLS_AES_128_GCM_SHA256:TLS_AES_256_GCM_SHA384:TLS_CHACHA20_POLY1305_SHA256:TLS_AES_128_CCM_SHA256";
pub const DEFAULT_TLS12_CIPHERS: &str = "ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES256-GCM-SHA384:\
    ECDHE-ECDSA-CHACHA20-POLY1305:ECDHE-ECDSA-AES256-CCM:ECDHE-ECDSA-AES128-CCM:ECDHE-RSA-AES128-GCM-SHA256:\
    ECDHE-RSA-AES256-GCM-SHA384:ECDHE-RSA-CHACHA20-POLY1305:DHE-RSA-AES128-GCM-SHA256:DHE-RSA-AES256-GCM-SHA384:\
    DHE-RSA-AES256-CCM:DHE-RSA-AES128-CCM:DHE-RSA-CHACHA20-POLY1305";

/// `validate_ciphers`: `true` when all of them are allowed; the log is told of each that is not.
pub fn validate_ciphers(option: &str, ciphers: &str, allowed: &str) -> bool {
    let mut good = true;
    for cipher in ciphers.split(':').filter(|_| !ciphers.is_empty()) {
        let cipher = cipher.replace(' ', "");
        if !cipher.starts_with('!') && !allowed.contains(&cipher) {
            error_log::log_err!(error_log::ERROR_LEVEL, ER_BLOCKED_CIPHER, option, &cipher);
            good = false;
        }
    }
    good
}

fn check_ciphers(set: &SetVar, allowed: &str) -> Checked {
    let list = String::from_utf8_lossy(set.save.as_bytes().unwrap_or(b"")).into_owned();
    if validate_ciphers(set.var.name, &list, allowed) {
        Ok(())
    } else {
        Err(Refusal::WrongValue)
    }
}

fn check_tls12_ciphers(_: &mut Thd, set: &mut SetVar) -> Checked {
    check_ciphers(set, DEFAULT_TLS12_CIPHERS)
}

fn check_tls13_ciphers(_: &mut Thd, set: &mut SetVar) -> Checked {
    check_ciphers(set, DEFAULT_TLS13_CIPHERS)
}

fn check_compression_level_range(_: &mut Thd, set: &mut SetVar) -> Checked {
    let n = match set.value {
        SetValue::Default => return Ok(()),
        SetValue::Int(n) => n as i32,
        SetValue::Uint(n) => n as i32,
        _ => return Err(Refusal::WrongValue),
    };
    let Kind::Int(min, max, _) = set.var.kind else {
        return Ok(());
    };
    // That of zstd is negative; 0 is no level of it.
    let min = min as i32;
    if !(min..=max as i32).contains(&n) || n == 0 && min < 0 {
        return Err(Refusal::WrongValue);
    }
    set.save = Value::Int(n.into());
    Ok(())
}

fn caching_sha2_digest_round_check(_: &mut Thd, set: &mut SetVar) -> Checked {
    let n = match set.value {
        SetValue::Default => return Ok(()),
        SetValue::Int(n) => n,
        SetValue::Uint(n) => n as i64,
        _ => return Err(Refusal::WrongValue),
    };
    if !(5000..=4_095_000).contains(&n) {
        return Err(Refusal::WrongValue);
    }
    set.save = Value::Uint(n as u64);
    Ok(())
}

fn caching_sha2_enforce_format_check(thd: &mut Thd, set: &mut SetVar) -> Checked {
    let wrong = |thd: &mut Thd, text: &[u8]| Err(set.wrong_value(thd, text).into());
    let on = match &set.value {
        SetValue::Default => return Ok(()),
        SetValue::Null => return Err(Refusal::WrongValue),
        SetValue::Int(n @ (0 | 1)) => *n == 1,
        SetValue::Int(n) => return wrong(thd, n.to_string().as_bytes()),
        SetValue::Uint(n) => return wrong(thd, (*n as i64).to_string().as_bytes()),
        SetValue::Str(s) if s.eq_ignore_ascii_case(b"ON") || s == b"1" => true,
        SetValue::Str(s) if s.eq_ignore_ascii_case(b"OFF") || s == b"0" => false,
        SetValue::Str(s) => return wrong(thd, s),
        SetValue::Real(_) | SetValue::Decimal(_) => {
            let args = [set.var.name.into()];
            return Err(thd.my_error(ER_WRONG_TYPE_FOR_VAR, &args).into());
        }
    };
    set.save = Value::Bool(on);
    Ok(())
}

/// What the list says of the roles is the accounts' to check.
pub fn sysvar_check_authid_string(thd: &mut Thd, set: &mut SetVar) -> Checked {
    let may = has(thd, "ROLE_ADMIN");
    let what = "SYSTEM_VARIABLES_ADMIN or SUPER privileges, as well as the ROLE_ADMIN";
    need(thd, may, what)?;
    check_init_string(thd, set)
}

/// `check_require_secure_transport` asks for shared memory, on Windows.
fn nothing_to_check(_: &mut Thd, _: &mut SetVar) -> Checked {
    Ok(())
}

type Updated = Result<(), Reported>;

/// Changes the variables of the scope that was set.
fn in_scope(thd: &mut Thd, var_type: VarType, change: impl FnOnce(&mut SystemVariables)) {
    if var_type == VarType::Global {
        change(&mut global_system_variables_mut())
    } else {
        change(&mut thd.variables)
    }
}

fn put_bit(v: &mut SystemVariables, bit: u64, on: bool) {
    v.option_bits = if on { v.option_bits | bit } else { v.option_bits & !bit };
}

fn fix_sql_mode(thd: &mut Thd, _: &SetVar, var_type: VarType) -> Updated {
    if var_type != VarType::Global {
        let on = thd.variables.sql_mode & MODE_NO_BACKSLASH_ESCAPES != 0;
        thd.server_status = thd.server_status & !SERVER_STATUS_NO_BACKSLASH_ESCAPES
            | if on { SERVER_STATUS_NO_BACKSLASH_ESCAPES } else { 0 };
    }
    Ok(())
}

fn fix_autocommit(thd: &mut Thd, _: &SetVar, var_type: VarType) -> Updated {
    let was_off = thd.variables.option_bits & OPTION_NOT_AUTOCOMMIT != 0;
    in_scope(thd, var_type, |v| {
        put_bit(v, OPTION_NOT_AUTOCOMMIT, v.option_bits & OPTION_AUTOCOMMIT == 0)
    });
    if var_type != VarType::Global {
        if thd.variables.option_bits & OPTION_AUTOCOMMIT != 0 {
            // A transaction goes on when autocommit was on already.
            if was_off {
                thd.variables.option_bits &= !OPTION_BEGIN;
            }
            thd.server_status |= SERVER_STATUS_AUTOCOMMIT;
        } else {
            thd.server_status &= !SERVER_STATUS_AUTOCOMMIT;
        }
    }
    Ok(())
}

fn fix_max_join_size(thd: &mut Thd, _: &SetVar, var_type: VarType) -> Updated {
    in_scope(thd, var_type, |v| {
        put_bit(v, OPTION_BIG_SELECTS, v.max_join_size == HA_POS_ERROR)
    });
    Ok(())
}

fn fix_sql_log_bin_after_update(thd: &mut Thd, _: &SetVar, _: VarType) -> Updated {
    let on = thd.variables.sql_log_bin;
    put_bit(&mut thd.variables, OPTION_BIN_LOG, on);
    Ok(())
}

fn update_cached_long_query_time(thd: &mut Thd, _: &SetVar, var_type: VarType) -> Updated {
    in_scope(thd, var_type, |v| {
        v.long_query_time_us = (v.long_query_time * 1e6) as u64
    });
    Ok(())
}

fn update_deprecated(thd: &mut Thd, set: &SetVar, _: VarType) -> Updated {
    let text = format(
        text_in(ER_WARN_DEPRECATED_SYSVAR_UPDATE, thd.message_language),
        &[set.var.name.into()],
    );
    thd.push_warning_text(Severity::Warning, ER_WARN_DEPRECATED_SYNTAX_NO_REPLACEMENT, text);
    Ok(())
}

fn performance_schema_show_processlist_update(thd: &mut Thd, _: &SetVar, _: VarType) -> Updated {
    let note = "When it is removed, SHOW PROCESSLIST will always use the performance schema implementation.";
    with_note(thd, "@@performance_schema_show_processlist", note);
    Ok(())
}

/// The global read lock around the change is its owner's to add.
fn fix_read_only(_: &mut Thd, _: &SetVar, _: VarType) -> Updated {
    if !GLOBAL.read_only.get() {
        GLOBAL.super_read_only.set(false);
    }
    Ok(())
}

fn fix_super_read_only(_: &mut Thd, _: &SetVar, _: VarType) -> Updated {
    if GLOBAL.super_read_only.get() {
        GLOBAL.read_only.set(true);
    }
    Ok(())
}

fn fix_log_error_services(_: &mut Thd, _: &SetVar, _: VarType) -> Updated {
    // Checked before.
    let _ = error_log::set_services(&text_of(GLOBAL.log_error_services.get()));
    Ok(())
}

fn fix_log_error_suppression_list(_: &mut Thd, _: &SetVar, _: VarType) -> Updated {
    let _ = error_log::parse_suppression_list(&text_of(GLOBAL.log_error_suppression_list.get()), true);
    Ok(())
}

fn update_log_error_verbosity(_: &mut Thd, _: &SetVar, _: VarType) -> Updated {
    error_log::set_verbosity(GLOBAL.log_error_verbosity.get());
    Ok(())
}

fn check_binlog_cache_size(thd: &mut Thd, _: &SetVar, _: VarType) -> Updated {
    let (size, most) = (GLOBAL.binlog_cache_size.get(), GLOBAL.max_binlog_cache_size.get());
    if size > most {
        let args = [size.into(), most.into()];
        thd.push_warning(Severity::Warning, ER_BINLOG_CACHE_SIZE_GREATER_THAN_MAX, &args);
        GLOBAL.binlog_cache_size.set(most);
    }
    Ok(())
}

fn check_binlog_stmt_cache_size(thd: &mut Thd, _: &SetVar, _: VarType) -> Updated {
    let (size, most) = (
        GLOBAL.binlog_stmt_cache_size.get(),
        GLOBAL.max_binlog_stmt_cache_size.get(),
    );
    if size > most {
        let args = [size.into(), most.into()];
        thd.push_warning(Severity::Warning, ER_BINLOG_STMT_CACHE_SIZE_GREATER_THAN_MAX, &args);
        GLOBAL.binlog_stmt_cache_size.set(most);
    }
    Ok(())
}

/// The text of a variable for those who need `str`: names of files and services.
pub fn text_of(value: crate::sys_str::SysStr) -> String {
    String::from_utf8_lossy(value.as_deref().unwrap_or(b"")).into_owned()
}

/// `opt_admin_ssl_configured`: an option for the TLS of administrators was given.
pub static ADMIN_TLS_CONFIGURED: AtomicBool = AtomicBool::new(false);

fn admin_tls_configured(_: &mut Thd, _: &SetVar, _: VarType) -> Updated {
    ADMIN_TLS_CONFIGURED.store(true, Relaxed);
    Ok(())
}

/// These keep a copy that nothing here has, or a value that is computed when it is asked for.
fn nothing_to_do(_: &mut Thd, _: &SetVar, _: VarType) -> Updated {
    Ok(())
}

/// `fix_net_read_timeout`, `fix_net_write_timeout`, `fix_net_retry_count`: the connection reads the values before each command.
fn fix_net_option(thd: &mut Thd, _: &SetVar, kind: VarType) -> Result<(), Reported> {
    if matches!(kind, VarType::Default | VarType::Session) && !thd.is_classic_protocol {
        return Err(thd.my_error(ER_PLUGGABLE_PROTOCOL_COMMAND_NOT_SUPPORTED, &[]));
    }
    Ok(())
}

fn builtin_update(name: &str) -> Option<UpdateFn> {
    Some(match name {
        "admin_tls_configured" => admin_tls_configured,
        "fix_sql_mode" => fix_sql_mode,
        "fix_autocommit" => fix_autocommit,
        "fix_net_read_timeout" | "fix_net_write_timeout" | "fix_net_retry_count" => fix_net_option,
        "fix_max_join_size" => fix_max_join_size,
        "fix_sql_log_bin_after_update" => fix_sql_log_bin_after_update,
        "update_cached_long_query_time" => update_cached_long_query_time,
        "update_deprecated" => update_deprecated,
        "performance_schema_show_processlist_update" => performance_schema_show_processlist_update,
        "fix_read_only" => fix_read_only,
        "fix_super_read_only" => fix_super_read_only,
        "fix_log_error_services" => fix_log_error_services,
        "fix_log_error_suppression_list" => fix_log_error_suppression_list,
        "update_log_error_verbosity" => update_log_error_verbosity,
        "fix_thd_charset" | "fix_table_cache_size" | "fix_table_cache_triggers" | "fix_thd_mem_root" => nothing_to_do,
        "fix_binlog_cache_size" => check_binlog_cache_size,
        "fix_binlog_stmt_cache_size" => check_binlog_stmt_cache_size,
        "fix_authentication_policy" | "caching_sha2_digest_update_update" => nothing_to_do,
        "caching_sha2_enforce_format_update" | "caching_sha2_storage_format_update" => nothing_to_do,
        "innodb_extend_and_initialize_update" => nothing_to_do,
        "fix_trans_mem_root" | "partial_revokes_update" | "fix_server_id" => nothing_to_do,
        _ => return None,
    })
}

/// `Sys_var_session_special`: `true` when the variable is one of them, and is set.
pub(crate) fn special_update(thd: &mut Thd, set: &SetVar) -> Result<bool, Reported> {
    let n = set.save.as_u64();
    let default = set.value == SetValue::Default;
    match set.var.name {
        "timestamp" => {
            let v = set.save.as_f64();
            let micros = ((v.fract() * 1e6).round_ties_even() as u64).min(999_999);
            thd.user_time = if default {
                0
            } else {
                v.trunc() as u64 * 1_000_000 + micros
            };
            if thd.user_time != 0 {
                thd.start_time = thd.user_time;
            }
            return Ok(true);
        }
        "last_insert_id" | "identity" | "insert_id" | "rand_seed1" | "rand_seed2" if default => {
            return Err(thd.my_error(ER_NO_DEFAULT, &[set.var.name.into()]));
        }
        "last_insert_id" | "identity" => thd.first_successful_insert_id_in_prev_stmt = n,
        "insert_id" => thd.forced_insert_id = n,
        "rand_seed1" => thd.rand_seeds[0] = n as u32,
        "rand_seed2" => thd.rand_seeds[1] = n as u32,
        _ => return Ok(false),
    }
    Ok(true)
}

pub(crate) fn read_special(var: &'static SysVar, thd: &mut Thd, global: bool) -> Value {
    if let Some(read) = hook(|h| h.read.get(var.name).copied()) {
        return read(thd, global);
    }
    let name = |s: &[u8]| {
        if s.is_empty() {
            Value::Null
        } else {
            Value::Str(s.into())
        }
    };
    match var.name {
        "timestamp" => Value::Double((thd.start_time / 1_000_000) as f64 + (thd.start_time % 1_000_000) as f64 / 1e6),
        "last_insert_id" | "identity" => Value::Uint(thd.first_successful_insert_id_in_prev_stmt),
        "insert_id" => Value::Uint(thd.forced_insert_id),
        "rand_seed1" | "rand_seed2" => Value::Uint(0),
        "error_count" => Value::Uint(thd.da().error_count()),
        "warning_count" => Value::Uint(thd.da().warn_count()),
        "statement_id" => Value::Uint(thd.query_id),
        "proxy_user" => name(&thd.security_ctx.proxy_user),
        "external_user" => name(&thd.security_ctx.external_user),
        "core_file" => Value::Bool(CORE_FILE.get()),
        "system_time_zone" => {
            let now = std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs() as i64);
            let mut name = mysys::my_systime::zone_name(now);
            name.truncate(29);
            Value::Str(Str::Shared(name.into()))
        }
        // gtid_executed, gtid_owned: no transaction has a GTID as long as there is no binary log.
        _ => Value::Str(Str::Static("")),
    }
}

/// `ha_resolve_by_name`: the name as the engine spells it.
pub fn resolve_engine(name: &[u8]) -> Option<&'static str> {
    const ENGINES: [&str; 9] = [
        "InnoDB",
        "MyISAM",
        "MEMORY",
        "MRG_MYISAM",
        "CSV",
        "ARCHIVE",
        "BLACKHOLE",
        "PERFORMANCE_SCHEMA",
        "TempTable",
    ];
    // sys_table_aliases
    const ALIASES: [(&str, &str); 4] = [
        ("INNOBASE", "InnoDB"),
        ("NDB", "NDBCLUSTER"),
        ("HEAP", "MEMORY"),
        ("MERGE", "MRG_MYISAM"),
    ];
    let is = |n: &str| n.as_bytes().eq_ignore_ascii_case(name);
    if is("DEFAULT") {
        return ENGINES.first().copied();
    }
    let alias = ALIASES.iter().find(|a| is(a.0)).map(|a| a.1);
    ENGINES.into_iter().find(|&e| is(e) || alias == Some(e))
}

/// `my_tz_find`: the name of the time zone as MySQL shows it.
pub(crate) fn my_tz_find(name: &[u8]) -> Option<Str> {
    mysys::tztime::my_tz_find(name).map(|tz| (&tz.get_name()[..]).into())
}
