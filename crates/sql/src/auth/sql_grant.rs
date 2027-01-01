// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/auth/sql_authorization.cc (mysql_grant, mysql_table_grant, mysql_routine_grant, mysql_revoke_all),
// sql/auth/sql_user_table.cc (replace_db_table, replace_table_table, replace_column_table, replace_routine_table, replace_proxies_priv_table).

//! GRANT and REVOKE of privileges.

use super::sql_user_table::*;
use super::user_attributes::{AttributeChange, change_attributes};
use super::*;
use crate::mdl::MdlType;
use crate::sql_base::{OpenedTable, close_table, open_table};
use crate::table::{TableName, table_name};
use dd::{DictionaryClient, EnumRoutineType};
use parser::{AclType, GrantAs, GrantIdent, GrantPrivileges, GrantStatement, RevokeOptions, RoleEnum};
use std::collections::BTreeMap;

/// `mysql_execute_command` for `SQLCOM_GRANT` and its like
pub fn execute(thd: &mut Thd, statement: GrantStatement) -> Result<MadeUp, Reported> {
    let ids = |thd: &Thd, users: &[LexUser]| users.iter().map(|u| account_of(thd, u)).collect::<Vec<_>>();
    match statement {
        GrantStatement::GrantRoles {
            roles,
            users,
            with_admin_option,
        } => sql_role::grant_roles(thd, &ids(thd, &roles), &ids(thd, &users), with_admin_option)?,
        GrantStatement::RevokeRoles { roles, users, options } => {
            sql_role::revoke_roles(thd, &ids(thd, &roles), &ids(thd, &users), options)?;
        }
        GrantStatement::Grant { grant, grant_as } => grant_or_revoke(thd, *grant, None, grant_as.as_deref())?,
        GrantStatement::Revoke { grant, options } => grant_or_revoke(thd, *grant, Some(options), None)?,
        GrantStatement::GrantProxy {
            proxied,
            users,
            with_grant_option,
        } => proxy_grant(
            thd,
            &account_of(thd, &proxied),
            &ids(thd, &users),
            with_grant_option,
            None,
        )?,
        GrantStatement::RevokeProxy {
            proxied,
            users,
            options,
        } => proxy_grant(thd, &account_of(thd, &proxied), &ids(thd, &users), false, Some(options))?,
        GrantStatement::RevokeAll { users, options } => revoke_all(thd, &ids(thd, &users), options)?,
    }
    Ok(Vec::new())
}

fn grant_or_revoke(
    thd: &mut Thd,
    grant: GrantPrivileges,
    revoke: Option<RevokeOptions>,
    grant_as: Option<&GrantAs>,
) -> Result<(), Reported> {
    let GrantPrivileges {
        privileges: mut p,
        acl_type,
        ident,
        users,
    } = grant;
    let users: Vec<_> = users.iter().map(|u| account_of(thd, u)).collect();
    let current_db = |thd: &mut Thd| {
        let db = thd.db().map(|db| db.to_vec());
        db.ok_or_else(|| thd.my_error(ER_NO_DB_ERROR, &[]))
    };
    let (db, table) = match &ident {
        GrantIdent::Global => (None, None),
        GrantIdent::Db(db) => (Some(lower_case_table_name(db).into_owned()), None),
        GrantIdent::CurrentDb => (Some(current_db(thd)?), None),
        GrantIdent::Table(table) => {
            let name = table_name(thd, table)?;
            (Some(name.db.clone().into_bytes()), Some(name))
        }
    };
    let mut rights = u64::from(p.grant);
    if p.all_privileges {
        let all = match (&db, &table) {
            (_, Some(_)) if acl_type != AclType::Table => PROC_ACLS,
            (_, Some(_)) => TABLE_ACLS,
            (Some(_), None) => DB_ACLS,
            (None, None) => GLOBAL_ACLS,
        };
        rights |= all & !GRANT_ACL;
    }
    if grant_as.is_some() && db.is_some() {
        return Err(thd.my_error(ER_UNSUPPORTED_USE_OF_GRANT_AS, &[]));
    }
    let of_columns = u64::from(p.grant_tot_col);
    let wanted = rights | of_columns | GRANT_ACL;
    let mut found = 0;
    if rights > 0 || p.dynamic_privileges.is_empty() {
        let on = db.as_deref().map_or(CheckDb::None, CheckDb::Name);
        found = check_access(thd, wanted, on, table.is_none())?;
    }
    if let Some(table) = table {
        let illegal = [(&table.table_name).into()];
        if !p.dynamic_privileges.is_empty() {
            if !revoke.is_some_and(|o| o.if_exists) {
                return Err(thd.my_error(ER_ILLEGAL_PRIVILEGE_LEVEL, &illegal));
            }
            thd.push_warning(Severity::Warning, ER_ILLEGAL_PRIVILEGE_LEVEL, &illegal);
        }
        let kind = match acl_type {
            AclType::Table => {
                let checked = check_table_access(thd, wanted, table.db.as_bytes(), table.table_name.as_bytes(), false)?;
                let columns: Vec<_> = p
                    .columns
                    .drain(..)
                    .map(|(name, acl)| (name.to_vec(), u64::from(acl)))
                    .collect();
                return table_grant(
                    thd,
                    &table,
                    &users,
                    columns,
                    rights,
                    found | checked.privilege,
                    revoke,
                    p.all_privileges,
                );
            }
            AclType::Function => RoutineType::Function,
            AclType::Procedure => RoutineType::Procedure,
            AclType::Library => RoutineType::Library,
        };
        check_routine_access(
            thd,
            rights | GRANT_ACL,
            table.db.as_bytes(),
            table.table_name.as_bytes(),
            kind,
        )?;
        return routine_grant(thd, &table, kind, &users, rights, revoke, p.all_privileges);
    }
    if !p.columns.is_empty() || acl_type != AclType::Table {
        return Err(thd.my_error(ER_ILLEGAL_GRANT_FOR_TABLE, &[]));
    }
    if db.is_some() && !p.dynamic_privileges.is_empty() {
        let names = p
            .dynamic_privileges
            .iter()
            .map(|n| n.to_vec())
            .collect::<Vec<_>>()
            .join(&b","[..]);
        if !revoke.is_some_and(|o| o.if_exists) {
            return Err(thd.my_error(ER_ILLEGAL_PRIVILEGE_LEVEL, &[(&names).into()]));
        }
        thd.push_warning(Severity::Warning, ER_ILLEGAL_PRIVILEGE_LEVEL, &[(&names).into()]);
        p.dynamic_privileges.clear();
    }
    let dynamic = p
        .dynamic_privileges
        .iter()
        .map(|n| String::from_utf8_lossy(n).into_owned())
        .collect();
    let on = Target {
        rights,
        dynamic,
        all_privileges: p.all_privileges,
        grant_privilege: p.grant_privilege,
    };
    match db {
        Some(db) => db_grant(thd, &db, &users, on, revoke),
        None => global_grant(thd, &users, on, revoke, grant_as),
    }
}

/// What a GRANT without a table gives.
struct Target {
    rights: u64,
    dynamic: Vec<String>,
    all_privileges: bool,
    /// `GRANT OPTION` stands in the list.
    grant_privilege: bool,
}

/// The account of a GRANT must be there; of a REVOKE, too, or the options say otherwise. `false`: go on with the next one.
fn is_there(thd: &mut Thd, acl: &AclCaches, id: &AuthId, revoke: Option<RevokeOptions>) -> Result<bool, Reported> {
    if acl.find_user(id).is_some() {
        return Ok(true);
    }
    let Some(options) = revoke else {
        return Err(thd.my_error(ER_CANT_CREATE_USER_WITH_GRANT, &[]));
    };
    missing_grant(thd, options, false, id, None, ER_NONEXISTING_GRANT)?;
    Ok(false)
}

/// `Restrictions` of an account stand in its attributes.
fn put_restrictions(
    thd: &mut Thd,
    (tables, acl): (&mut GrantTables, &AclCaches),
    id: &AuthId,
    new: &session::security_ctx::Restrictions,
) -> Result<(), Reported> {
    let old = acl.restrictions.get(id);
    if old.map_or(new.is_empty(), |old| old == new) {
        return Ok(());
    }
    let key = [(0, &id.host[..]), (1, &id.user)];
    modify_row(thd, tables.get(AclTable::User), &key, |thd, row, exists| {
        if !exists {
            return Ok(RowChange::Nothing);
        }
        let change = AttributeChange {
            restrictions: Some(new),
            ..AttributeChange::default()
        };
        change_attributes(thd, row, &change)?;
        Ok(RowChange::Update)
    })
}

/// `replace_user_table` for privileges
fn replace_global_access(
    thd: &mut Thd,
    tables: &mut GrantTables,
    id: &AuthId,
    rights: u64,
    revoke: bool,
) -> Result<(), Reported> {
    modify_row(
        thd,
        tables.get(AclTable::User),
        &[(0, &id.host), (1, &id.user)],
        |thd, row, exists| {
            if !exists {
                return Ok(RowChange::Nothing);
            }
            put_global_access(thd, row, rights, revoke);
            Ok(RowChange::Update)
        },
    )
}

/// `modify_dynamic_privileges_in_table`
fn modify_dynamic(
    thd: &mut Thd,
    tables: &mut GrantTables,
    id: &AuthId,
    privilege: &str,
    grant: Option<bool>,
) -> Result<(), Reported> {
    let key = [(0, &id.user[..]), (1, &id.host), (2, privilege.as_bytes())];
    modify_row(thd, tables.get(AclTable::GlobalGrants), &key, |thd, row, exists| {
        let Some(with_grant) = grant else {
            return Ok(if exists { RowChange::Delete } else { RowChange::Nothing });
        };
        put_field(thd, row, 3, if with_grant { b"Y" } else { b"N" });
        Ok(if exists { RowChange::Update } else { RowChange::Write })
    })
}

/// `Grant_validator::validate_dynamic_privileges`, and `validate_and_process_grant_as`, whose context the statement goes on with
fn validate_grant(
    thd: &mut Thd,
    acl: &AclCaches,
    users: &[AuthId],
    on: &Target,
    dynamic: &[String],
    is_revoke: bool,
    updates_mysql: bool,
    grant_as: Option<&GrantAs>,
) -> Result<Option<session::security_ctx::SecurityContext>, Reported> {
    for privilege in dynamic {
        if !on.all_privileges && !is_revoke && is_dynamic_privilege_deprecated(privilege) {
            thd.push_warning(
                Severity::Warning,
                ER_WARN_DEPRECATED_DYNAMIC_PRIV_IN_GRANT,
                &[privilege.into()],
            );
        }
        let own = thd.security_ctx.priv_id();
        let map = thd.security_ctx.acl_map.clone();
        let with_grant = match map {
            Some(map) => map.dynamic_privileges.get(privilege).copied(),
            None => acl.dynamic.get(&own).and_then(|all| all.get(privilege).copied()),
        };
        let may = thd.security_ctx.skip_grants || with_grant == Some(true);
        if !may && !updates_mysql {
            return Err(thd.my_error(ER_SPECIFIC_ACCESS_DENIED_ERROR, &["GRANT OPTION".into()]));
        }
        if !is_revoke && privilege == "SYSTEM_USER" {
            let mandatory = acl.mandatory_roles();
            if let Some(role) = users.iter().find(|id| mandatory.contains(id)) {
                let args = [(&role.user).into(), (&role.host).into(), privilege.into()];
                return Err(thd.my_error(ER_CANNOT_GRANT_SYSTEM_PRIV_TO_MANDATORY_ROLE, &args));
            }
        }
    }
    let Some(grant_as) = grant_as else { return Ok(None) };
    let id = account_of(thd, &grant_as.user);
    let refused = |thd: &mut Thd| thd.my_error(ER_UKNOWN_AUTH_ID_OR_ACCESS_DENIED_FOR_GRANT_AS, &[]);
    let Some(user) = acl.find_user(&id) else {
        return Err(refused(thd));
    };
    let mut ctx = session::security_ctx::SecurityContext {
        priv_user: id.user.clone(),
        priv_host: user.host.name().to_vec(),
        ..session::security_ctx::SecurityContext::nobody()
    };
    acl.enter_account(&mut ctx, user);
    let given: Vec<_> = grant_as.role_list.iter().map(|r| account_of(thd, r)).collect();
    let all = || {
        acl.roles
            .of(&id)
            .map(|(role, _)| role.clone())
            .chain(acl.mandatory_roles())
    };
    ctx.active_roles = match grant_as.role_type {
        RoleEnum::None => Vec::new(),
        RoleEnum::Default => acl.roles.default_roles(&id),
        RoleEnum::All => all().filter(|role| !given.contains(role)).collect(),
        RoleEnum::Name => given,
    };
    if ctx.active_roles.iter().any(|role| !acl.is_granted_role(&id, role)) {
        return Err(refused(thd));
    }
    checkout_access_maps(acl, &mut ctx);
    if has_more_db_restrictions(&ctx, &thd.security_ctx, on.rights) {
        return Err(refused(thd));
    }
    Ok(Some(ctx))
}

/// `mysql_grant` on `*.*`
fn global_grant(
    thd: &mut Thd,
    users: &[AuthId],
    on: Target,
    revoke: Option<RevokeOptions>,
    grant_as: Option<&GrantAs>,
) -> Result<(), Reported> {
    let with_grant = on.rights & GRANT_ACL != 0;
    // GRANT x ON *.* ... WITH GRANT OPTION with dynamic privileges only: the option is theirs.
    let only_dynamic = with_grant && on.rights & !GRANT_ACL == 0 && !on.dynamic.is_empty();
    let rights = if only_dynamic { 0 } else { on.rights };
    // Asked before the accounts are held for writing: it reads them.
    let updates_mysql = may_access(thd, UPDATE_ACL, CheckDb::Name(b"mysql"), true).is_some();
    with_grant_tables(thd, |thd, tables, acl| {
        check_system_user_privilege(thd, acl, users)?;
        let dynamic = match on.all_privileges {
            true => DYNAMIC_PRIVILEGES.read().iter().cloned().collect(),
            false => on.dynamic.clone(),
        };
        let context = validate_grant(
            thd,
            acl,
            users,
            &on,
            &dynamic,
            revoke.is_some(),
            updates_mysql,
            grant_as,
        )?;
        let own = context.map(|ctx| std::mem::replace(&mut thd.security_ctx, ctx));
        let result = users.iter().try_for_each(|id| {
            if !is_there(thd, acl, id, revoke)? {
                return Ok(());
            }
            let op = if revoke.is_some() {
                RestrictionsOp::GlobalRevoke
            } else {
                RestrictionsOp::GlobalGrant
            };
            if let Some(new) = aggregate_restrictions(thd, acl, id, op, rights)? {
                put_restrictions(thd, (tables, acl), id, &new.restrictions)?;
            }
            if rights != 0 {
                replace_global_access(thd, tables, id, rights, revoke.is_some())?;
            }
            let has: BTreeMap<_, _> = acl.dynamic_of(id).map(|(p, g)| (p.clone(), g)).collect();
            for privilege in &dynamic {
                let is_known = DYNAMIC_PRIVILEGES.read().contains(privilege);
                if revoke.is_some() {
                    if !is_known {
                        thd.push_warning(
                            Severity::Warning,
                            ER_WARN_DA_PRIVILEGE_NOT_REGISTERED,
                            &[privilege.into()],
                        );
                    } else if has.contains_key(privilege) {
                        modify_dynamic(thd, tables, id, privilege, None)?;
                    }
                } else if !is_known {
                    return Err(thd.my_error(ER_SYNTAX_ERROR, &[]));
                } else if has.get(privilege).is_none_or(|had| with_grant && !had) {
                    modify_dynamic(thd, tables, id, privilege, Some(with_grant))?;
                }
            }
            if on.grant_privilege {
                for (privilege, _) in has.iter().filter(|(_, had)| **had == revoke.is_some()) {
                    modify_dynamic(thd, tables, id, privilege, Some(revoke.is_none()))?;
                }
            }
            tables.refresh(thd, acl, std::slice::from_ref(id))
        });
        if let Some(own) = own {
            thd.security_ctx = own;
        }
        result
    })
}

/// `mysql_grant` on `db.*`, `replace_db_table`
fn db_grant(
    thd: &mut Thd,
    db: &[u8],
    users: &[AuthId],
    on: Target,
    revoke: Option<RevokeOptions>,
) -> Result<(), Reported> {
    with_grant_tables(thd, |thd, tables, acl| {
        check_system_user_privilege(thd, acl, users)?;
        for id in users {
            if !is_there(thd, acl, id, revoke)? {
                continue;
            }
            let op = if revoke.is_some() {
                RestrictionsOp::DbRevoke(db)
            } else {
                RestrictionsOp::DbGrant(db)
            };
            let mut rights = on.rights;
            if let Some(new) = aggregate_restrictions(thd, acl, id, op, on.rights)? {
                put_restrictions(thd, (tables, acl), id, &new.restrictions)?;
                let Some(left) = new.db_rights else {
                    tables.refresh(thd, acl, std::slice::from_ref(id))?;
                    continue;
                };
                rights = left;
            }
            if rights & !DB_ACLS != 0 {
                return Err(thd.my_error(ER_WRONG_USAGE, &["DB GRANT".into(), "GLOBAL PRIVILEGES".into()]));
            }
            replace_db_table(thd, tables, id, db, rights, revoke, on.all_privileges)?;
            tables.refresh(thd, acl, std::slice::from_ref(id))?;
        }
        Ok(())
    })
}

fn replace_db_table(
    thd: &mut Thd,
    tables: &mut GrantTables,
    id: &AuthId,
    db: &[u8],
    rights: u64,
    revoke: Option<RevokeOptions>,
    all_privileges: bool,
) -> Result<(), Reported> {
    let key = [(0, &id.host[..]), (2, &id.user), (1, db)];
    modify_row(thd, tables.get(AclTable::Db), &key, |thd, row, exists| {
        let old = if exists { get_db_access(thd, row)? } else { 0 };
        let mut store = get_rights_for_db(rights);
        let missing = store & !old;
        if let Some(options) = revoke {
            if if all_privileges { !exists } else { missing != 0 } {
                missing_grant(thd, options, true, id, None, ER_NONEXISTING_GRANT)?;
                store &= old;
                if store == 0 {
                    return Ok(RowChange::Nothing);
                }
            }
        } else if missing == 0 && store != 0 {
            return Ok(RowChange::Nothing);
        }
        put_db_access(thd, row, store, revoke.is_some());
        let left = get_db_access(thd, row)?;
        Ok(match (exists, left != 0) {
            (true, true) => RowChange::Update,
            (true, false) => RowChange::Delete,
            (false, true) => RowChange::Write,
            (false, false) => RowChange::Nothing,
        })
    })
}

/// `mysql_table_grant`
fn table_grant(
    thd: &mut Thd,
    table: &TableName,
    users: &[AuthId],
    columns: Vec<(Vec<u8>, u64)>,
    rights: u64,
    own_rights: u64,
    revoke: Option<RevokeOptions>,
    all_privileges: bool,
) -> Result<(), Reported> {
    if rights & !TABLE_ACLS != 0 {
        return Err(thd.my_error(ER_ILLEGAL_GRANT_FOR_TABLE, &[]));
    }
    if revoke.is_none() {
        if !columns.is_empty() {
            check_columns(thd, table, &columns, own_rights)?;
        } else if rights & CREATE_ACL == 0
            && DictionaryClient::acquire_table(thd, &table.db, &table.table_name)?.is_none()
        {
            let is_view = DictionaryClient::acquire_view(thd, &table.db, &table.table_name)?.is_some();
            if !is_view && crate::system_tables::find(&table.db, &table.table_name).is_none() {
                return Err(thd.my_error(ER_NO_SUCH_TABLE, &[(&table.db).into(), (&table.table_name).into()]));
            }
        }
        let missing = rights & !own_rights;
        if missing != 0 && !thd.security_ctx.skip_grants {
            return Err(table_access_denied(thd, missing, table.table_name.as_bytes()));
        }
    }
    with_grant_tables(thd, |thd, tables, acl| {
        check_system_user_privilege(thd, acl, users)?;
        for id in users {
            if acl.find_user(id).is_none() {
                match revoke {
                    None => return Err(thd.my_error(ER_CANT_CREATE_USER_WITH_GRANT, &[])),
                    Some(options) => {
                        let name = table.table_name.as_bytes();
                        missing_grant(thd, options, false, id, Some(name), ER_NONEXISTING_TABLE_GRANT)?;
                        continue;
                    }
                }
            }
            replace_table_grant(thd, tables, acl, id, table, &columns, rights, revoke, all_privileges)?;
            tables.refresh(thd, acl, std::slice::from_ref(id))?;
        }
        Ok(())
    })
}

/// The columns are those of the table, and who grants has the privileges on them.
fn check_columns(thd: &mut Thd, name: &TableName, columns: &[(Vec<u8>, u64)], own_rights: u64) -> Result<(), Reported> {
    let names: Vec<Vec<u8>> = match open_table(thd, name, MdlType::SharedRead)? {
        OpenedTable::Table(table) => {
            let names = table
                .share
                .fields
                .iter()
                .map(|f| f.field_name.clone().into_bytes())
                .collect();
            close_table(thd, table);
            names
        }
        OpenedTable::View(view) => view.columns.iter().map(|c| c.name.clone().into_bytes()).collect(),
    };
    let cs = strings::my_charset_utf8mb3_general_ci;
    let grant = GrantInfo { privilege: own_rights };
    for (column, rights) in columns {
        if names.iter().all(|n| cs.strcasecmp(n, column) != 0) {
            return Err(thd.my_error(ER_BAD_FIELD_ERROR, &[column.into(), (&name.table_name).into()]));
        }
        let at = (name.db.as_bytes(), name.table_name.as_bytes(), &column[..]);
        check_grant_column(thd, *rights, grant, at)?;
    }
    Ok(())
}

/// `compatibility_mode`: a source of an older version has let rights be revoked that were not there.
fn is_before_8_3(thd: &Thd) -> bool {
    thd.variables.original_server_version < 80300
}

/// `replace_table_table` and `replace_column_table`
fn replace_table_grant(
    thd: &mut Thd,
    tables: &mut GrantTables,
    acl: &AclCaches,
    id: &AuthId,
    table: &TableName,
    columns: &[(Vec<u8>, u64)],
    rights: u64,
    revoke: Option<RevokeOptions>,
    all_privileges: bool,
) -> Result<(), Reported> {
    let (db, name) = (table.db.as_bytes(), table.table_name.as_bytes());
    let key = (id.user.clone(), db.to_vec(), name.to_vec());
    let old = acl
        .tables
        .get(&key)
        .and_then(|all| all.iter().find(|g| g.host.is(&id.host)));
    let nonexisting = |thd: &mut Thd| {
        missing_grant(
            thd,
            revoke.unwrap_or_default(),
            true,
            id,
            Some(name),
            ER_NONEXISTING_TABLE_GRANT,
        )
    };
    let is_revoke = revoke.is_some();
    if is_revoke && old.is_none() {
        return nonexisting(thd);
    }
    // What each column has afterwards.
    let (mut after, before) = (
        old.map(|o| o.columns.clone()).unwrap_or_default(),
        old.map(|o| o.columns.clone()).unwrap_or_default(),
    );
    let place = |after: &BTreeMap<Vec<u8>, u64>, name: &[u8]| {
        let cs = strings::my_charset_utf8mb3_general_ci;
        after
            .keys()
            .find(|k| cs.strcasecmp(k, name) == 0)
            .cloned()
            .unwrap_or_else(|| name.to_vec())
    };
    let mut missing_column = false;
    for (column, acl) in columns {
        let column = place(&after, column);
        if is_revoke {
            let had = after.get_mut(&column);
            missing_column |= had.as_ref().is_none_or(|had| **had & acl != *acl);
            if let Some(had) = had {
                *had &= !acl;
            }
        } else {
            *after.entry(column).or_default() |= acl;
        }
    }
    if is_revoke {
        after.values_mut().for_each(|had| *had &= !(rights & COL_ACLS));
    }
    after.retain(|_, had| *had != 0);
    let col_rights = after.values().fold(0, |all, r| all | r);
    let old_all = old.map_or(0, |o| o.privs | o.cols);
    if is_revoke && !is_before_8_3(thd) && missing_column | (!all_privileges && old_all & rights != rights) {
        nonexisting(thd)?;
    }
    let old_privs = old.map_or(0, |o| o.privs);
    let privs = if is_revoke {
        old_privs & !rights
    } else {
        old_privs | rights
    };
    let grantor = grantor(thd);
    let key = [(0, &id.host[..]), (2, &id.user), (1, db), (3, name)];
    modify_row(thd, tables.get(AclTable::TablesPriv), &key, |thd, row, exists| {
        put_field(thd, row, 4, &grantor);
        put_now(thd, row, 5);
        put_number(thd, row, 6, Some(get_rights_for_table(privs)));
        put_number(thd, row, 7, Some(get_rights_for_column(col_rights)));
        Ok(match (exists, privs | col_rights != 0) {
            (true, true) => RowChange::Update,
            (true, false) => RowChange::Delete,
            (false, _) => RowChange::Write,
        })
    })?;
    let all: std::collections::BTreeSet<_> = before.keys().chain(after.keys()).collect();
    for column in all {
        let new = after.get(column).copied().unwrap_or(0);
        if before.get(column).copied().unwrap_or(0) == new {
            continue;
        }
        let key = [(0, &id.host[..]), (2, &id.user), (1, db), (3, name), (4, column)];
        modify_row(thd, tables.get(AclTable::ColumnsPriv), &key, |thd, row, exists| {
            put_now(thd, row, 5);
            put_number(thd, row, 6, Some(get_rights_for_column(new)));
            Ok(match (exists, new != 0) {
                (true, true) => RowChange::Update,
                (true, false) => RowChange::Delete,
                (false, true) => RowChange::Write,
                (false, false) => RowChange::Nothing,
            })
        })?;
    }
    Ok(())
}

/// `mysql_routine_grant`
fn routine_grant(
    thd: &mut Thd,
    routine: &TableName,
    kind: RoutineType,
    users: &[AuthId],
    rights: u64,
    revoke: Option<RevokeOptions>,
    all_privileges: bool,
) -> Result<(), Reported> {
    if rights & !PROC_ACLS != 0 {
        return Err(thd.my_error(ER_ILLEGAL_GRANT_FOR_TABLE, &[]));
    }
    if revoke.is_none() {
        let name = &routine.table_name;
        let of_dictionary = match kind {
            RoutineType::Function => EnumRoutineType::Function,
            RoutineType::Procedure => EnumRoutineType::Procedure,
            RoutineType::Library => EnumRoutineType::Library,
        };
        let exists = DictionaryClient::acquire_routine(thd, &routine.db, of_dictionary, name)?.is_some();
        if !exists {
            let what = ["FUNCTION or PROCEDURE", "LIBRARY"][usize::from(kind == RoutineType::Library)];
            return Err(thd.my_error(ER_SP_DOES_NOT_EXIST, &[what.into(), name.into()]));
        }
    }
    with_grant_tables(thd, |thd, tables, acl| {
        check_system_user_privilege(thd, acl, users)?;
        for id in users {
            let name = routine.table_name.as_bytes();
            if acl.find_user(id).is_none() {
                match revoke {
                    None => return Err(thd.my_error(ER_CANT_CREATE_USER_WITH_GRANT, &[])),
                    Some(options) => {
                        missing_grant(thd, options, false, id, Some(name), ER_NONEXISTING_PROC_GRANT)?;
                        continue;
                    }
                }
            }
            replace_routine_table(
                thd,
                tables,
                id,
                routine.db.as_bytes(),
                name,
                kind,
                rights,
                revoke,
                all_privileges,
            )?;
            tables.refresh(thd, acl, std::slice::from_ref(id))?;
        }
        Ok(())
    })
}

fn replace_routine_table(
    thd: &mut Thd,
    tables: &mut GrantTables,
    id: &AuthId,
    db: &[u8],
    name: &[u8],
    kind: RoutineType,
    rights: u64,
    revoke: Option<RevokeOptions>,
    all_privileges: bool,
) -> Result<(), Reported> {
    let kind: &[u8] = match kind {
        RoutineType::Function => b"FUNCTION",
        RoutineType::Procedure => b"PROCEDURE",
        RoutineType::Library => b"LIBRARY",
    };
    let grantor = grantor(thd);
    let key = [(0, &id.host[..]), (2, &id.user), (1, db), (3, name), (4, kind)];
    modify_row(thd, tables.get(AclTable::ProcsPriv), &key, |thd, row, exists| {
        let old = if exists {
            get_number(thd, row, 6)?.unwrap_or(0)
        } else {
            0
        };
        let store = get_rights_for_procedure(rights);
        if let Some(options) = revoke
            && (!exists || !all_privileges && old | store != old && !is_before_8_3(thd))
        {
            missing_grant(thd, options, true, id, Some(name), ER_NONEXISTING_PROC_GRANT)?;
            if !exists {
                return Ok(RowChange::Nothing);
            }
        }
        let new = if revoke.is_some() { old & !store } else { old | store };
        put_field(thd, row, 5, &grantor);
        put_number(thd, row, 6, Some(new));
        put_now(thd, row, 7);
        Ok(match (exists, new != 0) {
            (true, true) => RowChange::Update,
            (true, false) => RowChange::Delete,
            (false, _) => RowChange::Write,
        })
    })
}

/// `sp_grant_privileges`: who makes a stored program may run and change it.
pub fn sp_grant_privileges(thd: &mut Thd, routine: &TableName, kind: RoutineType) -> Result<(), Reported> {
    let id = thd.security_ctx.priv_id();
    with_grant_tables(thd, |thd, tables, acl| {
        if acl.find_user(&id).is_none() {
            return Ok(());
        }
        let (db, name) = (routine.db.as_bytes(), routine.table_name.as_bytes());
        replace_routine_table(thd, tables, &id, db, name, kind, DEFAULT_CREATE_PROC_ACLS, None, false)?;
        tables.refresh(thd, acl, std::slice::from_ref(&id))
    })
}

/// `sp_revoke_privileges`: a stored program is gone, and what was granted on it.
pub fn sp_revoke_privileges(thd: &mut Thd, routine: &TableName, kind: RoutineType) -> Result<(), Reported> {
    with_grant_tables(thd, |thd, tables, acl| {
        let name = routine_name(routine.table_name.as_bytes());
        let grants = acl.routines(kind).values().flatten();
        let of_it = grants.filter(|g| g.db == routine.db.as_bytes() && g.name == name);
        let ids: Vec<_> = of_it.map(|g| AuthId::new(&g.user[..], g.host.name())).collect();
        for id in &ids {
            let options = Some(RevokeOptions::default());
            replace_routine_table(
                thd,
                tables,
                id,
                routine.db.as_bytes(),
                &name,
                kind,
                PROC_ACLS,
                options,
                true,
            )?;
        }
        tables.refresh(thd, acl, &ids)
    })
}

/// `replace_proxies_priv_table`
fn proxy_grant(
    thd: &mut Thd,
    proxied: &AuthId,
    users: &[AuthId],
    with_grant: bool,
    revoke: Option<RevokeOptions>,
) -> Result<(), Reported> {
    if let Some(acl) = acl_read() {
        acl_check_proxy_grant_access(thd, &acl, proxied)?;
    }
    let grantor = grantor(thd);
    with_grant_tables(thd, |thd, tables, acl| {
        check_system_user_privilege(thd, acl, users)?;
        for id in users {
            if !is_there(thd, acl, id, revoke)? {
                continue;
            }
            let key = [(0, &id.host[..]), (1, &id.user), (2, &proxied.host), (3, &proxied.user)];
            modify_row(thd, tables.get(AclTable::ProxiesPriv), &key, |thd, row, exists| {
                if let Some(options) = revoke {
                    if exists {
                        return Ok(RowChange::Delete);
                    }
                    missing_grant(thd, options, true, id, None, ER_NONEXISTING_GRANT)?;
                    return Ok(RowChange::Nothing);
                }
                put_number(thd, row, 4, Some(with_grant.into()));
                if exists {
                    return Ok(RowChange::Update);
                }
                put_field(thd, row, 5, &grantor);
                put_now(thd, row, 6);
                Ok(RowChange::Write)
            })?;
            tables.refresh(thd, acl, std::slice::from_ref(id))?;
        }
        Ok(())
    })
}

/// `mysql_revoke_all`: REVOKE ALL PRIVILEGES, GRANT OPTION. Roles and proxies stay.
fn revoke_all(thd: &mut Thd, users: &[AuthId], options: RevokeOptions) -> Result<(), Reported> {
    may_change_accounts(thd, UPDATE_ACL)?;
    with_grant_tables(thd, |thd, tables, acl| {
        check_system_user_privilege(thd, acl, users)?;
        let mut failed = false;
        for id in users {
            if acl.find_user(id).is_none() {
                if options.ignore_unknown_user {
                    thd.push_warning(Severity::Warning, ER_USER_DOES_NOT_EXIST, &[(&id.user).into()]);
                }
                failed |= !options.ignore_unknown_user;
                continue;
            }
            if let Some(new) = aggregate_restrictions(thd, acl, id, RestrictionsOp::GlobalRevokeAll, GLOBAL_ACLS)? {
                put_restrictions(thd, (tables, acl), id, &new.restrictions)?;
            }
            replace_global_access(thd, tables, id, GLOBAL_ACLS, true)?;
            for (which, user) in [
                (AclTable::Db, 2),
                (AclTable::TablesPriv, 2),
                (AclTable::ColumnsPriv, 2),
                (AclTable::ProcsPriv, 2),
            ] {
                delete_rows_of(thd, tables.get(which), &[(0, &id.host), (user, &id.user)])?;
            }
            delete_rows_of(thd, tables.get(AclTable::GlobalGrants), &[(0, &id.user), (1, &id.host)])?;
            tables.refresh(thd, acl, std::slice::from_ref(id))?;
        }
        if failed {
            return Err(thd.my_error(ER_REVOKE_GRANTS, &[]));
        }
        Ok(())
    })
}
