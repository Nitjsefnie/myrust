// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_filter.cc.

//! What of a source is applied: by database, by table, and under which name.

use parser::ReplicationFilter::*;
use parser::{LexString, ReplicationFilter};
use session::mysqld_options::OPT;
use session::sys_vars::CellStr;
use session::{GLOBAL, my_micro_time};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use strings::my_charset_utf8mb3_general_ci as table_alias_charset;

type Names = Vec<Vec<u8>>;

/// `enum_configured_by`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConfiguredBy {
    #[default]
    StartupOptions,
    ChangeReplicationFilter,
    StartupOptionsForChannel,
    ChangeReplicationFilterForChannel,
}

impl ConfiguredBy {
    pub fn name(self) -> &'static str {
        match self {
            ConfiguredBy::StartupOptions => "STARTUP_OPTIONS",
            ConfiguredBy::ChangeReplicationFilter => "CHANGE_REPLICATION_FILTER",
            ConfiguredBy::StartupOptionsForChannel => "STARTUP_OPTIONS_FOR_CHANNEL",
            ConfiguredBy::ChangeReplicationFilterForChannel => "CHANGE_REPLICATION_FILTER_FOR_CHANNEL",
        }
    }
}

/// `Rpl_filter_statistics`. The threads that apply work with a copy of the filter and count in the same place.
#[derive(Clone, Debug, Default)]
pub struct Statistics {
    pub configured_by: ConfiguredBy,
    /// Microseconds since 1970; 0 for a rule that was never given
    pub active_since: u64,
    counter: Arc<AtomicU64>,
}

impl Statistics {
    fn set_all(&mut self, configured_by: ConfiguredBy) {
        *self = Statistics {
            configured_by,
            active_since: my_micro_time(),
            counter: Arc::default(),
        };
    }

    fn increase(&self) {
        self.counter.fetch_add(1, Relaxed);
    }

    pub fn counter(&self) -> u64 {
        self.counter.load(Relaxed)
    }
}

/// The places of `RplFilter::statistics`
pub const DO_DB: usize = 0;
pub const IGNORE_DB: usize = 1;
pub const DO_TABLE: usize = 2;
pub const IGNORE_TABLE: usize = 3;
pub const WILD_DO_TABLE: usize = 4;
pub const WILD_IGNORE_TABLE: usize = 5;
pub const REWRITE_DB: usize = 6;

/// `Rpl_filter`
#[derive(Clone, Debug, Default)]
pub struct RplFilter {
    pub do_db: Names,
    pub ignore_db: Names,
    /// `db.table`
    pub do_table: Names,
    pub ignore_table: Names,
    pub wild_do_table: Names,
    pub wild_ignore_table: Names,
    pub rewrite_db: Vec<(Vec<u8>, Vec<u8>)>,
    pub statistics: [Statistics; 7],
}

/// What the options have given to a channel: an option with `channel:` before its value is for that one only.
fn options_for<'a>(text: &'a [u8], channel: Option<&'a str>) -> impl Iterator<Item = &'a [u8]> {
    let values = text.split(|c| *c == 0).filter(|v| !v.is_empty());
    values.filter_map(move |value| match value.iter().position(|c| *c == b':') {
        Some(i) => (channel.map(str::as_bytes) == Some(&value[..i])).then(|| &value[i + 1..]),
        None => channel.is_none().then_some(value),
    })
}

fn folded(name: &[u8]) -> Vec<u8> {
    match GLOBAL.lower_case_table_names.get() {
        0 => name.to_vec(),
        _ => name.to_ascii_lowercase(),
    }
}

/// A list with a name twice has it once.
fn names<T: std::ops::Deref<Target = [u8]>>(list: &[T]) -> Names {
    let mut names = Names::new();
    for name in list {
        let name = folded(name);
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

impl RplFilter {
    /// The global filter, or with a name what is for one channel only
    pub fn from_options(channel: Option<&str>) -> RplFilter {
        let list = |option: &CellStr| -> Names {
            let text = option.get();
            let text = text.as_deref().unwrap_or_default();
            names(&options_for(text, channel).collect::<Vec<_>>())
        };
        let pairs = list(&OPT.replicate_rewrite_db);
        let pairs = pairs.iter().filter_map(|pair| {
            let at = pair.windows(2).position(|w| w == b"->")?;
            Some((pair[..at].trim_ascii().to_vec(), pair[at + 2..].trim_ascii().to_vec()))
        });
        let mut filter = RplFilter {
            do_db: list(&OPT.replicate_do_db),
            ignore_db: list(&OPT.replicate_ignore_db),
            do_table: list(&OPT.replicate_do_table),
            ignore_table: list(&OPT.replicate_ignore_table),
            wild_do_table: list(&OPT.replicate_wild_do_table),
            wild_ignore_table: list(&OPT.replicate_wild_ignore_table),
            rewrite_db: pairs.collect(),
            statistics: Default::default(),
        };
        let by = match channel {
            None => ConfiguredBy::StartupOptions,
            Some(_) => ConfiguredBy::StartupOptionsForChannel,
        };
        for i in 0..REWRITE_DB {
            if !filter.list(i).is_empty() {
                filter.statistics[i].set_all(by);
            }
        }
        if !filter.rewrite_db.is_empty() {
            filter.statistics[REWRITE_DB].set_all(by);
        }
        filter
    }

    /// The names of each rule but `REWRITE_DB`
    pub fn list(&self, rule: usize) -> &Names {
        match rule {
            DO_DB => &self.do_db,
            IGNORE_DB => &self.ignore_db,
            DO_TABLE => &self.do_table,
            IGNORE_TABLE => &self.ignore_table,
            WILD_DO_TABLE => &self.wild_do_table,
            _ => &self.wild_ignore_table,
        }
    }

    /// `copy_global_replication_filters`: each list that the channel has not itself
    pub fn copy_global(&mut self, global: &RplFilter) {
        for (i, own, all) in [
            (DO_DB, &mut self.do_db, &global.do_db),
            (IGNORE_DB, &mut self.ignore_db, &global.ignore_db),
            (DO_TABLE, &mut self.do_table, &global.do_table),
            (IGNORE_TABLE, &mut self.ignore_table, &global.ignore_table),
            (WILD_DO_TABLE, &mut self.wild_do_table, &global.wild_do_table),
            (
                WILD_IGNORE_TABLE,
                &mut self.wild_ignore_table,
                &global.wild_ignore_table,
            ),
        ] {
            if own.is_empty() && !all.is_empty() {
                own.clone_from(all);
                self.statistics[i].set_all(global.statistics[i].configured_by);
            }
        }
        if self.rewrite_db.is_empty() && !global.rewrite_db.is_empty() {
            self.rewrite_db.clone_from(&global.rewrite_db);
            self.statistics[REWRITE_DB].set_all(global.statistics[REWRITE_DB].configured_by);
        }
    }

    /// CHANGE REPLICATION FILTER
    pub fn change(&mut self, filters: &[ReplicationFilter], by: ConfiguredBy) {
        for filter in filters {
            let (rule, to, list) = match filter {
                DoDb(list) => (DO_DB, &mut self.do_db, list),
                IgnoreDb(list) => (IGNORE_DB, &mut self.ignore_db, list),
                DoTable(list) => (DO_TABLE, &mut self.do_table, list),
                IgnoreTable(list) => (IGNORE_TABLE, &mut self.ignore_table, list),
                WildDoTable(list) => (WILD_DO_TABLE, &mut self.wild_do_table, list),
                WildIgnoreTable(list) => (WILD_IGNORE_TABLE, &mut self.wild_ignore_table, list),
                RewriteDb(pairs) => {
                    let pair = |(from, to): &(LexString, LexString)| (folded(from), folded(to));
                    self.rewrite_db = pairs.iter().map(pair).collect();
                    self.statistics[REWRITE_DB].set_all(by);
                    continue;
                }
            };
            *to = names(list);
            self.statistics[rule].set_all(by);
        }
    }

    /// `is_on`: a rule speaks of tables.
    pub fn is_on(&self) -> bool {
        [
            &self.do_table,
            &self.ignore_table,
            &self.wild_do_table,
            &self.wild_ignore_table,
        ]
        .iter()
        .any(|list| !list.is_empty())
    }

    /// `tables_ok`: whether a statement that changes these tables is applied
    pub fn tables_ok(&self, tables: &[(&[u8], &[u8])]) -> bool {
        for (db, table) in tables {
            let key = [folded(db), folded(table)].join(&b'.');
            let fits = |rule: &usize| match *rule {
                DO_TABLE | IGNORE_TABLE => self.list(*rule).contains(&key),
                _ => self.list(*rule).iter().any(|pattern| wild_fits(&key, pattern)),
            };
            let mut rules = [DO_TABLE, IGNORE_TABLE, WILD_DO_TABLE, WILD_IGNORE_TABLE].into_iter();
            if let Some(rule) = rules.find(fits) {
                self.statistics[rule].increase();
                return rule == DO_TABLE || rule == WILD_DO_TABLE;
            }
        }
        !tables.is_empty() && self.do_table.is_empty() && self.wild_do_table.is_empty()
    }

    /// `db_ok`, and with `of_database`, for CREATE, ALTER and DROP DATABASE, `db_ok_with_wild_table`
    pub fn db_ok(&self, db: Option<&[u8]>, of_database: bool) -> bool {
        if self.do_db.is_empty() && self.ignore_db.is_empty() {
            return !of_database || db.is_none_or(|db| self.db_ok_with_wild_table(db));
        }
        let Some(db) = db.filter(|db| !db.is_empty()) else {
            return true;
        };
        let db = folded(db);
        let rule = if self.do_db.is_empty() { IGNORE_DB } else { DO_DB };
        let found = self.list(rule).contains(&db);
        if found {
            self.statistics[rule].increase();
        }
        found == (rule == DO_DB)
    }

    fn db_ok_with_wild_table(&self, db: &[u8]) -> bool {
        let key = [&folded(db)[..], b"."].concat();
        let fits = |rule: &usize| {
            self.list(*rule).iter().any(|p| {
                p.iter()
                    .position(|c| *c == b'.')
                    .is_some_and(|i| wild_fits(&key, &p[..=i]))
            })
        };
        if let Some(rule) = [WILD_DO_TABLE, WILD_IGNORE_TABLE].into_iter().find(fits) {
            self.statistics[rule].increase();
            return rule == WILD_DO_TABLE;
        }
        self.wild_do_table.is_empty()
    }

    /// `get_rewrite_db`
    pub fn rewrite<'a>(&'a self, db: &'a [u8]) -> &'a [u8] {
        let pair = self.rewrite_db.iter().find(|(from, _)| *from == folded(db));
        pair.map_or(db, |(_, to)| {
            self.statistics[REWRITE_DB].increase();
            to
        })
    }

    /// The pairs as SHOW REPLICA STATUS has them
    pub fn rewrite_text(&self) -> Vec<u8> {
        let pairs = self.rewrite_db.iter();
        let pairs = pairs.map(|(from, to)| [b"(", &from[..], b",", to, b")"].concat());
        pairs.collect::<Vec<_>>().join(&b","[..])
    }
}

impl sql::rpl_replica::Filter for RplFilter {
    fn db_ok(&self, db: &[u8], of_database: bool) -> bool {
        self.db_ok(Some(db), of_database)
    }
    fn tables_ok(&self, tables: &[(Vec<u8>, Vec<u8>)]) -> Option<bool> {
        let tables: Vec<_> = tables.iter().map(|(db, table)| (&db[..], &table[..])).collect();
        self.is_on().then(|| self.tables_ok(&tables))
    }
}

fn wild_fits(name: &[u8], pattern: &[u8]) -> bool {
    table_alias_charset.wildcmp(name, pattern, b'\\'.into(), b'_'.into(), b'%'.into()) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(names: &[&str]) -> Names {
        names.iter().map(|n| n.as_bytes().to_vec()).collect()
    }

    #[test]
    fn rules_of_tables_and_databases() {
        let none = RplFilter::default();
        assert!(none.tables_ok(&[(b"a", b"t")]) && none.db_ok(None, true) && !none.is_on());
        let wild = RplFilter {
            wild_do_table: list(&["do_db%.%"]),
            ignore_table: list(&["do_db1.t2"]),
            ..RplFilter::default()
        };
        assert!(wild.tables_ok(&[(b"do_db1", b"t1")]));
        assert!(!wild.tables_ok(&[(b"do_db1", b"t2")]));
        assert!(!wild.tables_ok(&[(b"other", b"t1")]));
        assert!(wild.db_ok(Some(b"do_db7"), true) && !wild.db_ok(Some(b"x"), true) && wild.db_ok(Some(b"x"), false));
        let db = RplFilter {
            ignore_db: list(&["mysql"]),
            rewrite_db: vec![(b"a".to_vec(), b"b".to_vec())],
            ..RplFilter::default()
        };
        assert!(!db.db_ok(Some(b"mysql"), false) && db.db_ok(Some(b"test"), false) && db.db_ok(None, false));
        assert_eq!((db.rewrite(b"a"), db.rewrite(b"c")), (&b"b"[..], &b"c"[..]));
        assert_eq!(db.rewrite_text(), b"(a,b)");
        assert_eq!(
            options_for(b"db1\0ch:db2\0ch2:db3", Some("ch")).collect::<Vec<_>>(),
            [b"db2"]
        );
    }
}
