// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/auth/sql_authorization.cc (mysql_grant_role, mysql_revoke_role, mysql_alter_or_clear_default_roles), sql/auth/roles.cc.

//! GRANT and REVOKE of roles, default roles, SET ROLE.

use super::sql_user_table::*;
use super::*;
use parser::{RevokeOptions, RoleEnum};

/// `modify_role_edges_in_table`
fn modify_role_edge(
    thd: &mut Thd,
    tables: &mut GrantTables,
    role: &AuthId,
    user: &AuthId,
    grant: Option<bool>,
) -> Result<(), Reported> {
    let key = [(0, &role.host[..]), (1, &role.user), (2, &user.host), (3, &user.user)];
    modify_row(thd, tables.get(AclTable::RoleEdges), &key, |thd, row, exists| {
        let Some(with_admin) = grant else {
            return Ok(if exists { RowChange::Delete } else { RowChange::Nothing });
        };
        // What is there keeps its admin option.
        if exists && !with_admin {
            return Ok(RowChange::Nothing);
        }
        put_field(thd, row, 4, if with_admin { b"Y" } else { b"N" });
        Ok(if exists { RowChange::Update } else { RowChange::Write })
    })
}

/// `modify_default_roles_in_table`
fn modify_default_role(
    thd: &mut Thd,
    tables: &mut GrantTables,
    user: &AuthId,
    role: &AuthId,
    delete: bool,
) -> Result<(), Reported> {
    let key = [(0, &user.host[..]), (1, &user.user), (2, &role.host), (3, &role.user)];
    modify_row(thd, tables.get(AclTable::DefaultRoles), &key, |_, _, exists| {
        Ok(match (exists, delete) {
            (true, true) => RowChange::Delete,
            (false, false) => RowChange::Write,
            _ => RowChange::Nothing,
        })
    })
}

/// `has_grant_role_privilege`: may give these roles away. It reads the accounts: asked before `with_grant_tables`, which holds them for writing.
pub fn has_grant_role_privilege(thd: &Thd, roles: &[AuthId]) -> bool {
    let ctx = &thd.security_ctx;
    let own = ctx.priv_id();
    ctx.check_access(SUPER_ACL)
        || ctx.has_global_grant("ROLE_ADMIN")
        || roles.iter().all(|role| {
            ctx.has_with_admin_acl(role)
                || acl_read().is_some_and(|acl| acl.roles.of(&own).any(|(r, with_admin)| r == role && with_admin))
        })
}

fn check_grant_role_privilege(thd: &mut Thd, may: bool) -> Result<(), Reported> {
    if may {
        return Ok(());
    }
    Err(thd.my_error(
        ER_SPECIFIC_ACCESS_DENIED_ERROR,
        &["WITH ADMIN, ROLE_ADMIN, SUPER".into()],
    ))
}

fn unknown(thd: &mut Thd, id: &AuthId) -> Reported {
    thd.my_error(ER_UNKNOWN_AUTHID, &[(&id.user).into(), (&id.host).into()])
}

/// `mysql_grant_role`
pub fn grant_roles(thd: &mut Thd, roles: &[AuthId], users: &[AuthId], with_admin: bool) -> Result<(), Reported> {
    let may = has_grant_role_privilege(thd, roles);
    check_grant_role_privilege(thd, may)?;
    with_grant_tables(thd, |thd, tables, acl| {
        check_system_user_privilege(thd, acl, users)?;
        for user in users {
            if user.user.is_empty() {
                return Err(thd.my_error(ER_CANNOT_GRANT_ROLES_TO_ANONYMOUS_USER, &[]));
            }
            if acl.find_user(user).is_none() {
                return Err(unknown(thd, user));
            }
            for role in roles {
                if role.user.is_empty() {
                    let names = [role.auth_str(), user.auth_str()];
                    let args = [(&names[0]).into(), (&names[1]).into()];
                    return Err(thd.my_error(ER_FAILED_ROLE_GRANT, &args));
                }
                if acl.find_user(role).is_none() {
                    return Err(unknown(thd, role));
                }
                can_operate_with(thd, acl, role, "SYSTEM_USER", false)?;
                if user == role || acl.is_granted_role_recursive(role, user) {
                    let names = [user.auth_str(), role.auth_str()];
                    let args = [(&names[0]).into(), (&names[1]).into()];
                    return Err(thd.my_error(ER_ROLE_GRANTED_TO_ITSELF, &args));
                }
                let had = acl.roles.of(user).any(|(r, admin)| r == role && admin);
                acl.grant_role(role, user, with_admin || had);
                modify_role_edge(thd, tables, role, user, Some(with_admin))?;
            }
        }
        Ok(())
    })
}

/// `mysql_revoke_role`
pub fn revoke_roles(thd: &mut Thd, roles: &[AuthId], users: &[AuthId], options: RevokeOptions) -> Result<(), Reported> {
    let may = has_grant_role_privilege(thd, roles);
    check_grant_role_privilege(thd, may)?;
    with_grant_tables(thd, |thd, tables, acl| {
        check_system_user_privilege(thd, acl, users)?;
        let mandatory = acl.mandatory_roles();
        for role in roles.iter().filter(|role| mandatory.contains(role)) {
            let name = role.auth_str();
            let args = [(&name).into()];
            if !options.if_exists {
                return Err(thd.my_error(ER_MANDATORY_ROLE, &args));
            }
            thd.push_warning(Severity::Warning, ER_MANDATORY_ROLE, &args);
        }
        for user in users {
            if acl.find_user(user).is_none() {
                missing_grant(thd, options, false, user, None, ER_UNKNOWN_AUTHID)?;
                continue;
            }
            for role in roles {
                if acl.find_user(role).is_none() {
                    if !options.if_exists {
                        return Err(unknown(thd, role));
                    }
                    let args = [(&role.user).into(), (&role.host).into()];
                    thd.push_warning(Severity::Warning, ER_UNKNOWN_AUTHID, &args);
                    continue;
                }
                can_operate_with(thd, acl, role, "SYSTEM_USER", false)?;
                acl.revoke_role(role, user);
                modify_role_edge(thd, tables, role, user, None)?;
                if let Some(default) = acl.roles.default.get_mut(user) {
                    default.retain(|r| r != role);
                }
                modify_default_role(thd, tables, user, role, true)?;
            }
        }
        Ok(())
    })
}

/// `alter_user_set_default_roles`, or with no roles `clear_default_roles`
fn set_default_roles(
    thd: &mut Thd,
    tables: &mut GrantTables,
    acl: &mut AclCaches,
    user: &AuthId,
    roles: Vec<AuthId>,
) -> Result<(), Reported> {
    let old = acl.roles.default_roles(user);
    for role in old.iter().filter(|role| !roles.contains(role)) {
        modify_default_role(thd, tables, user, role, true)?;
    }
    for role in roles.iter().filter(|role| !old.contains(role)) {
        modify_default_role(thd, tables, user, role, false)?;
    }
    acl.roles.default.insert(user.clone(), roles);
    Ok(())
}

/// CREATE USER ... DEFAULT ROLE: the roles are granted with it.
pub fn default_roles_of_new_user(
    thd: &mut Thd,
    tables: &mut GrantTables,
    acl: &mut AclCaches,
    user: &AuthId,
    roles: &[AuthId],
    may_grant: bool,
) -> Result<(), Reported> {
    if user.user.is_empty() {
        return Err(thd.my_error(ER_CANNOT_GRANT_ROLES_TO_ANONYMOUS_USER, &[]));
    }
    if let Some(role) = roles.iter().find(|role| role.user.is_empty()) {
        let names = [role.auth_str(), user.auth_str()];
        let args = [(&names[0]).into(), (&names[1]).into()];
        return Err(thd.my_error(ER_FAILED_ROLE_GRANT, &args));
    }
    check_grant_role_privilege(thd, may_grant)?;
    for role in roles {
        can_operate_with(thd, acl, role, "SYSTEM_USER", false)?;
        if acl.is_granted_role(user, role) {
            continue;
        }
        if acl.find_user(role).is_none() {
            return Err(thd.my_error(ER_USER_DOES_NOT_EXIST, &[(&role.auth_str()).into()]));
        }
        acl.grant_role(role, user, false);
        modify_role_edge(thd, tables, role, user, Some(false))?;
    }
    set_default_roles(thd, tables, acl, user, roles.to_vec())
}

/// `mysql_alter_or_clear_default_roles`
pub fn alter_default_role(
    thd: &mut Thd,
    if_exists: bool,
    users: &[LexUser],
    roles: &[LexUser],
    role_type: RoleEnum,
) -> Result<MadeUp, Reported> {
    let users: Vec<_> = users.iter().map(|u| account_of(thd, u)).collect();
    let roles: Vec<_> = roles.iter().map(|r| account_of(thd, r)).collect();
    with_grant_tables(thd, |thd, tables, acl| {
        check_system_user_privilege(thd, acl, &users)?;
        for user in &users {
            if !is_priv_user(&thd.security_ctx, user) && may_change_accounts(thd, UPDATE_ACL).is_err() {
                return Err(access_denied_error(thd));
            }
            if acl.find_user(user).is_none() {
                if if_exists {
                    let mut name = Vec::new();
                    log_user(thd, &mut name, user, None);
                    thd.push_warning(Severity::Note, ER_USER_DOES_NOT_EXIST, &[(&name).into()]);
                    continue;
                }
                return Err(unknown(thd, user));
            }
            let chosen = match role_type {
                RoleEnum::Name => {
                    if let Some(role) = roles.iter().find(|role| !acl.is_granted_role(user, role)) {
                        let args = [&role.user, &role.host, &user.user, &user.host].map(|a| a.into());
                        return Err(thd.my_error(ER_ROLE_NOT_GRANTED, &args));
                    }
                    roles.clone()
                }
                RoleEnum::All => {
                    let mut all: Vec<_> = acl.roles.of(user).map(|(role, _)| role.clone()).collect();
                    all.extend(acl.mandatory_roles());
                    all.sort();
                    all.dedup();
                    all
                }
                _ => Vec::new(),
            };
            set_default_roles(thd, tables, acl, user, chosen)?;
        }
        Ok(())
    })?;
    Ok(Vec::new())
}

/// `mysql_set_active_role` and its like: SET ROLE
pub fn set_role(thd: &mut Thd, role_type: RoleEnum, roles: &[LexUser]) -> Result<(), Reported> {
    let given: Vec<_> = roles.iter().map(|r| account_of(thd, r)).collect();
    let own = thd.security_ctx.priv_id();
    let Some(acl) = acl_read() else {
        thd.my_ok(0, 0, b"");
        return Ok(());
    };
    let chosen = match role_type {
        RoleEnum::None => Vec::new(),
        RoleEnum::Name => given,
        RoleEnum::Default => acl.roles.default_roles(&own),
        RoleEnum::All => {
            let all = acl
                .roles
                .of(&own)
                .map(|(role, _)| role.clone())
                .chain(acl.mandatory_roles());
            all.filter(|role| !given.contains(role)).collect()
        }
    };
    drop(acl);
    activate_roles(thd, chosen)?;
    if std::ptr::eq(thd.main_security_ctx(), &thd.security_ctx) {
        thd.set_admin_flags();
    }
    thd.my_ok(0, 0, b"");
    Ok(())
}
