// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_filter.cc (the filter of the binary log).

//! `--binlog-do-db` and `--binlog-ignore-db`.

use session::mysqld_options::OPT;
use std::sync::LazyLock;

/// The names that an option has collected, one for each time it was given
fn list(option: &session::sys_vars::CellStr) -> Vec<Vec<u8>> {
    let text = option.get();
    let names = text.as_deref().unwrap_or_default().split(|c| *c == b',');
    names.filter(|n| !n.is_empty()).map(<[u8]>::to_vec).collect()
}

static DO_DB: LazyLock<Vec<Vec<u8>>> = LazyLock::new(|| list(&OPT.binlog_do_db));
static IGNORE_DB: LazyLock<Vec<Vec<u8>>> = LazyLock::new(|| list(&OPT.binlog_ignore_db));

/// `get_do_db`, `get_ignore_db`: as SHOW BINARY LOG STATUS has them
pub fn filters() -> [Vec<u8>; 2] {
    [DO_DB.join(&b','), IGNORE_DB.join(&b',')]
}

/// `db_ok`. Without a current database a statement is logged.
pub fn db_ok(db: Option<&[u8]>) -> bool {
    let (wanted, ignored) = (&*DO_DB, &*IGNORE_DB);
    let Some(db) = db else { return true };
    let is = |list: &Vec<Vec<u8>>| list.iter().any(|name| name == db);
    if !wanted.is_empty() {
        is(wanted)
    } else {
        ignored.is_empty() || !is(ignored)
    }
}
