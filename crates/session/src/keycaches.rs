// Copyright (c) 2003, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/keycaches.cc.

//! Key caches with a name of their own (`--hot.key_buffer_size=1M`, `SET GLOBAL hot.key_buffer_size`): their parameters.
//! The default cache has the plain variables. The caches themselves are MyISAM's.

use std::collections::BTreeMap;
use std::sync::{OnceLock, RwLock};

pub static KEY_CACHE_VARIABLES: [&str; 4] = [
    "key_buffer_size",
    "key_cache_block_size",
    "key_cache_division_limit",
    "key_cache_age_threshold",
];

/// `default_key_cache_base`: the name of the one that the plain variables are about.
pub const DEFAULT_KEY_CACHE: &str = "default";

#[derive(Clone, Copy, Debug)]
struct Params {
    /// In the order of `KEY_CACHE_VARIABLES`.
    values: [u64; 4],
    /// `key_cache_inited`: it has had a buffer.
    is_inited: bool,
}

static KEY_CACHES: RwLock<BTreeMap<String, Params>> = RwLock::new(BTreeMap::new());
static ON_CHANGE: OnceLock<fn(&str)> = OnceLock::new();

/// Who has the caches hears here which one has changed.
pub fn on_change(f: fn(&str)) {
    let _ = ON_CHANGE.set(f);
}

pub fn changed(cache: &str) {
    if let Some(f) = ON_CHANGE.get() {
        f(cache);
    }
}

/// `get_key_cache`, for a statement that wants to use the cache
pub fn is_key_cache(cache: &str) -> bool {
    let caches = KEY_CACHES.read().unwrap_or_else(|e| e.into_inner());
    cache == DEFAULT_KEY_CACHE || caches.get(cache).is_some_and(|c| c.is_inited)
}

/// `get_or_create_key_cache`, then sets one parameter. A new cache has no buffer, and the other values of MySQL's defaults.
pub fn set_key_cache_parameter(cache: &str, variable: usize, value: u64) {
    let mut caches = KEY_CACHES.write().unwrap_or_else(|e| e.into_inner());
    if value == 0 && !caches.contains_key(cache) {
        return;
    }
    let new = Params {
        values: [0, 1024, 100, 300],
        is_inited: false,
    };
    let params = caches.entry(cache.into()).or_insert(new);
    params.values[variable] = value;
    params.is_inited |= variable == 0;
    drop(caches);
    changed(cache);
}

/// `@@global.hot.key_buffer_size`: 0 for a cache that is not there.
pub fn key_cache_parameter(cache: &str, variable: &str) -> u64 {
    let place = KEY_CACHE_VARIABLES.iter().position(|v| *v == variable);
    let caches = KEY_CACHES.read().unwrap_or_else(|e| e.into_inner());
    place.and_then(|i| Some(caches.get(cache)?.values[i])).unwrap_or(0)
}
