// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/auth/sql_security_ctx.h, sql/auth/sql_security_ctx.cc, sql/auth/auth_common.cc (Auth_id),
// sql/auth/sql_auth_cache.h (Acl_map).

pub use crate::auth_acls::SUPER_ACL;
use crate::auth_acls::{DB_ACLS, NO_ACCESS};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

/// `append_identifier_with_backtick`
pub fn append_identifier_with_backtick(out: &mut Vec<u8>, name: &[u8]) {
    out.push(b'`');
    for &c in name {
        out.push(c);
        if c == b'`' {
            out.push(c);
        }
    }
    out.push(b'`');
}

/// `Auth_id`, `Role_id`: an account, be it used as a user or as a role.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AuthId {
    pub user: Vec<u8>,
    pub host: Vec<u8>,
}

impl AuthId {
    pub fn new(user: impl Into<Vec<u8>>, host: impl Into<Vec<u8>>) -> AuthId {
        AuthId {
            user: user.into(),
            host: host.into(),
        }
    }

    /// `auth_str`: `` `user`@`host` ``
    pub fn auth_str(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.user.len() + self.host.len() + 5);
        append_identifier_with_backtick(&mut out, &self.user);
        out.push(b'@');
        append_identifier_with_backtick(&mut out, &self.host);
        out
    }
}

/// The key of a table or a stored program in an [`AclMap`]: `` `db`.`name` ``, which is the order of SHOW GRANTS.
pub fn qualified_name(db: &[u8], name: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(db.len() + name.len() + 5);
    append_identifier_with_backtick(&mut out, db);
    out.push(b'.');
    append_identifier_with_backtick(&mut out, name);
    out
}

/// `Grant_table_aggregate`
#[derive(Clone, Debug, Default)]
pub struct GrantTableAggregate {
    pub table_access: u64,
    pub cols: u64,
    pub columns: BTreeMap<Vec<u8>, u64>,
}

/// `DB_restrictions`: what `REVOKE ... ON db.*` takes away from a global privilege, by database.
pub type Restrictions = BTreeMap<Vec<u8>, u64>;

/// `Acl_map`: everything that an account and its active roles may do together.
#[derive(Clone, Debug, Default)]
pub struct AclMap {
    pub global_acl: u64,
    pub db_acls: BTreeMap<Vec<u8>, u64>,
    /// Those whose name has a wildcard.
    pub db_wild_acls: BTreeMap<Vec<u8>, u64>,
    pub table_acls: BTreeMap<Vec<u8>, GrantTableAggregate>,
    pub sp_acls: BTreeMap<Vec<u8>, u64>,
    pub func_acls: BTreeMap<Vec<u8>, u64>,
    pub lib_acls: BTreeMap<Vec<u8>, u64>,
    /// The roles that may be granted on, as `AuthId::auth_str` has them.
    pub with_admin_acls: BTreeSet<Vec<u8>>,
    /// With `WITH GRANT OPTION`.
    pub dynamic_privileges: BTreeMap<String, bool>,
    pub restrictions: Restrictions,
}

/// Looks a dynamic privilege of an account without active roles up: a crate above has the accounts. GRANT and REVOKE change it for sessions
/// that are there already. The second value is the grant option.
type GlobalGrant = fn(user: &[u8], host: &[u8], privilege: &str) -> (bool, bool);
static GLOBAL_GRANT: OnceLock<GlobalGrant> = OnceLock::new();

pub fn set_global_grant_lookup(lookup: GlobalGrant) {
    let _ = GLOBAL_GRANT.set(lookup);
}

/// `Security_context`: who the session is and what it may do. The accounts are a higher crate's, which fills this in.
#[derive(Clone, Debug)]
pub struct SecurityContext {
    /// As the client named itself.
    pub user: Vec<u8>,
    pub host: Vec<u8>,
    pub ip: Vec<u8>,
    /// The account the session runs as.
    pub priv_user: Vec<u8>,
    pub priv_host: Vec<u8>,
    pub proxy_user: Vec<u8>,
    pub external_user: Vec<u8>,
    /// The global privileges, as `…_ACL` bits.
    pub master_access: u64,
    /// `m_db_access`: those on the current database.
    pub current_db_access: u64,
    pub active_roles: Vec<AuthId>,
    /// Only with active roles.
    pub acl_map: Option<Arc<AclMap>>,
    pub restrictions: Restrictions,
    pub password_expired: bool,
    /// `thd->password`: the client gave one, which errors tell.
    pub password_used: bool,
    /// `skip_grants`: the server itself, or `--skip-grant-tables`.
    pub skip_grants: bool,
}

pub(crate) const SKIP_GRANTS_HOST: &[u8] = b"skip-grants host";

/// The server's own threads may do everything.
impl Default for SecurityContext {
    fn default() -> Self {
        SecurityContext {
            user: Vec::new(),
            host: Vec::new(),
            ip: Vec::new(),
            priv_user: Vec::new(),
            priv_host: Vec::new(),
            proxy_user: Vec::new(),
            external_user: Vec::new(),
            master_access: u64::MAX,
            current_db_access: NO_ACCESS,
            active_roles: Vec::new(),
            acl_map: None,
            restrictions: Restrictions::new(),
            password_expired: false,
            password_used: false,
            skip_grants: true,
        }
    }
}

impl SecurityContext {
    /// The context of nobody: it may do nothing.
    pub fn nobody() -> Self {
        SecurityContext {
            master_access: 0,
            skip_grants: false,
            ..SecurityContext::default()
        }
    }

    /// `skip_grants`: without accounts (`--skip-grant-tables`) everybody may do everything.
    pub fn skip_grants(&mut self) {
        self.skip_grants = true;
        self.master_access = crate::auth_acls::ALL_ACCESS;
        self.priv_user = b"skip-grants user".to_vec();
        self.priv_host = SKIP_GRANTS_HOST.to_vec();
    }

    /// `check_access`: every bit of `want` is granted globally.
    pub fn check_access(&self, want: u64) -> bool {
        self.skip_grants || self.master_access & want == want
    }

    /// `check_access` with a database, on which a global privilege may have been revoked.
    pub fn check_access_on(&self, want: u64, db: &[u8]) -> bool {
        self.skip_grants || self.master_access_on(db) & want == want
    }

    /// `master_access`
    pub fn master_access_on(&self, db: &[u8]) -> u64 {
        self.filter_access(self.master_access, db)
    }

    /// `filter_access`
    pub fn filter_access(&self, access: u64, db: &[u8]) -> u64 {
        access & !self.restrictions.get(db).map_or(0, |r| r & DB_ACLS)
    }

    /// `has_global_grant`
    pub fn has_global_grant(&self, privilege: &str) -> bool {
        self.global_grant(privilege).0
    }

    /// `has_global_grant`: whether the dynamic privilege is there, and whether it may be granted on.
    pub fn global_grant(&self, privilege: &str) -> (bool, bool) {
        if self.skip_grants {
            return (true, true);
        }
        if let Some(map) = &self.acl_map {
            let with_grant = map.dynamic_privileges.get(privilege);
            return with_grant.map_or((false, false), |g| (true, *g));
        }
        GLOBAL_GRANT.get().map_or((false, false), |lookup| {
            lookup(&self.priv_user, &self.priv_host, privilege)
        })
    }

    /// `host_or_ip`: the name of the client's machine, or its address where the name is not known. Empty after `skip_grants`.
    pub fn host_or_ip(&self) -> &[u8] {
        if self.priv_host == SKIP_GRANTS_HOST {
            return b"";
        }
        if self.host.is_empty() { &self.ip } else { &self.host }
    }

    /// The account that the session runs as.
    pub fn priv_id(&self) -> AuthId {
        AuthId::new(&self.priv_user[..], &self.priv_host[..])
    }

    /// `has_with_admin_acl`
    pub fn has_with_admin_acl(&self, role: &AuthId) -> bool {
        let map = self.acl_map.as_ref();
        map.is_some_and(|map| map.with_admin_acls.contains(&role.auth_str()))
    }

    /// `table_and_column_acls`
    pub fn table_and_column_acls(&self, db: &[u8], table: &[u8]) -> Option<&GrantTableAggregate> {
        self.acl_map.as_ref()?.table_acls.get(&qualified_name(db, table))
    }
}
