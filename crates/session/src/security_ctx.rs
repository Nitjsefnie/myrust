// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/auth/sql_security_ctx.h.

/// `SUPER_ACL`
pub const SUPER_ACL: u64 = 1 << 15;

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
    /// The dynamic privileges, upper case and sorted.
    pub dynamic: Vec<String>,
    /// `skip_grants`: the server itself, or `--skip-grant-tables`.
    pub skip_grants: bool,
}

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
            dynamic: Vec::new(),
            skip_grants: true,
        }
    }
}

impl SecurityContext {
    /// `check_access`: every bit of `want` is granted globally.
    pub fn check_access(&self, want: u64) -> bool {
        self.skip_grants || self.master_access & want == want
    }

    /// `has_global_grant`
    pub fn has_global_grant(&self, privilege: &str) -> bool {
        self.skip_grants || self.dynamic.binary_search_by(|p| p.as_str().cmp(privilege)).is_ok()
    }
}
