// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/myisam.

#![allow(
    dead_code,
    reason = "CHECK, REPAIR, CACHE INDEX and full-text search will use the rest"
)]

mod ft_update;
mod ha_myisam;
mod mf_keycache;
mod mi_check;
mod mi_create;
mod mi_delete;
mod mi_dynrec;
mod mi_extra;
mod mi_key;
mod mi_locking;
mod mi_open;
mod mi_page;
mod mi_range;
mod mi_rkey;
mod mi_search;
mod mi_statrec;
mod mi_update;
mod mi_write;
mod my_compare;
mod myisamdef;
mod rt_index;
mod sort;

pub use ha_myisam::{HaMyisam, MyisamHton};
pub use mf_keycache::{KeyCache, KeyCacheStatus, dflt_key_cache, key_cache};
