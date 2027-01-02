// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_parse.cc (the statements about accounts), sql/auth/sql_auth_cache.cc (acl_init, reload_acl_caches),
// sql/auth/sql_user_table.cc (log_and_commit_acl_ddl).

//! Accounts, privileges and roles: the statements that change them. Crate `auth` has them in memory.

pub mod precheck;
mod sql_grant;
mod sql_role;
mod sql_show_user;
mod sql_user;
mod sql_user_table;
mod user_attributes;

pub use sql_grant::{sp_grant_privileges, sp_revoke_privileges};
pub use sql_role::set_role;
pub use sql_show_user::{privilege_rows, show_create_user, show_grants, show_privileges};
pub use sql_user::{change_password, send_password_result_set};
pub(crate) use sql_user_table::is_acl_table;
pub(crate) use sql_user_table::{delete_rows_of, for_each_row, get_field, get_number, put_field, put_number};

use crate::mdl::MdlContext;
use crate::sql_rewrite::Consumer;
use crate::transaction::*;
use ::auth::*;
use error_log::{ERROR_LEVEL, Logged, log_err};
use errors::*;
use parser::{LexString, LexUser, Statement};
use session::auth_acls::*;
use session::security_ctx::AuthId;
use session::set_var::Refusal;
use session::{Reported, Severity, Sqlcom, Thd};
use sql_user_table::GrantTables;

/// Brings what `session` asks of the accounts.
pub fn init() {
    session::status_vars::register_status("Acl_cache_items_count", |_| {
        session::Value::Uint(acl_cache_items_count())
    });
    session::sys_vars_hooks::register_check("sysvar_check_authid_string", |thd, set| {
        session::sys_vars_hooks::sysvar_check_authid_string(thd, set)?;
        check_authorization_id_string(thd, set.save.as_bytes().unwrap_or_default())
    });
    // `update_mandatory_roles`: the sessions that are there have other roles from their next statement on.
    session::sys_vars_hooks::register_update("sysvar_update_mandatory_roles", |_, _, _| {
        ::auth::increase_version();
        Ok(())
    });
    session::sys_vars_hooks::register_check("check_partial_revokes", |thd, set| {
        // `is_partial_revoke_exists`
        if set.save.as_u64() == 0 && acl_read().is_some_and(|acl| acl.restrictions.values().any(|r| !r.is_empty())) {
            return Err(thd
                .my_error(ER_PARTIAL_REVOKES_EXIST, &["partial_revokes".into()])
                .into());
        }
        Ok(())
    });
}

/// `check_authorization_id_string`: a mandatory role has a name, and not the privilege SYSTEM_USER.
fn check_authorization_id_string(thd: &mut Thd, list: &[u8]) -> Result<(), Refusal> {
    if names_nobody(list) {
        return Err(Refusal::WrongValue);
    }
    for id in auth_ids_of_list(list) {
        let has = acl_read().is_some_and(|acl| acl.has_dynamic(&id, "SYSTEM_USER", true));
        if has {
            let args = [(&id.user).into(), (&id.host).into(), "SYSTEM_USER".into()];
            let code = ER_DA_AUTH_ID_WITH_SYSTEM_USER_PRIV_IN_MANDATORY_ROLES;
            return Err(thd.my_error(code, &args).into());
        }
    }
    Ok(())
}

/// `acl_init`, `grant_init`: with `no_acl` there are no accounts, until FLUSH PRIVILEGES reads them.
pub fn acl_init(no_acl: bool) -> Result<(), Logged> {
    if no_acl {
        return Ok(());
    }
    let mut thd = dd::bootstrapper::new_bootstrap_session(false);
    let loaded = reload(&mut thd);
    let text = thd
        .da()
        .error()
        .map(|e| String::from_utf8_lossy(&e.message_text).into_owned());
    error_log::set_thread_id(0);
    loaded.map_err(|_| {
        let text = text.unwrap_or_default();
        log_err!(ERROR_LEVEL, ER_AUTHCACHE_CANT_OPEN_AND_LOCK_PRIVILEGE_TABLES, &text);
        Logged
    })
}

/// `reload_acl_caches`: FLUSH PRIVILEGES
pub fn reload(thd: &mut Thd) -> Result<(), Reported> {
    let mut tables = GrantTables::open(thd, false)?;
    if !tables.check_intact(thd, false)? {
        // The accounts stay as they are in memory.
        tables.close(thd);
        return Ok(());
    }
    let loaded = tables.load(thd);
    let committed = trans_commit_stmt(thd);
    tables.close(thd);
    let committed = committed.and_then(|()| trans_commit_implicit(thd));
    MdlContext::release_transactional_locks(thd);
    let loaded = loaded?;
    committed?;
    install(loaded);
    plugins::forget_password(None);
    Ok(())
}

/// `lex->sql_command` of a statement that [`execute`] runs
pub fn sql_command(statement: &Statement) -> Option<Sqlcom> {
    use parser::GrantStatement::*;
    Some(match statement {
        Statement::CreateUser(_) => Sqlcom::CreateUser,
        Statement::AlterUser(_) => Sqlcom::AlterUser,
        Statement::DropUser { .. } => Sqlcom::DropUser,
        Statement::RenameUser(_) => Sqlcom::RenameUser,
        Statement::CreateRole { .. } => Sqlcom::CreateRole,
        Statement::DropRole { .. } => Sqlcom::DropRole,
        Statement::SetRole { .. } => Sqlcom::SetRole,
        Statement::AlterUserDefaultRole { .. } => Sqlcom::AlterUserDefaultRole,
        Statement::Grant(grant) => match **grant {
            GrantRoles { .. } => Sqlcom::GrantRole,
            RevokeRoles { .. } => Sqlcom::RevokeRole,
            Grant { .. } | GrantProxy { .. } => Sqlcom::Grant,
            Revoke { .. } | RevokeProxy { .. } => Sqlcom::Revoke,
            RevokeAll { .. } => Sqlcom::RevokeAll,
        },
        _ => return None,
    })
}

/// Runs the statement. What it answers with, if not with an OK, is a result: the passwords that it has made up.
pub fn execute(command: crate::sql_parse::Command, statement: Statement) -> Result<(), Reported> {
    let crate::sql_parse::Command { thd, protocol, .. } = command;
    let shown = crate::sql_rewrite::rewrite_query(thd, &statement, Consumer::TextLog);
    let made_up = match statement {
        Statement::CreateUser(stmt) => sql_user::create_user(thd, *stmt)?,
        Statement::AlterUser(stmt) => sql_user::alter_user(thd, *stmt)?,
        Statement::DropUser { drop_if_exists, users } => sql_user::drop_user(thd, &users, drop_if_exists, false)?,
        Statement::RenameUser(pairs) => sql_user::rename_user(thd, &pairs)?,
        Statement::CreateRole { if_not_exists, roles } => sql_user::create_role(thd, roles, if_not_exists)?,
        Statement::DropRole { ignore_errors, roles } => sql_user::drop_user(thd, &roles, ignore_errors, true)?,
        Statement::SetRole { role_type, roles } => return set_role(thd, role_type, &roles),
        Statement::AlterUserDefaultRole {
            if_exists,
            users,
            roles,
            role_type,
        } => sql_role::alter_default_role(thd, if_exists, &users, &roles, role_type)?,
        Statement::Grant(grant) => sql_grant::execute(thd, *grant)?,
        _ => unreachable!("`sql_command` knows only the ones above"),
    };
    if let Some(shown) = shown {
        // `log_and_commit_acl_ddl`: once it has succeeded, it is shown so without a password in it, too.
        thd.set_query_for_display(&shown.into());
    }
    if made_up.is_empty() {
        thd.my_ok(0, 0, b"");
        return Ok(());
    }
    sql_user::send_password_result_set(thd, protocol, &made_up)
}

/// A password that the server has made up: the account, the password.
type MadeUp = Vec<(AuthId, Vec<u8>)>;

/// `get_current_user`: the account that is named, or that of the session.
pub fn account_of(thd: &Thd, user: &LexUser) -> AuthId {
    let bytes = |s: &Option<LexString>| s.as_ref().map(|s| s.to_vec()).unwrap_or_default();
    match user.is_current_user() {
        true => thd.security_ctx.priv_id(),
        false => AuthId::new(bytes(&user.user), bytes(&user.host)),
    }
}

/// `log_user`: `'user'@'host'`, with a reason in brackets, behind those before it.
fn log_user(thd: &Thd, out: &mut Vec<u8>, id: &AuthId, reason: Option<&str>) {
    if !out.is_empty() {
        out.push(b',');
    }
    append_account(thd, out, id);
    if let Some(reason) = reason {
        out.extend(format!(" ({reason})").bytes());
    }
}

/// `append_auth_id_string`: `'user'@'host'`
pub(crate) fn append_account(thd: &Thd, out: &mut Vec<u8>, id: &AuthId) {
    append_query_string(thd, out, &id.user);
    out.push(b'@');
    append_query_string(thd, out, &id.host);
}

/// `append_query_string`: a text in quotes, as `escape_string_for_mysql` or `escape_quotes_for_mysql` makes it
pub(crate) fn append_query_string(thd: &Thd, out: &mut Vec<u8>, text: &[u8]) {
    let backslash = thd.variables.sql_mode & session::sql_mode::MODE_NO_BACKSLASH_ESCAPES == 0;
    out.push(b'\'');
    for &c in text {
        let escaped = match c {
            b'\'' if !backslash => Some(c),
            0 => Some(b'0'),
            b'\n' => Some(b'n'),
            b'\r' => Some(b'r'),
            0x1A => Some(b'Z'),
            b'\\' | b'\'' | b'"' => Some(c),
            _ => None,
        };
        match escaped {
            Some(c) if backslash => out.extend([b'\\', c]),
            Some(b'\'') => out.extend(b"\'\'"),
            _ => out.push(c),
        }
    }
    out.push(b'\'');
}

/// `check_access(privilege, "mysql")` or CREATE USER, which every statement about accounts asks for.
fn may_change_accounts(thd: &mut Thd, on_mysql: u64) -> Result<(), Reported> {
    if may_access(thd, on_mysql, CheckDb::Name(b"mysql"), true).is_some() {
        return Ok(());
    }
    check_global_access(thd, CREATE_USER_ACL)
}

/// `check_system_user_privilege`: an account with SYSTEM_USER is changed only by who has it, too.
fn check_system_user_privilege(thd: &mut Thd, acl: &AclCaches, ids: &[AuthId]) -> Result<(), Reported> {
    ids.iter()
        .try_for_each(|id| can_operate_with(thd, acl, id, "SYSTEM_USER", false))
}

/// The frame of every statement that changes the tables: they are opened, `work` changes them and what is in memory, and both stay or both
/// go (`log_and_commit_acl_ddl`).
fn with_grant_tables<T>(
    thd: &mut Thd,
    work: impl FnOnce(&mut Thd, &mut GrantTables, &mut AclCaches) -> Result<T, Reported>,
) -> Result<T, Reported> {
    let mut tables = GrantTables::open(thd, true)?;
    let mut acl = acl_write();
    let result = work(thd, &mut tables, &mut acl);
    drop(acl);
    let result = result.and_then(|done| {
        thd.check_error()?;
        trans_commit_stmt(thd)?;
        Ok(done)
    });
    if result.is_err() {
        trans_rollback_stmt(thd);
    }
    tables.close(thd);
    let result = result.and_then(|done| trans_commit_implicit(thd).map(|()| done));
    if result.is_err() {
        let _ = trans_rollback_implicit(thd);
        // The error is told already; that of reading them again would be a second one.
        thd.push_internal_handler(Box::new(crate::error_handler::Silence));
        let _ = reload(thd);
        thd.pop_internal_handler();
    }
    result
}

/// `report_missing_user_grant_message`: REVOKE IF EXISTS and IGNORE UNKNOWN USER make a warning of it.
fn missing_grant(
    thd: &mut Thd,
    options: parser::RevokeOptions,
    user_exists: bool,
    id: &AuthId,
    object: Option<&[u8]>,
    code: u32,
) -> Result<(), Reported> {
    if !user_exists && options.ignore_unknown_user {
        thd.push_warning(Severity::Warning, ER_USER_DOES_NOT_EXIST, &[(&id.user).into()]);
        return Ok(());
    }
    let mut args: Vec<errors::Arg> = vec![(&id.user).into(), (&id.host).into()];
    args.extend(object.map(errors::Arg::from));
    if user_exists && options.if_exists {
        thd.push_warning(Severity::Warning, code, &args);
        return Ok(());
    }
    Err(thd.my_error(code, &args))
}
