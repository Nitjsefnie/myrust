// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_filter.cc.

//! What of a source is applied: by database, by table, and under which name.

use parser::ReplicationFilter::*;
use parser::{LexString, ReplicationFilter};
use session::GLOBAL;
use session::mysqld_options::OPT;
use session::sys_vars::CellStr;
use strings::my_charset_utf8mb3_general_ci as table_alias_charset;

type Names = Vec<Vec<u8>>;

/// `Rpl_filter`
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RplFilter {
    pub do_db: Names,
    pub ignore_db: Names,
    /// `db.table`
    pub do_table: Names,
    pub ignore_table: Names,
    pub wild_do_table: Names,
    pub wild_ignore_table: Names,
    pub rewrite_db: Vec<(Vec<u8>, Vec<u8>)>,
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
        RplFilter {
            do_db: list(&OPT.replicate_do_db),
            ignore_db: list(&OPT.replicate_ignore_db),
            do_table: list(&OPT.replicate_do_table),
            ignore_table: list(&OPT.replicate_ignore_table),
            wild_do_table: list(&OPT.replicate_wild_do_table),
            wild_ignore_table: list(&OPT.replicate_wild_ignore_table),
            rewrite_db: pairs.collect(),
        }
    }

    /// `copy_global_replication_filters`: each list that the channel has not itself
    pub fn copy_global(&mut self, global: &RplFilter) {
        for (own, all) in [
            (&mut self.do_db, &global.do_db),
            (&mut self.ignore_db, &global.ignore_db),
            (&mut self.do_table, &global.do_table),
            (&mut self.ignore_table, &global.ignore_table),
            (&mut self.wild_do_table, &global.wild_do_table),
            (&mut self.wild_ignore_table, &global.wild_ignore_table),
        ] {
            if own.is_empty() {
                own.clone_from(all);
            }
        }
        if self.rewrite_db.is_empty() {
            self.rewrite_db.clone_from(&global.rewrite_db);
        }
    }

    /// CHANGE REPLICATION FILTER
    pub fn change(&mut self, filters: &[ReplicationFilter]) {
        for filter in filters {
            match filter {
                DoDb(list) => self.do_db = names(list),
                IgnoreDb(list) => self.ignore_db = names(list),
                DoTable(list) => self.do_table = names(list),
                IgnoreTable(list) => self.ignore_table = names(list),
                WildDoTable(list) => self.wild_do_table = names(list),
                WildIgnoreTable(list) => self.wild_ignore_table = names(list),
                RewriteDb(pairs) => {
                    let pair = |(from, to): &(LexString, LexString)| (folded(from), folded(to));
                    self.rewrite_db = pairs.iter().map(pair).collect();
                }
            }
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
            let wild = |list: &Names| list.iter().any(|pattern| wild_fits(&key, pattern));
            if self.do_table.contains(&key) {
                return true;
            }
            if self.ignore_table.contains(&key) {
                return false;
            }
            if wild(&self.wild_do_table) {
                return true;
            }
            if wild(&self.wild_ignore_table) {
                return false;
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
        match self.do_db.is_empty() {
            false => self.do_db.contains(&db),
            true => !self.ignore_db.contains(&db),
        }
    }

    fn db_ok_with_wild_table(&self, db: &[u8]) -> bool {
        let key = [&folded(db)[..], b"."].concat();
        let fits = |list: &Names| {
            list.iter().any(|p| {
                p.iter()
                    .position(|c| *c == b'.')
                    .is_some_and(|i| wild_fits(&key, &p[..=i]))
            })
        };
        if fits(&self.wild_do_table) {
            return true;
        }
        !fits(&self.wild_ignore_table) && self.wild_do_table.is_empty()
    }

    /// `get_rewrite_db`
    pub fn rewrite<'a>(&'a self, db: &'a [u8]) -> &'a [u8] {
        let pair = self.rewrite_db.iter().find(|(from, _)| *from == folded(db));
        pair.map_or(db, |(_, to)| to)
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
