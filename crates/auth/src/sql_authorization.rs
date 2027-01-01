// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/auth/sql_authorization.cc (the checks), storage/perfschema/pfs_engine_table.cc (PFS_internal_schema_access).

//! May the session do it? Each check answers with the privileges it found, or with MySQL's error.

use crate::roles::auth_ids_of_list;
use crate::sql_auth_cache::*;
use errors::*;
use parking_lot::RwLock;
use session::auth_acls::*;
use session::security_ctx::{AuthId, SecurityContext, qualified_name};
use session::{Reported, Severity, Thd};
use std::collections::HashMap;
use strings::my_charset_utf8mb3_general_ci as system_charset_info;

/// The database that a check is about.
#[derive(Clone, Copy, Debug)]
pub enum CheckDb<'a> {
    /// `nullptr`: a privilege on the server, or on the current database.
    None,
    /// `any_db`: one of its tables may do.
    Any,
    Name(&'a [u8]),
}

/// How a table of `performance_schema` is guarded: `PFS_engine_table_share::m_acl`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PfsAcl {
    Readonly,
    /// Everybody may read it.
    ReadonlyWorld,
    ReadonlyProcesslist,
    Truncatable,
    TruncatableWorld,
    Updatable,
    Editable,
}

static PFS_ACLS: RwLock<Option<HashMap<&'static str, PfsAcl>>> = RwLock::new(None);

pub fn register_pfs_table(name: &'static str, acl: PfsAcl) {
    PFS_ACLS.write().get_or_insert_default().insert(name, acl);
}

/// `ACL_internal_access_result`
enum Internal {
    Granted(u64),
    Denied,
    CheckGrant(u64),
}

fn is_schema(db: &[u8], name: &str) -> bool {
    system_charset_info.strcasecmp(db, name.as_bytes()) == 0
}

/// `ACL_internal_schema_access::check`: the schemas that the server fills.
fn check_internal_schema(db: &[u8], want: u64, allows_drop: bool) -> Internal {
    if is_schema(db, "information_schema") {
        let rest = want & !SELECT_ACL;
        return match () {
            () if rest & DB_ACLS != 0 => Internal::Denied,
            () if rest != 0 => Internal::CheckGrant(SELECT_ACL),
            () => Internal::Granted(SELECT_ACL),
        };
    }
    const FORBIDDEN: u64 = CREATE_ACL
        | CREATE_TMP_ACL
        | EXECUTE_ACL
        | REFERENCES_ACL
        | INDEX_ACL
        | ALTER_ACL
        | CREATE_VIEW_ACL
        | SHOW_VIEW_ACL
        | CREATE_PROC_ACL
        | ALTER_PROC_ACL
        | EVENT_ACL
        | TRIGGER_ACL;
    if is_schema(db, "performance_schema") && want & FORBIDDEN != 0 {
        return Internal::Denied;
    }
    // `allow_drop_schema_privilege`: only a statement about a table in it, or a GRANT, asks for that.
    if is_schema(db, "performance_schema") && want & DROP_ACL != 0 && !allows_drop {
        return Internal::Denied;
    }
    Internal::CheckGrant(0)
}

/// `ACL_internal_table_access::check`
fn check_internal_table(db: &[u8], table: &[u8], want: u64, any_combination: bool) -> Internal {
    if !is_schema(db, "performance_schema") {
        return Internal::CheckGrant(0);
    }
    let name = String::from_utf8_lossy(table).to_ascii_lowercase();
    let acl = PFS_ACLS.read().as_ref().and_then(|acls| acls.get(&name[..]).copied());
    const DDL: u64 =
        CREATE_ACL | REFERENCES_ACL | INDEX_ACL | ALTER_ACL | CREATE_VIEW_ACL | SHOW_VIEW_ACL | TRIGGER_ACL;
    let rows = INSERT_ACL | UPDATE_ACL | DELETE_ACL;
    let forbidden = match acl {
        Some(PfsAcl::Readonly | PfsAcl::ReadonlyWorld | PfsAcl::ReadonlyProcesslist) => {
            DDL | rows | DROP_ACL | LOCK_TABLES_ACL
        }
        Some(PfsAcl::Truncatable | PfsAcl::TruncatableWorld) => DDL | rows | LOCK_TABLES_ACL,
        Some(PfsAcl::Updatable) => DDL | INSERT_ACL | DELETE_ACL | DROP_ACL,
        Some(PfsAcl::Editable) => DDL,
        None => DDL & !SHOW_VIEW_ACL,
    };
    if want & forbidden != 0 && !(any_combination && want & !forbidden != 0) {
        return Internal::Denied;
    }
    let world = matches!(
        acl,
        Some(PfsAcl::ReadonlyWorld | PfsAcl::TruncatableWorld | PfsAcl::ReadonlyProcesslist)
    );
    if world && want == SELECT_ACL {
        return Internal::Granted(SELECT_ACL);
    }
    Internal::CheckGrant(0)
}

/// Why not.
enum Denied {
    NoDb,
    /// ER_ACCESS_DENIED_ERROR
    Server,
    Database(Vec<u8>),
}

/// `check_access` without errors
fn find_access(
    ctx: &SecurityContext,
    current_db: Option<&[u8]>,
    want: u64,
    db: CheckDb,
    dont_check_global_grants: bool,
) -> Result<u64, Denied> {
    let mut want = want;
    let mut found = 0;
    let db_is_pattern = want & GRANT_ACL != 0 && dont_check_global_grants;
    if matches!(db, CheckDb::None | CheckDb::Name(b"")) && current_db.is_none() && !dont_check_global_grants {
        return Err(Denied::NoDb);
    }
    let name = if let CheckDb::Name(name) = db { name } else { b"" };
    if let CheckDb::Name(name) = db {
        match check_internal_schema(name, want, !dont_check_global_grants) {
            Internal::Granted(acl) => return Ok(acl),
            Internal::Denied => return Err(Denied::Database(name.to_vec())),
            Internal::CheckGrant(acl) => {
                want &= !acl;
                found |= acl;
            }
        }
    }
    let master = if ctx.skip_grants {
        ALL_ACCESS
    } else {
        ctx.master_access_on(name)
    };
    let in_db = |ctx: &SecurityContext| {
        if db_is_pattern || current_db != Some(name) && !matches!(db, CheckDb::None) {
            return acl_read().map_or(0, |acl| acl.db_access(ctx, name, db_is_pattern));
        }
        ctx.current_db_access & ALL_ACCESS
    };
    if want & master == want {
        // The rest may be wanted later, for columns.
        let more = if master & SELECT_ACL == 0 && !ctx.skip_grants {
            in_db(ctx)
        } else {
            0
        };
        return Ok(found | master | more);
    }
    if want & !master & !DB_ACLS != 0 || matches!(db, CheckDb::None) && dont_check_global_grants {
        return Err(Denied::Server);
    }
    if matches!(db, CheckDb::Any) {
        return Ok(found);
    }
    let access = in_db(ctx) | master;
    found |= access;
    let in_tables = want & (TABLE_ACLS | PROC_ACLS | access) == want;
    if access & want == want || !dont_check_global_grants && in_tables {
        return Ok(found);
    }
    let db = if let CheckDb::Name(name) = db {
        name
    } else {
        current_db.unwrap_or(b"unknown")
    };
    Err(Denied::Database(db.to_vec()))
}

/// `check_access`: the privileges that the session has on the server and the database; `Err` when neither they can do nor those on tables,
/// which [`check_grant`] looks at. With `dont_check_global_grants` those do not count.
pub fn check_access(thd: &mut Thd, want: u64, db: CheckDb, dont_check_global_grants: bool) -> Result<u64, Reported> {
    let ctx = &thd.security_ctx;
    let denied = match find_access(ctx, thd.db().map(|db| &db[..]), want, db, dont_check_global_grants) {
        Ok(found) => return Ok(found),
        Err(denied) => denied,
    };
    let (user, host) = (ctx.priv_user.clone(), ctx.priv_host.clone());
    match denied {
        Denied::NoDb => Err(thd.my_error(ER_NO_DB_ERROR, &[])),
        Denied::Server => Err(access_denied_error(thd)),
        Denied::Database(db) => Err(thd.my_error(
            ER_DBACCESS_DENIED_ERROR,
            &[(&user).into(), (&host).into(), (&db).into()],
        )),
    }
}

/// `check_access` with `no_errors`
pub fn may_access(thd: &Thd, want: u64, db: CheckDb, dont_check_global_grants: bool) -> Option<u64> {
    let current = thd.db().map(|db| &db[..]);
    find_access(&thd.security_ctx, current, want, db, dont_check_global_grants).ok()
}

/// ER_ACCESS_DENIED_ERROR for the account of the session
pub fn access_denied_error(thd: &mut Thd) -> Reported {
    let ctx = &thd.security_ctx;
    let (user, host) = (ctx.priv_user.clone(), ctx.priv_host.clone());
    let used = text_in(if ctx.password_used { ER_YES } else { ER_NO }, thd.message_language);
    thd.my_error(ER_ACCESS_DENIED_ERROR, &[(&user).into(), (&host).into(), used.into()])
}

/// `check_global_access`: one of these privileges on the server is enough.
pub fn check_global_access(thd: &mut Thd, want: u64) -> Result<(), Reported> {
    let ctx = &thd.security_ctx;
    if ctx.skip_grants || ctx.master_access & want != 0 {
        return Ok(());
    }
    let text = get_privilege_desc(want);
    Err(thd.my_error(ER_SPECIFIC_ACCESS_DENIED_ERROR, &[(&text).into()]))
}

/// The static privilege or one of the dynamic ones, as the error names them (`SUPER or CONNECTION_ADMIN`).
pub fn check_any_global(thd: &mut Thd, acl: u64, dynamic: &[&str]) -> Result<(), Reported> {
    let ctx = &thd.security_ctx;
    if acl != 0 && ctx.check_access(acl) || dynamic.iter().any(|p| ctx.has_global_grant(p)) {
        return Ok(());
    }
    let names = acl_names(acl).map(|name| name as &str).chain(dynamic.iter().copied());
    let names = names.collect::<Vec<&str>>().join(" or ");
    Err(thd.my_error(ER_SPECIFIC_ACCESS_DENIED_ERROR, &[(&names).into()]))
}

/// `GRANT_INFO` of a table
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GrantInfo {
    /// The privileges on all of its columns.
    pub privilege: u64,
}

/// The grants on a table by the account, or by its roles.
fn table_grant(ctx: &SecurityContext, db: &[u8], table: &[u8]) -> Option<(u64, u64)> {
    if !ctx.active_roles.is_empty() {
        let agg = ctx.table_and_column_acls(db, table)?;
        return Some((agg.table_access, agg.cols));
    }
    let acl = acl_read()?;
    grant_for(&acl.tables, ctx, &ctx.host, db, table).map(|g| (g.privs, g.cols))
}

/// `check_grant` for a table whose database `check_access` has let pass; what it has found is in `grant`. With `any_combination` one of the
/// privileges will do. `Err` has those that are missing.
fn find_grant(
    ctx: &SecurityContext,
    want: u64,
    (db, table): (&[u8], &[u8]),
    any_combination: bool,
    grant: &mut GrantInfo,
) -> Result<(), u64> {
    match check_internal_table(db, table, want, any_combination) {
        Internal::Granted(acl) => {
            grant.privilege |= acl | TMP_TABLE_ACLS;
            return Ok(());
        }
        Internal::Denied => return Err(want),
        Internal::CheckGrant(_) => {}
    }
    let want = want
        & !if ctx.skip_grants {
            ALL_ACCESS
        } else {
            ctx.master_access_on(db)
        };
    if want & !grant.privilege == 0 {
        return Ok(());
    }
    let Some((privs, cols)) = table_grant(ctx, db, table).filter(|(p, c)| p | c != 0) else {
        return Err(want & !grant.privilege);
    };
    if any_combination {
        return Ok(());
    }
    grant.privilege |= privs;
    let missing = want & !(cols | grant.privilege);
    if missing != 0 { Err(missing) } else { Ok(()) }
}

/// `check_grant` for one table whose database [`check_access`] has let pass.
pub fn check_grant(
    thd: &mut Thd,
    want: u64,
    (db, table): (&[u8], &[u8]),
    any_combination: bool,
    grant: &mut GrantInfo,
) -> Result<(), Reported> {
    let found = find_grant(&thd.security_ctx, want, (db, table), any_combination, grant);
    found.map_err(|missing| table_access_denied(thd, missing, table))
}

/// `fill_effective_table_privileges`
pub fn fill_effective_table_privileges(ctx: &SecurityContext, db: &[u8], table: &[u8]) -> GrantInfo {
    if !is_initialized() || ctx.skip_grants {
        return GrantInfo { privilege: ALL_ACCESS };
    }
    let in_db = acl_read().map_or(0, |acl| acl.db_access(ctx, db, false));
    let in_table = table_grant(ctx, db, table).map_or(0, |(privs, _)| privs);
    GrantInfo {
        privilege: ctx.master_access_on(db) | in_db | in_table,
    }
}

/// ER_TABLEACCESS_DENIED_ERROR
pub fn table_access_denied(thd: &mut Thd, missing: u64, table: &[u8]) -> Reported {
    let ctx = &thd.security_ctx;
    let (user, host) = (ctx.priv_user.clone(), ctx.host_or_ip().to_vec());
    let text = get_privilege_desc(missing);
    let args = [text.as_str().into(), (&user).into(), (&host).into(), table.into()];
    thd.my_error(ER_TABLEACCESS_DENIED_ERROR, &args)
}

/// `check_access` and `check_grant`: `check_single_table_access`, or with `any_combination` one of the privileges.
pub fn check_table_access(
    thd: &mut Thd,
    want: u64,
    db: &[u8],
    table: &[u8],
    any_combination: bool,
) -> Result<GrantInfo, Reported> {
    let privilege = check_access(thd, want, CheckDb::Name(db), false)?;
    let mut grant = GrantInfo { privilege };
    check_grant(thd, want, (db, table), any_combination, &mut grant)?;
    Ok(grant)
}

/// `check_table_access` with `no_errors`
pub fn may_access_table(thd: &Thd, want: u64, db: &[u8], table: &[u8], any_combination: bool) -> Option<GrantInfo> {
    let privilege = may_access(thd, want, CheckDb::Name(db), false)?;
    let mut grant = GrantInfo { privilege };
    find_grant(&thd.security_ctx, want, (db, table), any_combination, &mut grant).ok()?;
    Some(grant)
}

/// `check_some_access`: one of the privileges on the table, or `None`.
pub fn check_some_access(thd: &Thd, want: u64, db: &[u8], table: &[u8]) -> bool {
    let bits = (0..31).map(|i| 1 << i).filter(|bit| want & bit != 0);
    bits.into_iter()
        .any(|bit| may_access_table(thd, bit, db, table, false).is_some())
}

/// `get_column_grant`: what the session may do with a column.
pub fn get_column_grant(ctx: &SecurityContext, grant: GrantInfo, db: &[u8], table: &[u8], column: &[u8]) -> u64 {
    if !is_initialized() || ctx.skip_grants {
        return ALL_ACCESS;
    }
    let same = |name: &[u8]| system_charset_info.strcasecmp(name, column) == 0;
    if !ctx.active_roles.is_empty() {
        return ctx.table_and_column_acls(db, table).map_or(grant.privilege, |agg| {
            let own = agg.columns.iter().find(|(name, _)| same(name));
            grant.privilege | agg.table_access | own.map_or(0, |(_, rights)| *rights)
        });
    }
    let Some(acl) = acl_read() else { return NO_ACCESS };
    let found = grant_for(&acl.tables, ctx, &ctx.host, db, table);
    found.map_or(grant.privilege, |g| {
        grant.privilege | g.privs | g.column(column).unwrap_or(0)
    })
}

/// `check_grant_column`
pub fn check_grant_column(
    thd: &mut Thd,
    want: u64,
    grant: GrantInfo,
    (db, table, column): (&[u8], &[u8], &[u8]),
) -> Result<(), Reported> {
    let want = want & !grant.privilege;
    if want == 0 || thd.security_ctx.skip_grants {
        return Ok(());
    }
    if get_column_grant(&thd.security_ctx, grant, db, table, column) & want == want {
        return Ok(());
    }
    Err(column_access_denied(thd, &get_privilege_desc(want), table, column))
}

/// ER_COLUMNACCESS_DENIED_ERROR
pub fn column_access_denied(thd: &mut Thd, what: &str, table: &[u8], column: &[u8]) -> Reported {
    let ctx = &thd.security_ctx;
    let (user, host) = (ctx.priv_user.clone(), ctx.host_or_ip().to_vec());
    let args = [what.into(), (&user).into(), (&host).into(), column.into(), table.into()];
    thd.my_error(ER_COLUMNACCESS_DENIED_ERROR, &args)
}

/// `check_grant_all_columns`: `SELECT *` needs every one of them.
pub fn check_grant_all_columns<'a>(
    thd: &mut Thd,
    want: u64,
    grant: GrantInfo,
    (db, table): (&[u8], &[u8]),
    columns: impl Iterator<Item = &'a [u8]>,
) -> Result<(), Reported> {
    let want = want & !grant.privilege;
    if want == 0 || thd.security_ctx.skip_grants {
        return Ok(());
    }
    let mut some = false;
    for column in columns {
        let has = get_column_grant(&thd.security_ctx, GrantInfo::default(), db, table, column);
        some |= has != 0;
        if has & want != want {
            return Err(match some {
                true => table_access_denied(thd, want, table),
                false => column_access_denied(thd, &get_privilege_desc(want), table, column),
            });
        }
    }
    Ok(())
}

/// `check_grant_db`: something in the database is granted, so that the session may see and enter it.
pub fn check_grant_db(ctx: &SecurityContext, db: &[u8]) -> bool {
    if !ctx.active_roles.is_empty() {
        let start = qualified_name(db, b"");
        let of_db = |name: &Vec<u8>| name.starts_with(&start[..start.len() - 2]);
        let map = ctx.acl_map.as_ref();
        return db_acl(ctx, db, false) & DB_OP_ACLS != 0
            || db_acl(ctx, db, true) & (TABLE_ACLS | PROC_ACLS) != 0
            || map.is_some_and(|m| m.table_acls.keys().any(of_db) || m.sp_acls.keys().any(of_db));
    }
    let Some(acl) = acl_read() else { return true };
    let fits = |g: &Grant| g.user == ctx.priv_user && g.db == db && g.host.compare_hostname(&ctx.host, &ctx.ip);
    acl.tables
        .values()
        .flatten()
        .any(|g| fits(g) && (g.privs | g.cols) & TABLE_ACLS != 0)
        || [&acl.procedures, &acl.functions, &acl.libraries]
            .iter()
            .any(|grants| grants.values().flatten().any(fits))
}

/// `routine_hash_search`, or the same by roles
fn routine_grant(ctx: &SecurityContext, db: &[u8], name: &[u8], kind: RoutineType) -> u64 {
    let name = routine_name(name);
    if !ctx.active_roles.is_empty() {
        let Some(map) = &ctx.acl_map else { return 0 };
        let acls = match kind {
            RoutineType::Function => &map.func_acls,
            RoutineType::Procedure => &map.sp_acls,
            RoutineType::Library => &map.lib_acls,
        };
        return acls.get(&qualified_name(db, &name)).copied().unwrap_or(0);
    }
    let Some(acl) = acl_read() else { return 0 };
    grant_for(acl.routines(kind), ctx, &ctx.priv_host, db, &name).map_or(0, |g| g.privs)
}

/// `check_routine_access`
pub fn check_routine_access(
    thd: &mut Thd,
    want: u64,
    db: &[u8],
    name: &[u8],
    kind: RoutineType,
) -> Result<(), Reported> {
    if thd.security_ctx.check_access_on(want, db) {
        return Ok(());
    }
    let found = check_access(thd, want, CheckDb::Name(db), false)?;
    let ctx = &thd.security_ctx;
    let missing = want & !ctx.master_access_on(db) & !found;
    let missing = if missing == 0 {
        0
    } else {
        missing & !routine_grant(ctx, db, name, kind)
    };
    if missing == 0 {
        return Ok(());
    }
    let command = match () {
        () if missing & EXECUTE_ACL != 0 => "execute",
        () if missing & ALTER_PROC_ACL != 0 => "alter routine",
        () if missing & GRANT_ACL != 0 => "grant",
        () => "",
    };
    let (user, host) = (ctx.priv_user.clone(), ctx.priv_host.clone());
    let routine = [db, b".", name].concat();
    let args = [command.into(), (&user).into(), (&host).into(), (&routine).into()];
    Err(thd.my_error(ER_PROCACCESS_DENIED_ERROR, &args))
}

/// `check_routine_access` with `no_errors`
pub fn may_access_routine(thd: &Thd, want: u64, db: &[u8], name: &[u8], kind: RoutineType) -> bool {
    let ctx = &thd.security_ctx;
    let found = may_access(thd, want, CheckDb::Name(db), false).unwrap_or(0);
    want & !ctx.master_access_on(db) & !found & !routine_grant(ctx, db, name, kind) == 0
}

/// `has_full_view_routine_access`: may see its text.
pub fn has_full_view_routine_access(ctx: &SecurityContext, db: &[u8], definer: &AuthId) -> bool {
    ctx.check_access_on(SELECT_ACL, db) || ctx.has_global_grant("SHOW_ROUTINE") || is_priv_user(ctx, definer)
}

/// `has_partial_view_routine_access`: may see that it is there.
pub fn has_partial_view_routine_access(thd: &Thd, db: &[u8], name: &[u8], kind: RoutineType) -> bool {
    let ctx = &thd.security_ctx;
    if ctx.skip_grants || ctx.master_access_on(db) & SHOW_PROC_ACLS != 0 {
        return true;
    }
    let found = acl_read().map_or(0, |acl| acl.db_access(ctx, db, false));
    (found | routine_grant(ctx, db, name, kind)) & SHOW_PROC_ACLS != 0
}

/// The account is the one that the session runs as.
pub fn is_priv_user(ctx: &SecurityContext, id: &AuthId) -> bool {
    ctx.priv_user == id.user && system_charset_info.strcasecmp(&ctx.priv_host, &id.host) == 0
}

/// `is_acl_user`
pub fn is_acl_user(id: &AuthId) -> bool {
    !is_initialized() || acl_read().is_some_and(|acl| acl.find_user(id).is_some())
}

/// `can_operate_with`: an account with the privilege is only for those who have it, too. `cumulative`: its roles count.
pub fn can_operate_with(
    thd: &mut Thd,
    acl: &AclCaches,
    id: &AuthId,
    privilege: &str,
    cumulative: bool,
) -> Result<(), Reported> {
    if may_operate_with(&thd.security_ctx, acl, id, privilege, cumulative) {
        return Ok(());
    }
    Err(thd.my_error(ER_SPECIFIC_ACCESS_DENIED_ERROR, &[privilege.into()]))
}

pub fn may_operate_with(
    ctx: &SecurityContext,
    acl: &AclCaches,
    id: &AuthId,
    privilege: &str,
    cumulative: bool,
) -> bool {
    let Some(user) = acl.find_user(id) else { return true };
    let roles: Vec<AuthId> = match cumulative {
        true => acl.roles.of(&user.id()).map(|(role, _)| role.clone()).collect(),
        false => Vec::new(),
    };
    let has = |id: &AuthId| acl.dynamic.get(id).is_some_and(|all| all.contains_key(privilege));
    let guarded = match roles.is_empty() {
        true => has(&user.id()),
        false => acl
            .privileges_of(&user.id(), &roles)
            .is_some_and(|map| map.dynamic_privileges.contains_key(privilege)),
    };
    if !guarded || ctx.skip_grants {
        return true;
    }
    match &ctx.acl_map {
        Some(map) => map.dynamic_privileges.contains_key(privilege),
        None => has(&ctx.priv_id()),
    }
}

/// `check_valid_definer`: who makes an object of somebody else.
pub fn check_valid_definer(thd: &mut Thd, definer: &AuthId) -> Result<(), Reported> {
    let Some(acl) = acl_read().filter(|_| !thd.security_ctx.skip_grants) else {
        return Ok(());
    };
    if !is_priv_user(&thd.security_ctx, definer) {
        check_any_global(thd, SUPER_ACL, &["SET_ANY_DEFINER"])?;
        can_operate_with(thd, &acl, definer, "SYSTEM_USER", true)?;
    }
    if acl.find_user(definer).is_none() {
        check_any_global(thd, SUPER_ACL, &["ALLOW_NONEXISTENT_DEFINER"])?;
        let args = [(&definer.user).into(), (&definer.host).into()];
        thd.push_warning(Severity::Note, ER_NO_SUCH_USER, &args);
    }
    Ok(())
}

/// `is_current_user_part_of`, `is_current_role_part_of`: `CURRENT_USER_IN`, `CURRENT_ROLE_IN`
pub fn is_part_of(ids: &[AuthId], list: &[u8]) -> Option<AuthId> {
    auth_ids_of_list(list).into_iter().find(|id| ids.contains(id))
}

/// `change_security_context`: the session goes on as another account; gives back what it was. `None`: it is that account already.
pub fn change_security_context(
    thd: &mut Thd,
    definer: &AuthId,
    db: Option<&[u8]>,
) -> Result<Option<SecurityContext>, Reported> {
    if is_priv_user(&thd.security_ctx, definer) {
        return Ok(None);
    }
    let Some(ctx) = acl_getroot(&definer.user, &definer.host, db) else {
        let args = [(&definer.user).into(), (&definer.host).into()];
        return Err(thd.my_error(ER_NO_SUCH_USER, &args));
    };
    Ok(Some(std::mem::replace(&mut thd.security_ctx, ctx)))
}

/// `acl_check_proxy_grant_access`
pub fn acl_check_proxy_grant_access(thd: &mut Thd, acl: &AclCaches, id: &AuthId) -> Result<(), Reported> {
    let ctx = &thd.security_ctx;
    if is_priv_user(ctx, id) || ctx.skip_grants {
        return Ok(());
    }
    if acl
        .proxies
        .iter()
        .any(|p| p.with_grant && p.matches(ctx, &id.user, false))
    {
        return Ok(());
    }
    let args = [ctx.user.clone(), ctx.host_or_ip().to_vec()];
    Err(thd.my_error(
        ER_ACCESS_DENIED_NO_PASSWORD_ERROR,
        &[(&args[0]).into(), (&args[1]).into()],
    ))
}
