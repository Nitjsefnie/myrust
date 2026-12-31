// Copyright (c) 2003, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/keycaches.cc.

//! Key caches with a name of their own (`--hot.key_buffer_size=1M`, `SET GLOBAL hot.key_buffer_size`): their parameters.
//! The default cache has the plain variables. The caches themselves are MyISAM's.

use std::collections::BTreeMap;
use std::sync::RwLock;

pub static KEY_CACHE_VARIABLES: [&str; 4] = [
    "key_buffer_size",
    "key_cache_block_size",
    "key_cache_division_limit",
    "key_cache_age_threshold",
];

/// By name; the values are in the order of `KEY_CACHE_VARIABLES`.
static KEY_CACHES: RwLock<BTreeMap<String, [u64; 4]>> = RwLock::new(BTreeMap::new());

pub fn key_caches() -> BTreeMap<String, [u64; 4]> {
    KEY_CACHES.read().unwrap_or_else(|e| e.into_inner()).clone()
}

/// `get_or_create_key_cache`, then sets one parameter. A new cache has no buffer, and the other values of MySQL's defaults.
pub fn set_key_cache_parameter(cache: &str, variable: usize, value: u64) {
    let mut caches = KEY_CACHES.write().unwrap_or_else(|e| e.into_inner());
    caches.entry(cache.into()).or_insert([0, 1024, 100, 300])[variable] = value;
}

/// `@@global.hot.key_buffer_size`: 0 for a cache that is not there.
pub fn key_cache_parameter(cache: &str, variable: &str) -> u64 {
    let place = KEY_CACHE_VARIABLES.iter().position(|v| *v == variable);
    let caches = KEY_CACHES.read().unwrap_or_else(|e| e.into_inner());
    place.and_then(|i| Some(caches.get(cache)?[i])).unwrap_or(0)
}
