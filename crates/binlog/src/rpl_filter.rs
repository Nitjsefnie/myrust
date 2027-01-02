// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_filter.cc (the filter of the binary log).

use std::sync::OnceLock;
use strings::my_charset_utf8mb3_general_ci as system_charset_info;

/// `--binlog-do-db`, `--binlog-ignore-db`
static FILTER: OnceLock<[Vec<Vec<u8>>; 2]> = OnceLock::new();

pub fn set_filters(names: [Vec<Vec<u8>>; 2]) {
    let _ = FILTER.set(names);
}

pub fn filters() -> [Vec<u8>; 2] {
    FILTER
        .get()
        .map_or_else(Default::default, |lists| lists.each_ref().map(|l| l.join(&b',')))
}

/// Without a current database a statement is logged.
#[inline]
pub fn db_ok(db: Option<&[u8]>) -> bool {
    let (Some([wanted, ignored]), Some(db)) = (FILTER.get(), db) else {
        return true;
    };
    let any_case = session::GLOBAL.lower_case_table_names.get() != 0;
    let same = |name: &Vec<u8>| name == db || any_case && system_charset_info.strcasecmp(name, db) == 0;
    if wanted.is_empty() {
        !ignored.iter().any(same)
    } else {
        wanted.iter().any(same)
    }
}
