// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/auth/roles.cc, sql/auth/sql_authorization.cc (the roles, get_privilege_access_maps, mysql_show_grants).

//! Roles: who has which, what they bring, and SHOW GRANTS, which adds it up.

use crate::partial_revokes::aggregate_role;
use crate::sql_auth_cache::*;
use error_log::{WARNING_LEVEL, log_err};
use errors::*;
use session::auth_acls::*;
use session::security_ctx::{AclMap, AuthId, append_identifier_with_backtick, qualified_name};
use session::{GLOBAL, Reported, Thd};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// `g_granted_roles`, `g_default_roles`
#[derive(Clone, Debug, Default)]
pub struct Roles {
    /// The roles of each account; `true`: with admin option.
    pub granted: BTreeMap<AuthId, BTreeMap<AuthId, bool>>,
    pub default: BTreeMap<AuthId, Vec<AuthId>>,
}

impl Roles {
    /// `get_granted_roles`
    pub fn of(&self, id: &AuthId) -> impl Iterator<Item = (&AuthId, bool)> {
        self.granted
            .get(id)
            .into_iter()
            .flatten()
            .map(|(role, admin)| (role, *admin))
    }

    /// `get_default_roles`
    pub fn default_roles(&self, id: &AuthId) -> Vec<AuthId> {
        self.default.get(id).cloned().unwrap_or_default()
    }

    /// Somebody has it.
    pub fn is_granted_to_anybody(&self, role: &AuthId) -> bool {
        self.granted.values().any(|roles| roles.contains_key(role))
    }

    /// What of these can be reached from an account by its roles, itself included.
    fn reaches(&self, from: &AuthId, needle: &AuthId) -> bool {
        let (mut seen, mut queue) = (BTreeSet::from([from]), VecDeque::from([from]));
        while let Some(id) = queue.pop_front() {
            if id == needle {
                return true;
            }
            queue.extend(self.of(id).map(|(role, _)| role).filter(|role| seen.insert(role)));
        }
        false
    }
}

/// Whether an element of such a list has no name: `a,`, `,a`, `@host`.
pub fn names_nobody(list: &[u8]) -> bool {
    let (mut quote, mut is_named, mut in_host) = (None, false, false);
    for &c in list {
        match (quote, c) {
            (Some(q), c) if q == c => quote = None,
            (None, b'`' | b'\'' | b'"') => quote = Some(c),
            (None, b',') if !is_named => return true,
            (None, b',') => (is_named, in_host) = (false, false),
            (None, b' ') => {}
            (None, b'@') => in_host = true,
            _ => is_named |= !in_host,
        }
    }
    !list.is_empty() && !is_named
}

/// `iterate_comma_separated_quoted_string`, `get_authid_from_quoted_string`: accounts of a variable; `%` for a missing host.
pub fn auth_ids_of_list(list: &[u8]) -> Vec<AuthId> {
    let (mut ids, mut quote) = (Vec::new(), None);
    let (mut id, mut in_host, mut any) = (AuthId::default(), false, false);
    let mut finish = |id: &mut AuthId, in_host: &mut bool, any: &mut bool| {
        let mut done = std::mem::take(id);
        if done.host.is_empty() {
            done.host = b"%".to_vec();
        }
        if std::mem::take(any) {
            ids.push(done);
        }
        *in_host = false;
    };
    for &c in list {
        match (quote, c) {
            (Some(q), c) if q == c => quote = None,
            (None, b'`' | b'\'' | b'"') => quote = Some(c),
            (None, b',') => finish(&mut id, &mut in_host, &mut any),
            (None, b' ') => {}
            (None, b'@') => in_host = true,
            (_, c) if in_host => id.host.push(c),
            (_, c) => id.user.push(c),
        }
        any |= c != b',' && c != b' ';
    }
    finish(&mut id, &mut in_host, &mut any);
    ids
}

impl AclCaches {
    /// `get_mandatory_roles`: those of the variable that there are.
    pub fn mandatory_roles(&self) -> Vec<AuthId> {
        let list = GLOBAL.mandatory_roles.get();
        let list = list.as_deref().unwrap_or_default();
        if list.is_empty() {
            return Vec::new();
        }
        let mut roles = Vec::new();
        for id in auth_ids_of_list(list) {
            let (user, host) = (String::from_utf8_lossy(&id.user), String::from_utf8_lossy(&id.host));
            if id.user.is_empty() {
                let code = ER_ANONYMOUS_AUTH_ID_NOT_ALLOWED_IN_MANDATORY_ROLES;
                log_err!(WARNING_LEVEL, code, &user[..], &host[..]);
            } else if self.find_user(&id).is_none() {
                log_err!(
                    WARNING_LEVEL,
                    ER_UNKNOWN_AUTH_ID_IN_MANDATORY_ROLE,
                    &user[..],
                    &host[..]
                );
            } else if !roles.contains(&id) {
                roles.push(id);
            }
        }
        roles.sort();
        roles
    }

    /// `check_if_granted_role`: given to the account itself, or to everybody.
    pub fn is_granted_role(&self, id: &AuthId, role: &AuthId) -> bool {
        self.roles.granted.get(id).is_some_and(|roles| roles.contains_key(role))
            || self.mandatory_roles().contains(role)
    }

    /// `check_if_granted_role_recursive`
    pub fn is_granted_role_recursive(&self, from: &AuthId, needle: &AuthId) -> bool {
        self.roles.reaches(from, needle) || self.mandatory_roles().iter().any(|m| self.roles.reaches(m, needle))
    }

    /// `grant_role`
    pub fn grant_role(&mut self, role: &AuthId, to: &AuthId, with_admin: bool) {
        self.roles
            .granted
            .entry(to.clone())
            .or_default()
            .insert(role.clone(), with_admin);
        if let Some(role) = self.find_user_mut(role) {
            role.is_role = true;
        }
    }

    /// `revoke_role`
    pub fn revoke_role(&mut self, role: &AuthId, from: &AuthId) {
        if let Some(roles) = self.roles.granted.get_mut(from) {
            roles.remove(role);
        }
        let is_role = self.roles.is_granted_to_anybody(role);
        if let Some(role) = self.find_user_mut(role) {
            role.is_role = is_role;
        }
    }

    /// What the account has itself: the first part of `get_privilege_access_maps`, and `discover_vertex` for a role.
    fn add_own(&self, user: &AclUser, map: &mut AclMap) {
        let id = user.id();
        for d in self
            .dbs
            .iter()
            .filter(|d| d.user == id.user && d.host.is(&id.host) && d.access != 0)
        {
            let has_wildcard = d.db.iter().any(|c| matches!(c, b'_' | b'%'));
            let dbs = if has_wildcard {
                &mut map.db_wild_acls
            } else {
                &mut map.db_acls
            };
            *dbs.entry(d.db.clone()).or_default() |= d.access;
        }
        let of_user = |grants: &std::collections::HashMap<_, Vec<Grant>>| -> Vec<Grant> {
            let all = grants.values().flatten();
            all.filter(|g| g.user == id.user && g.host.is(&id.host))
                .cloned()
                .collect()
        };
        for g in of_user(&self.tables).iter().filter(|g| g.privs | g.cols != 0) {
            let agg = map.table_acls.entry(qualified_name(&g.db, &g.name)).or_default();
            agg.cols |= g.cols;
            agg.table_access |= g.privs;
            for (column, rights) in g.columns.iter().filter(|_| g.cols != 0) {
                *agg.columns.entry(column.clone()).or_default() |= rights;
            }
        }
        for (grants, acls) in [
            (&self.procedures, &mut map.sp_acls),
            (&self.functions, &mut map.func_acls),
            (&self.libraries, &mut map.lib_acls),
        ] {
            for g in of_user(grants).iter().filter(|g| g.privs != 0) {
                *acls.entry(qualified_name(&g.db, &g.name)).or_default() |= g.privs;
            }
        }
        for (privilege, with_grant) in self.dynamic_of(&id) {
            *map.dynamic_privileges.entry(privilege.clone()).or_default() |= with_grant;
        }
    }

    /// `get_privilege_access_maps`: the privileges of an account with those of its roles that are to count. `None`: no such account.
    pub fn privileges_of(&self, id: &AuthId, using_roles: &[AuthId]) -> Option<AclMap> {
        let user = self.find_user(id)?;
        let mut map = AclMap {
            global_acl: user.access,
            restrictions: self.restrictions.get(&user.id()).cloned().unwrap_or_default(),
            ..AclMap::default()
        };
        self.add_own(user, &mut map);
        if user.user.is_empty() {
            return Some(map);
        }
        let mandatory = self.mandatory_roles();
        let own: BTreeMap<_, _> = self.roles.of(&user.id()).collect();
        let is_active = |role: &&AuthId| own.contains_key(*role) || mandatory.contains(role);
        let active: BTreeSet<&AuthId> = using_roles.iter().filter(is_active).collect();
        let mut seen = BTreeSet::new();
        for first in active {
            if own.get(first) == Some(&true) {
                map.with_admin_acls.insert(first.auth_str());
            }
            let mut queue = VecDeque::from([first]);
            while let Some(role) = queue.pop_front() {
                if !seen.insert(role) {
                    continue;
                }
                let Some(user) = self.find_user(role) else { continue };
                self.add_own(user, &mut map);
                aggregate_role(self, user, &mut map);
                map.global_acl |= user.access;
                for (next, with_admin) in self.roles.of(role) {
                    if with_admin {
                        map.with_admin_acls.insert(next.auth_str());
                    }
                    queue.push_back(next);
                }
            }
        }
        Some(map)
    }
}

/// What the account of a session may do changes with the roles that count: `Role_activation`. The roles have been given; `Err` has the one that has not.
pub fn activate_roles(thd: &mut Thd, roles: Vec<AuthId>) -> Result<(), Reported> {
    let Some(acl) = acl_read() else { return Ok(()) };
    let id = thd.security_ctx.priv_id();
    let db = thd.db().cloned();
    let ctx = &mut thd.security_ctx;
    if let Some(role) = roles.iter().find(|role| !acl.is_granted_role(&id, role)) {
        let args = [&role.user, &role.host, &id.user, &id.host].map(|a| a.into());
        return Err(thd.my_error(ER_ROLE_NOT_GRANTED, &args));
    }
    if roles.is_empty()
        && let Some(user) = acl.find_user(&id)
    {
        acl.enter_account(ctx, user);
    }
    ctx.active_roles.clear();
    for role in roles {
        if !ctx.active_roles.contains(&role) {
            ctx.active_roles.push(role);
        }
    }
    checkout_access_maps(&acl, ctx);
    ctx.current_db_access = db.map_or(0, |db| acl.db_access(ctx, &db, false));
    Ok(())
}

/// `func_current_role`
pub fn func_current_role(ctx: &session::security_ctx::SecurityContext) -> Vec<u8> {
    let mut roles = ctx.active_roles.clone();
    if roles.is_empty() {
        return b"NONE".to_vec();
    }
    roles.sort();
    roles.iter().map(AuthId::auth_str).collect::<Vec<_>>().join(&b","[..])
}

/// `ROLES_GRAPHML()`, as Boost writes a graph
pub fn roles_graphml(acl: &AclCaches) -> Vec<u8> {
    let mut out = br#"<?xml version="1.0" encoding="UTF-8"?>
<graphml xmlns="http://graphml.graphdrawing.org/xmlns" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:schemaLocation="http://graphml.graphdrawing.org/xmlns http://graphml.graphdrawing.org/xmlns/1.0/graphml.xsd">
  <key id="key0" for="edge" attr.name="color" attr.type="int" />
  <key id="key1" for="node" attr.name="name" attr.type="string" />
  <graph id="G" edgedefault="directed" parse.nodeids="canonical" parse.edgeids="canonical" parse.order="nodesfirst">
"#
    .to_vec();
    let ids: Vec<AuthId> = acl.users.iter().map(AclUser::id).collect();
    for (i, id) in ids.iter().enumerate() {
        let name = String::from_utf8_lossy(&id.auth_str()).into_owned();
        let name = name.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        out.extend(format!("    <node id=\"n{i}\">\n      <data key=\"key1\">{name}</data>\n    </node>\n").bytes());
    }
    let place = |id: &AuthId| ids.iter().position(|i| i == id);
    let mut e = 0;
    for (i, id) in ids.iter().enumerate() {
        for (role, admin) in acl.roles.of(id) {
            let Some(to) = place(role) else { continue };
            let color = u8::from(admin);
            out.extend(
                format!(
                    "    <edge id=\"e{e}\" source=\"n{i}\" target=\"n{to}\">\n      <data key=\"key0\">{color}</data>\n    </edge>\n"
                )
                .bytes(),
            );
            e += 1;
        }
    }
    out.extend(b"  </graph>\n</graphml>\n");
    out
}

/// `all`: what is written `ALL PRIVILEGES`
fn privilege_list(access: u64, all: Option<u64>) -> String {
    let test = access & !GRANT_ACL;
    match () {
        () if all.is_some_and(|all| access & all == all) => "ALL PRIVILEGES".into(),
        () if test == 0 => "USAGE".into(),
        () => acl_names(test).collect::<Vec<_>>().join(", "),
    }
}

/// `mysql_show_grants`: the statements that give an account what it has, with the roles in `using_roles`. `quote` writes a name as the session
/// wants it. `None`: no such account.
pub fn show_grants(
    acl: &AclCaches,
    id: &AuthId,
    using_roles: &[AuthId],
    show_mandatory_roles: bool,
    quote: &dyn Fn(&mut Vec<u8>, &[u8]),
) -> Option<Vec<Vec<u8>>> {
    let map = acl.privileges_of(id, using_roles)?;
    let account = |id: &AuthId| {
        let mut out = Vec::new();
        quote(&mut out, &id.user);
        out.push(b'@');
        quote(&mut out, &id.host);
        out
    };
    let to = [&b" TO "[..], &account(id)].concat();
    let grant_option = |on: bool| if on { &b" WITH GRANT OPTION"[..] } else { b"" };
    let name = |name: &[u8]| {
        let mut out = Vec::new();
        quote(&mut out, name);
        out
    };
    let mut rows = Vec::new();
    let access = map.global_acl;
    let list = privilege_list(access, None);
    rows.push(
        [
            b"GRANT ",
            list.as_bytes(),
            b" ON *.*",
            &to,
            grant_option(access & GRANT_ACL != 0),
        ]
        .concat(),
    );
    for with_grant in [false, true] {
        let list = map.dynamic_privileges.iter().filter(|(_, g)| **g == with_grant);
        let list: Vec<_> = list.map(|(p, _)| p.as_str()).collect();
        if !list.is_empty() {
            rows.push(
                [
                    b"GRANT ",
                    list.join(",").as_bytes(),
                    b" ON *.*",
                    &to,
                    grant_option(with_grant),
                ]
                .concat(),
            );
        }
    }
    for (db, access) in map.db_acls.iter().chain(&map.db_wild_acls) {
        let list = privilege_list(*access, Some(DB_OP_ACLS));
        rows.push(
            [
                b"GRANT ",
                list.as_bytes(),
                b" ON ",
                &name(db),
                b".*",
                &to,
                grant_option(access & GRANT_ACL != 0),
            ]
            .concat(),
        );
    }
    if GLOBAL.partial_revokes.get() {
        for (db, access) in &map.restrictions {
            let list = acl_names(access & !GRANT_ACL).collect::<Vec<_>>().join(", ");
            rows.push(
                [
                    b"REVOKE ",
                    list.as_bytes(),
                    b" ON ",
                    &name(db),
                    b".* FROM ",
                    &account(id),
                ]
                .concat(),
            );
        }
    }
    for (table, agg) in &map.table_acls {
        let list = match (agg.table_access | agg.cols) & !GRANT_ACL {
            _ if agg.table_access & TABLE_OP_ACLS == TABLE_OP_ACLS => b"ALL PRIVILEGES".to_vec(),
            0 => b"USAGE".to_vec(),
            test => {
                let mut parts = Vec::new();
                for (i, privilege) in GLOBAL_ACLS_VECTOR
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| test >> i & 1 != 0)
                {
                    let columns = agg
                        .columns
                        .iter()
                        .filter(|(_, rights)| agg.cols != 0 && *rights >> i & 1 != 0);
                    let columns: Vec<_> = columns.map(|(column, _)| name(column)).collect();
                    if agg.table_access >> i & 1 != 0 || columns.is_empty() {
                        parts.push(privilege.as_bytes().to_vec());
                    }
                    if !columns.is_empty() {
                        parts.push([privilege.as_bytes(), b" (", &columns.join(&b", "[..]), b")"].concat());
                    }
                }
                parts.join(&b", "[..])
            }
        };
        rows.push(
            [
                b"GRANT ",
                &list[..],
                b" ON ",
                table,
                &to,
                grant_option(agg.table_access & GRANT_ACL != 0),
            ]
            .concat(),
        );
    }
    for (kind, acls) in [
        ("PROCEDURE ", &map.sp_acls),
        ("FUNCTION ", &map.func_acls),
        ("LIBRARY ", &map.lib_acls),
    ] {
        for (routine, access) in acls {
            let list = privilege_list(*access, Some(DB_OP_ACLS));
            let with_grant = grant_option(access & GRANT_ACL != 0);
            rows.push(
                [
                    b"GRANT ",
                    list.as_bytes(),
                    b" ON ",
                    kind.as_bytes(),
                    routine,
                    &to,
                    with_grant,
                ]
                .concat(),
            );
        }
    }
    let user = acl.find_user(id)?.id();
    for proxy in acl.proxies.iter().filter(|p| p.granted_on(&user)) {
        rows.push(proxy_grant(proxy, &account));
    }
    let granted: BTreeMap<_, _> = acl.roles.of(&user).filter(|_| !user.user.is_empty()).collect();
    let mandatory = if show_mandatory_roles {
        acl.mandatory_roles()
    } else {
        Vec::new()
    };
    // Those with admin option have a line of their own.
    let plain: BTreeSet<_> = granted
        .iter()
        .filter(|(_, admin)| !**admin)
        .map(|(role, _)| *role)
        .chain(&mandatory)
        .collect();
    if !plain.is_empty() {
        let list = plain.into_iter().map(account).collect::<Vec<_>>().join(&b","[..]);
        rows.push([b"GRANT ", &list[..], &to].concat());
    }
    if !granted.is_empty() {
        let admin = granted
            .iter()
            .filter(|(_, admin)| **admin)
            .map(|(role, _)| role.auth_str());
        let admin: BTreeSet<_> = admin.chain(map.with_admin_acls.iter().cloned()).collect();
        if !admin.is_empty() {
            let list = admin.into_iter().collect::<Vec<_>>().join(&b","[..]);
            rows.push([b"GRANT ", &list[..], &to, b" WITH ADMIN OPTION"].concat());
        }
    }
    Some(rows)
}

/// `ACL_PROXY_USER::print_grant`
fn proxy_grant(proxy: &AclProxyUser, account: &dyn Fn(&AuthId) -> Vec<u8>) -> Vec<u8> {
    let proxied = AuthId::new(&proxy.proxied_user[..], proxy.proxied_host.name());
    let user = AuthId::new(&proxy.user[..], proxy.host.name());
    let end: &[u8] = if proxy.with_grant { b" WITH GRANT OPTION" } else { b"" };
    [
        b"GRANT PROXY ON ",
        &account(&proxied)[..],
        b" TO ",
        &account(&user),
        end,
    ]
    .concat()
}

/// `` `a`,`b` ``: the columns of an error
pub fn quoted(name: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    append_identifier_with_backtick(&mut out, name);
    out
}

#[test]
fn lists_of_accounts() {
    assert!([&b"a,"[..], b",a", b"@h", b"a,,b"].into_iter().all(names_nobody));
    assert!(![&b""[..], b"a", b"`a,`@h , b"].into_iter().any(names_nobody));
    let ids = auth_ids_of_list(b"a, `b,c`@localhost,'d'@\"%.x\" ,");
    let all: Vec<_> = ids.iter().map(|i| String::from_utf8(i.auth_str()).unwrap()).collect();
    assert_eq!(all, ["`a`@`%`", "`b,c`@`localhost`", "`d`@`%.x`"]);
}
