// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/auth/sha2_password.cc.

//! What the plugins do with `mysql.user.authentication_string`.

use parking_lot::RwLock;
use session::{Reported, Thd};

/// `st_mysql_auth`
pub struct Plugin {
    pub name: &'static str,
    pub is_password: fn(&[u8]) -> bool,
    pub generate_authentication_string: fn(&mut Thd, &[u8]) -> Result<Vec<u8>, Reported>,
    pub validate_authentication_string: fn(&[u8]) -> bool,
    pub compare_password_with_hash: fn(&[u8], &[u8]) -> bool,
    /// `AUTH_FLAG_USES_INTERNAL_STORAGE`
    pub uses_internal_storage: bool,
}

static PLUGINS: RwLock<Vec<&'static Plugin>> = RwLock::new(Vec::new());

pub fn register(plugin: &'static Plugin) {
    PLUGINS.write().push(plugin);
}

/// `my_plugin_lock_by_name(MYSQL_AUTHENTICATION_PLUGIN)`
pub fn find(name: &[u8]) -> Option<&'static Plugin> {
    let plugins = PLUGINS.read();
    plugins
        .iter()
        .find(|p| p.name.as_bytes().eq_ignore_ascii_case(name))
        .copied()
}

/// What forgets a cached password, with `None` all: each cache has one.
type Forget = fn(Option<(&[u8], &[u8])>);
static FORGET: RwLock<Vec<Forget>> = RwLock::new(Vec::new());

pub fn add_forget_password(forget: Forget) {
    FORGET.write().push(forget);
}

pub fn forget_password(account: Option<(&[u8], &[u8])>) {
    for forget in FORGET.read().iter() {
        forget(account);
    }
}
