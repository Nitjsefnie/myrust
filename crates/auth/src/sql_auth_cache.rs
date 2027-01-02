// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/auth/sql_auth_cache.h, sql/auth/sql_auth_cache.cc.

//! What the tables of accounts and privileges hold, in memory.

use crate::plugins::Plugin;
use crate::roles::Roles;
use crate::wild::{wild_case_compare, wild_compare};
use mysys::my_temporal::DatetimeVal;
use parking_lot::{RecursiveRwLock, RecursiveRwLockReadGuard, RecursiveRwLockWriteGuard, RwLock};
use session::GLOBAL;
use session::security_ctx::{AclMap, AuthId, Restrictions, SecurityContext};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use strings::my_charset_utf8mb3_general_ci as system_charset_info;

/// `enum_ip_mask_type`, in the order in which accounts are tried.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum IpMaskType {
    #[default]
    Implicit,
    Cidr,
    Subnet,
}

/// `ACL_HOST_AND_IP`: a host with wildcards, or an address with a mask. An empty one is every host.
#[derive(Clone, Debug, Default)]
pub struct AclHost {
    hostname: Vec<u8>,
    ip: u32,
    ip_mask: u32,
    ip_mask_type: IpMaskType,
}

/// `calc_ip`: the address at the start of the text, and what follows it.
fn calc_ip(text: &[u8]) -> Option<(u32, &[u8])> {
    let (mut ip, mut rest) = (0, text);
    for i in 0..4 {
        if i > 0 {
            rest = rest.strip_prefix(b".")?;
        }
        let digits = rest.iter().take_while(|c| c.is_ascii_digit()).count();
        let part: u32 = std::str::from_utf8(&rest[..digits]).ok()?.parse().ok()?;
        ip = ip << 8 | u32::from(u8::try_from(part).ok()?);
        rest = &rest[digits..];
    }
    Some((ip, rest))
}

impl AclHost {
    /// `update_hostname`
    pub fn new(host: &[u8]) -> AclHost {
        let mut new = AclHost {
            hostname: host.to_vec(),
            ..AclHost::default()
        };
        let Some((ip, rest)) = calc_ip(host) else { return new };
        let mask = match rest {
            b"" => Some((u32::MAX, IpMaskType::Implicit)),
            [b'/', mask @ ..] => {
                // The ones of a mask stand before its zeros.
                let subnet = calc_ip(mask).filter(|(m, end)| end.is_empty() && (!m).wrapping_add(1) & !m == 0);
                let bits = || std::str::from_utf8(mask).ok()?.parse().ok().filter(|b: &u32| *b <= 32);
                match subnet {
                    Some((mask, _)) => Some((mask, IpMaskType::Subnet)),
                    None => bits().map(|b| (u32::MAX.checked_shl(32 - b).unwrap_or(0), IpMaskType::Cidr)),
                }
            }
            // As MySQL: an address with a wildcard behind it keeps the number, which only its place in the order shows.
            _ => return AclHost { ip, ..new },
        };
        if let Some((ip_mask, ip_mask_type)) = mask {
            (new.ip, new.ip_mask, new.ip_mask_type) = (ip, ip_mask, ip_mask_type);
        }
        new
    }

    pub fn name(&self) -> &[u8] {
        &self.hostname
    }

    /// `check_allow_all_hosts`
    pub fn is_every_host(&self) -> bool {
        matches!(&self.hostname[..], b"" | b"%")
    }

    /// `compare_hostname`: whether a client on this host, with this address, is meant.
    pub fn compare_hostname(&self, host: &[u8], ip: &[u8]) -> bool {
        if self.ip_mask != 0
            && let Some((ip, b"")) = calc_ip(ip)
        {
            return ip & self.ip_mask == self.ip;
        }
        self.hostname.is_empty()
            || !host.is_empty() && wild_case_compare(host, &self.hostname)
            || !ip.is_empty() && wild_compare(ip, &self.hostname, false)
    }

    /// The same account: its host is compared without case.
    pub fn is(&self, host: &[u8]) -> bool {
        system_charset_info.strcasecmp(host, &self.hostname) == 0
    }

    /// The part of the address in `ACL_compare`: addresses before names, the narrower mask first.
    fn order(&self) -> (bool, IpMaskType, Reverse<u32>) {
        match self.ip {
            0 => (true, IpMaskType::Implicit, Reverse(0)),
            _ => (false, self.ip_mask_type, Reverse(self.ip_mask)),
        }
    }
}

/// `get_sort`: a text without wildcards before one with them, and the later the first of them stands the better.
pub fn get_sort(parts: &[&[u8]]) -> u64 {
    parts.iter().fold(0, |sort, part| {
        let (mut chars, mut wild_pos, mut i) = (0, 0, 0);
        while i < part.len() {
            if part[i] == b'\\' && i + 1 < part.len() {
                i += 1;
            } else if matches!(part[i], b'%' | b'_') {
                wild_pos = i as u64 + 1;
                if !(wild_pos == 1 && part == b"%") {
                    wild_pos += 1;
                }
                break;
            }
            chars = 128;
            i += 1;
        }
        (sort << 8) + if wild_pos != 0 { wild_pos.min(127) } else { chars }
    })
}

/// `Password_locked_state`: `FAILED_LOGIN_ATTEMPTS`, `PASSWORD_LOCK_TIME`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PasswordLockedState {
    /// -1: until somebody unlocks it.
    pub password_lock_time_days: i32,
    pub failed_login_attempts: u32,
    pub remaining_login_attempts: u32,
    pub daynr_locked: i64,
}

impl PasswordLockedState {
    /// `set_parameters`
    pub fn new(password_lock_time_days: i32, failed_login_attempts: u32) -> Self {
        PasswordLockedState {
            password_lock_time_days,
            failed_login_attempts,
            remaining_login_attempts: failed_login_attempts,
            daynr_locked: 0,
        }
    }

    pub fn is_active(&self) -> bool {
        self.password_lock_time_days != 0 && self.failed_login_attempts != 0
    }

    pub fn is_default(&self) -> bool {
        self.remaining_login_attempts == self.failed_login_attempts && self.daynr_locked == 0
    }

    /// `update`, after a login on the day `now_day`: for how many days the account is locked, `-1` for ever.
    pub fn update(&mut self, successful_login: bool, now_day: i64) -> Option<i64> {
        if !self.is_active() {
            return None;
        }
        if successful_login && self.daynr_locked == 0 {
            self.remaining_login_attempts = self.failed_login_attempts;
            return None;
        }
        if !successful_login && self.remaining_login_attempts > 0 {
            self.remaining_login_attempts -= 1;
        }
        if self.remaining_login_attempts != 0 {
            return None;
        }
        let days = i64::from(self.password_lock_time_days);
        if self.daynr_locked == 0 {
            self.daynr_locked = now_day;
            return Some(days);
        }
        if days < 0 {
            return Some(-1);
        }
        let left = days - (now_day - self.daynr_locked);
        if left > 0 {
            return Some(left);
        }
        self.reset();
        None
    }

    /// Forgets the failed logins.
    pub fn reset(&mut self) {
        *self = PasswordLockedState::new(self.password_lock_time_days, self.failed_login_attempts);
    }
}

/// `SSL_type` of an account: `REQUIRE`
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Require {
    #[default]
    None,
    Ssl,
    X509,
    Specified {
        cipher: Vec<u8>,
        issuer: Vec<u8>,
        subject: Vec<u8>,
    },
}

/// `USER_RESOURCES`; 0 is no limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UserResources {
    pub questions: u32,
    pub updates: u32,
    pub conn_per_hour: u32,
    pub user_conn: u32,
}

/// `ACL_USER`: a row of `mysql.user`. What is `None` goes by the system variable.
#[derive(Clone, Debug, Default)]
pub struct AclUser {
    pub user: Vec<u8>,
    pub host: AclHost,
    pub access: u64,
    pub user_resource: UserResources,
    pub require: Require,
    pub plugin: Vec<u8>,
    /// `credentials`: the password, and the one that `RETAIN CURRENT PASSWORD` kept.
    pub auth_string: Vec<u8>,
    pub second_auth_string: Vec<u8>,
    pub password_expired: bool,
    pub password_last_changed: Option<DatetimeVal>,
    pub password_lifetime: Option<u16>,
    pub account_locked: bool,
    /// Somebody has it as a role.
    pub is_role: bool,
    pub password_history_length: Option<u32>,
    pub password_reuse_interval: Option<u32>,
    pub password_require_current: Option<bool>,
    pub password_locked_state: PasswordLockedState,
    /// COMMENT and ATTRIBUTE, as SHOW CREATE USER has them
    pub metadata: Vec<u8>,
}

impl AclUser {
    pub fn id(&self) -> AuthId {
        AuthId::new(&self.user[..], self.host.name())
    }

    pub fn is(&self, id: &AuthId) -> bool {
        self.user == id.user && self.host.is(&id.host)
    }

    /// The plugin that knows its password; `None`: one that is not there.
    pub fn auth_plugin(&self) -> Option<&'static Plugin> {
        crate::plugins::find(&self.plugin)
    }
}

/// `ACL_DB`: a row of `mysql.db`.
#[derive(Clone, Debug)]
pub struct AclDb {
    pub user: Vec<u8>,
    pub host: AclHost,
    pub db: Vec<u8>,
    pub access: u64,
}

/// `ACL_PROXY_USER`: a row of `mysql.proxies_priv`.
#[derive(Clone, Debug)]
pub struct AclProxyUser {
    pub user: Vec<u8>,
    pub host: AclHost,
    pub proxied_user: Vec<u8>,
    pub proxied_host: AclHost,
    pub with_grant: bool,
}

impl AclProxyUser {
    /// `matches`: a client may be, or with `any_proxy_user` has to be, the other account.
    pub fn matches(&self, client: &SecurityContext, proxied_user: &[u8], any_proxy_user: bool) -> bool {
        let fits = |pattern: &[u8], user: &[u8]| pattern.is_empty() || wild_compare(user, pattern, true);
        self.host.compare_hostname(&client.host, &client.ip)
            && self.proxied_host.compare_hostname(&client.host, &client.ip)
            && fits(&self.user, &client.user)
            && (any_proxy_user || fits(&self.proxied_user, proxied_user))
    }

    /// `granted_on`
    pub fn granted_on(&self, id: &AuthId) -> bool {
        self.user == id.user && self.host.name() == id.host
    }

    /// `pk_equals`
    pub fn is_same(&self, other: &AclProxyUser) -> bool {
        self.user == other.user
            && self.host.name() == other.host.name()
            && self.proxied_user == other.proxied_user
            && self.proxied_host.name() == other.proxied_host.name()
    }
}

/// `GRANT_NAME`, `GRANT_TABLE`: a row of `mysql.tables_priv` with those of `mysql.columns_priv`, or one of `mysql.procs_priv`.
#[derive(Clone, Debug, Default)]
pub struct Grant {
    pub user: Vec<u8>,
    pub host: AclHost,
    pub db: Vec<u8>,
    pub name: Vec<u8>,
    pub privs: u64,
    /// Those that some column has.
    pub cols: u64,
    pub columns: BTreeMap<Vec<u8>, u64>,
}

impl Grant {
    /// `column_hash_search`: the names of columns are compared without case.
    pub fn column(&self, name: &[u8]) -> Option<u64> {
        let same = |(column, _): &(&Vec<u8>, &u64)| system_charset_info.strcasecmp(column, name) == 0;
        self.columns.iter().find(same).map(|(_, rights)| *rights)
    }

    pub fn is(&self, id: &AuthId, db: &[u8], name: &[u8]) -> bool {
        self.user == id.user && self.db == db && self.name == name && self.host.is(&id.host)
    }

    fn sort(&self) -> u64 {
        get_sort(&[self.host.name(), &self.db, &self.user])
    }
}

/// `Acl_type` of a stored program.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RoutineType {
    Function,
    Procedure,
    Library,
}

/// `column_priv_hash` and the like: the grants of a user on a name; those of several hosts lie together.
type Grants = HashMap<(Vec<u8>, Vec<u8>, Vec<u8>), Vec<Grant>>;

/// Everything that the tables of accounts hold. Whoever has it has the lock.
#[derive(Clone, Debug, Default)]
pub struct AclCaches {
    /// In the order in which a client's account is looked for.
    pub users: Vec<AclUser>,
    pub dbs: Vec<AclDb>,
    pub proxies: Vec<AclProxyUser>,
    pub tables: Grants,
    pub functions: Grants,
    pub procedures: Grants,
    pub libraries: Grants,
    pub roles: Roles,
    /// `g_dynamic_privileges_map`: with `WITH GRANT OPTION`.
    pub dynamic: BTreeMap<AuthId, BTreeMap<String, bool>>,
    /// `acl_restrictions`
    pub restrictions: BTreeMap<AuthId, Restrictions>,
}

static ACL: RecursiveRwLock<Option<AclCaches>> = RecursiveRwLock::new(None);

/// Whether there are accounts: without them (`--skip-grant-tables`) everybody may do everything.
static INITIALIZED: AtomicBool = AtomicBool::new(false);

/// `grant_version`: changes whenever a grant does.
static GRANT_VERSION: AtomicU64 = AtomicU64::new(1);

/// `Acl_cache`: the privileges of accounts with their active roles, until an account changes.
static ACL_MAPS: RwLock<Option<HashMap<(AuthId, Vec<AuthId>), Arc<AclMap>>>> = RwLock::new(None);

/// `initialized`
pub fn is_initialized() -> bool {
    INITIALIZED.load(Relaxed)
}

pub fn grant_version() -> u64 {
    GRANT_VERSION.load(Relaxed)
}

/// The accounts for somebody who asks.
pub struct AclRead(RecursiveRwLockReadGuard<'static, Option<AclCaches>>);
/// The accounts for somebody who changes them. Sessions see the change when it is given back.
pub struct AclWrite(RecursiveRwLockWriteGuard<'static, Option<AclCaches>>);

thread_local! {
    /// This thread has the accounts for writing: it would wait for itself if it asked for them again.
    static WRITES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `Acl_cache_lock_guard` in `READ_MODE`; may be taken again by who has it, but not by who changes them.
pub fn acl_read() -> Option<AclRead> {
    debug_assert!(!WRITES.get(), "the accounts are held for writing");
    let guard = ACL.read();
    guard.is_some().then_some(AclRead(guard))
}

/// `Acl_cache_lock_guard` in `WRITE_MODE`
pub fn acl_write() -> AclWrite {
    debug_assert!(!WRITES.get(), "the accounts are held for writing");
    let mut guard = ACL.write();
    WRITES.set(true);
    guard.get_or_insert_default();
    AclWrite(guard)
}

impl std::ops::Deref for AclRead {
    type Target = AclCaches;
    fn deref(&self) -> &AclCaches {
        self.0.as_ref().expect("there are accounts")
    }
}

impl std::ops::Deref for AclWrite {
    type Target = AclCaches;
    fn deref(&self) -> &AclCaches {
        self.0.as_ref().expect("there are accounts")
    }
}

impl std::ops::DerefMut for AclWrite {
    fn deref_mut(&mut self) -> &mut AclCaches {
        self.0.as_mut().expect("there are accounts")
    }
}

impl Drop for AclWrite {
    fn drop(&mut self) {
        WRITES.set(false);
        increase_version();
    }
}

/// `Acl_cache::increase_version`
pub fn increase_version() {
    GRANT_VERSION.fetch_add(1, Relaxed);
    *ACL_MAPS.write() = None;
}

/// `acl_reload`, `grant_reload`: other accounts than before. The first ones are the start of all checks.
pub fn install(mut caches: AclCaches) {
    caches.sort();
    *acl_write() = caches;
    session::security_ctx::set_global_grant_lookup(|user, host, privilege| {
        let id = AuthId::new(user, host);
        let found = acl_read().and_then(|acl| acl.dynamic.get(&id)?.get(privilege).copied());
        found.map_or((false, false), |with_grant| (true, with_grant))
    });
    INITIALIZED.store(true, Relaxed);
}

impl AclCaches {
    /// They stand in the order in which they are tried.
    pub fn sort(&mut self) {
        // `ACL_USER_compare`, `ACL_compare`
        self.users.sort_by_cached_key(|u| {
            let user = if u.host.ip != 0 {
                Reverse(u.user.clone())
            } else {
                Reverse(Vec::new())
            };
            let sort = if u.host.ip != 0 {
                0
            } else {
                get_sort(&[u.host.name(), &u.user])
            };
            (u.host.order(), user, Reverse(sort))
        });
        self.dbs
            .sort_by_cached_key(|d| (d.host.order(), Reverse(get_sort(&[d.host.name(), &d.db, &d.user]))));
        self.proxies.sort_by_cached_key(|p| {
            let sort = get_sort(&[p.host.name(), &p.user, p.proxied_host.name(), &p.proxied_user]);
            (p.host.order(), Reverse(sort))
        });
    }

    /// `acl_insert_user` and its like: something new takes its place in the order.
    pub fn insert_user(&mut self, user: AclUser) {
        self.users.push(user);
        self.sort();
    }

    pub fn insert_db(&mut self, db: AclDb) {
        self.dbs.push(db);
        self.sort();
    }

    pub fn insert_proxy(&mut self, proxy: AclProxyUser) {
        self.proxies.push(proxy);
        self.sort();
    }

    /// `find_acl_user` with `exact`
    pub fn find_user(&self, id: &AuthId) -> Option<&AclUser> {
        self.users.iter().find(|u| u.is(id))
    }

    pub fn find_user_mut(&mut self, id: &AuthId) -> Option<&mut AclUser> {
        self.users.iter_mut().find(|u| u.is(id))
    }

    /// `find_acl_user` without `exact`, and what the login does: the account of a client. An account without a name is everybody's.
    pub fn find_user_for(&self, user: &[u8], host: &[u8], ip: &[u8]) -> Option<&AclUser> {
        let fits = |u: &&AclUser| (u.user.is_empty() || u.user == user) && u.host.compare_hostname(host, ip);
        self.users.iter().find(fits)
    }

    pub fn routines(&self, kind: RoutineType) -> &Grants {
        match kind {
            RoutineType::Function => &self.functions,
            RoutineType::Procedure => &self.procedures,
            RoutineType::Library => &self.libraries,
        }
    }

    pub fn routines_mut(&mut self, kind: RoutineType) -> &mut Grants {
        match kind {
            RoutineType::Function => &mut self.functions,
            RoutineType::Procedure => &mut self.procedures,
            RoutineType::Library => &mut self.libraries,
        }
    }

    /// `acl_get`: what an account may do in a database, from `mysql.db` and from everywhere. With `db_is_pattern` the name is one that a
    /// GRANT gives.
    pub fn acl_get(&self, host: &[u8], ip: &[u8], user: &[u8], db: &[u8], db_is_pattern: bool) -> u64 {
        let db = lower_case_table_name(db);
        let partial = GLOBAL.partial_revokes.get();
        let fits = |d: &&AclDb| {
            (d.user.is_empty() || d.user == user)
                && d.host.compare_hostname(host, ip)
                && (d.db.is_empty()
                    || match partial {
                        true => db[..] == d.db[..],
                        false => wild_compare(&db, &d.db, db_is_pattern),
                    })
        };
        self.dbs.iter().find(fits).map_or(0, |d| d.access)
    }

    /// The privileges on a database that a session has by its account and its roles: `check_db_level_access`.
    pub fn db_access(&self, ctx: &SecurityContext, db: &[u8], db_is_pattern: bool) -> u64 {
        match ctx.active_roles.is_empty() {
            true => self.acl_get(&ctx.host, &ctx.ip, &ctx.priv_user, db, db_is_pattern),
            false => db_acl(ctx, db, db_is_pattern),
        }
    }

    /// `is_dynamic_privilege_registered` is `DYNAMIC_PRIVILEGES`; this one is `get_dynamic_privileges_map`.
    pub fn dynamic_of(&self, id: &AuthId) -> impl Iterator<Item = (&String, bool)> {
        self.dynamic.get(id).into_iter().flatten().map(|(p, g)| (p, *g))
    }

    /// `has_global_grant` of an account; `cumulative`: with what its roles have
    pub fn has_dynamic(&self, id: &AuthId, privilege: &str, cumulative: bool) -> bool {
        let Some(user) = self.find_user(id) else { return false };
        let id = user.id();
        if self.dynamic.get(&id).is_some_and(|all| all.contains_key(privilege)) {
            return true;
        }
        let roles: Vec<AuthId> = match cumulative {
            true => self.roles.of(&id).map(|(role, _)| role.clone()).collect(),
            false => Vec::new(),
        };
        !roles.is_empty()
            && self
                .privileges_of(&id, &roles)
                .is_some_and(|map| map.dynamic_privileges.contains_key(privilege))
    }

    /// Everybody that a proxy grant or an account names: used by the check of hosts at the login.
    pub fn allows_host(&self, host: &[u8], ip: &[u8]) -> bool {
        self.users.iter().any(|u| u.host.compare_hostname(host, ip))
    }
}

/// `lower_case_table_names`: how the names of databases and tables are kept.
pub fn lower_case_table_name(name: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    if GLOBAL.lower_case_table_names.get() == 0 {
        return name.into();
    }
    let mut name = name.to_vec();
    system_charset_info.casedn(&mut name);
    name.into()
}

/// `name_hash_search`: the grant of a client on a name, that with the best host.
pub fn grant_for<'a>(all: &'a Grants, ctx: &SecurityContext, host: &[u8], db: &[u8], name: &[u8]) -> Option<&'a Grant> {
    let key = (ctx.priv_user.clone(), db.to_vec(), name.to_vec());
    let fits = all.get(&key)?.iter().filter(|g| g.host.compare_hostname(host, &ctx.ip));
    // Of equals the first.
    fits.reduce(|best, g| if best.sort() < g.sort() { g } else { best })
}

/// The name of a stored program in the caches.
pub fn routine_name(name: &[u8]) -> Vec<u8> {
    let mut name = name.to_vec();
    system_charset_info.casedn(&mut name);
    name
}

/// `Security_context::db_acl`
pub fn db_acl(ctx: &SecurityContext, db: &[u8], use_pattern_scan: bool) -> u64 {
    let Some(map) = ctx.acl_map.as_ref().filter(|_| !db.is_empty()) else {
        return 0;
    };
    if let Some(access) = map.db_acls.get(db) {
        return ctx.filter_access(*access, db);
    }
    let partial = GLOBAL.partial_revokes.get();
    let fits = |pattern: &[u8]| match partial {
        true => system_charset_info.strcasecmp(db, pattern) == 0,
        false => wild_compare(db, pattern, use_pattern_scan),
    };
    let all = map.db_wild_acls.iter().filter(|(pattern, _)| fits(pattern));
    ctx.filter_access(all.fold(0, |access, (_, a)| access | a), db)
}

/// `get_global_acl_cache_size`: `Acl_cache_items_count`
pub fn acl_cache_items_count() -> u64 {
    ACL_MAPS.read().as_ref().map_or(0, |maps| maps.len() as u64)
}

/// `checkout_access_maps`: the roles of the session take effect.
pub fn checkout_access_maps(acl: &AclCaches, ctx: &mut SecurityContext) {
    ctx.acl_map = None;
    if ctx.active_roles.is_empty() {
        return;
    }
    let key = (ctx.priv_id(), ctx.active_roles.clone());
    let kept = ACL_MAPS.read().as_ref().and_then(|maps| maps.get(&key).cloned());
    let map = kept.unwrap_or_else(|| {
        let map = Arc::new(acl.privileges_of(&key.0, &ctx.active_roles).unwrap_or_default());
        ACL_MAPS.write().get_or_insert_default().insert(key, map.clone());
        map
    });
    ctx.master_access = map.global_acl;
    ctx.restrictions = map.restrictions.clone();
    ctx.acl_map = Some(map);
}

/// `acl_getroot`: the context of an account, for a stored program or a view of its. `None`: there is no such account.
pub fn acl_getroot(user: &[u8], host: &[u8], db: Option<&[u8]>) -> Option<SecurityContext> {
    security_context_lookup(user, host, host, db)
}

/// `security_context_lookup`: of a client whose host and address are known.
pub fn security_context_lookup(user: &[u8], host: &[u8], ip: &[u8], db: Option<&[u8]>) -> Option<SecurityContext> {
    let mut ctx = SecurityContext {
        user: user.to_vec(),
        host: host.to_vec(),
        ip: ip.to_vec(),
        ..SecurityContext::nobody()
    };
    if !is_initialized() {
        ctx.skip_grants();
        return Some(ctx);
    }
    let acl = acl_read()?;
    let found = acl
        .users
        .iter()
        .find(|u| u.user == user && u.host.compare_hostname(host, ip))?;
    (ctx.priv_user, ctx.priv_host) = (user.to_vec(), found.host.name().to_vec());
    ctx.password_expired = found.password_expired;
    acl.enter_account(&mut ctx, found);
    ctx.active_roles = acl.roles.default_roles(&found.id());
    checkout_access_maps(&acl, &mut ctx);
    ctx.current_db_access = db.map_or(0, |db| acl.db_access(&ctx, db, false));
    Some(ctx)
}

impl AclCaches {
    /// The privileges of the account itself, without roles.
    pub fn enter_account(&self, ctx: &mut SecurityContext, user: &AclUser) {
        ctx.active_roles.clear();
        ctx.acl_map = None;
        ctx.master_access = user.access;
        ctx.restrictions = self.restrictions.get(&user.id()).cloned().unwrap_or_default();
    }
}

/// The dynamic privileges that the server and its plugins define; `true`: deprecated.
pub static DYNAMIC_PRIVILEGES: RwLock<BTreeSet<String>> = RwLock::new(BTreeSet::new());

/// `is_dynamic_privilege_deprecated`
pub fn is_dynamic_privilege_deprecated(name: &str) -> bool {
    name == "FLUSH_PRIVILEGES"
}

/// `dynamic_privilege_init`
pub fn dynamic_privilege_init() {
    let names = "ROLE_ADMIN SYSTEM_VARIABLES_ADMIN BINLOG_ADMIN REPLICATION_SLAVE_ADMIN GROUP_REPLICATION_ADMIN ENCRYPTION_KEY_ADMIN \
                 CONNECTION_ADMIN XA_RECOVER_ADMIN PERSIST_RO_VARIABLES_ADMIN BACKUP_ADMIN CLONE_ADMIN RESOURCE_GROUP_ADMIN \
                 RESOURCE_GROUP_USER SESSION_VARIABLES_ADMIN BINLOG_ENCRYPTION_ADMIN SERVICE_CONNECTION_ADMIN \
                 APPLICATION_PASSWORD_ADMIN SYSTEM_USER TABLE_ENCRYPTION_ADMIN AUDIT_ADMIN TELEMETRY_LOG_ADMIN REPLICATION_APPLIER \
                 SHOW_ROUTINE CREATE_SPATIAL_REFERENCE_SYSTEM INNODB_REDO_LOG_ENABLE INNODB_REDO_LOG_ARCHIVE \
                 FLUSH_OPTIMIZER_COSTS FLUSH_STATUS FLUSH_USER_RESOURCES FLUSH_TABLES FLUSH_PRIVILEGES GROUP_REPLICATION_STREAM AUTHENTICATION_POLICY_ADMIN \
                 PASSWORDLESS_USER_ADMIN SENSITIVE_VARIABLES_OBSERVER SET_ANY_DEFINER ALLOW_NONEXISTENT_DEFINER TRANSACTION_GTID_TAG \
                 OPTIMIZE_LOCAL_TABLE MANAGE_DATA_MASKING_POLICY";
    DYNAMIC_PRIVILEGES
        .write()
        .extend(names.split_whitespace().map(String::from));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts() {
        for (host, name, ip, fits) in [
            ("", "a.b", "1.2.3.4", true),
            ("%", "", "1.2.3.4", true),
            ("localhost", "LOCALHOST", "127.0.0.1", true),
            ("1.2.3.0/255.255.255.0", "a.b", "1.2.3.4", true),
            ("1.2.3.0/255.255.255.0", "a.b", "1.2.4.4", false),
            ("1.2.0.0/16", "a.b", "1.2.4.4", true),
            ("1.2.%", "a.b", "1.2.4.4", true),
            ("%.b", "a.b", "1.2.4.4", true),
            ("%.b", "", "1.2.4.4", false),
        ] {
            let host = AclHost::new(host.as_bytes());
            assert_eq!(
                host.compare_hostname(name.as_bytes(), ip.as_bytes()),
                fits,
                "{host:?} {name} {ip}"
            );
        }
    }

    /// As MySQL sorts them: `SELECT CURRENT_USER()` for a client whom all of them fit.
    #[test]
    fn order_of_accounts() {
        let mut acl = AclCaches::default();
        for (user, host) in [
            ("", "%"),
            ("u", "%"),
            ("", "localhost"),
            ("u", "10.0.0.0/8"),
            ("u", "10.1.0.0/255.255.0.0"),
        ] {
            let (user, host) = (user.into(), AclHost::new(host.as_bytes()));
            acl.insert_user(AclUser {
                user,
                host,
                ..Default::default()
            });
        }
        let name = |ip: &str, host: &str| {
            let u = acl
                .find_user_for(b"u", host.as_bytes(), ip.as_bytes())
                .expect("an account");
            format!(
                "{}@{}",
                String::from_utf8_lossy(&u.user),
                String::from_utf8_lossy(u.host.name())
            )
        };
        assert_eq!(name("127.0.0.1", "localhost"), "@localhost");
        assert_eq!(name("10.1.2.3", ""), "u@10.0.0.0/8");
        assert_eq!(name("1.1.2.3", ""), "u@%");
    }
}
