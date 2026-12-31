// Copyright (c) 2026, the myrust contributors.

//! The statements of ddl.sql, one after the other on an empty data directory: each must end as on MySQL 9.7.4 (ddl.tsv, made by
//! tools/ddl_cases.py), with the same conditions, and leave the same descriptions of tables, but for what an engine adds to them.

use dd::sdi::{NoTablespaces, deserialize, serialize};
use dd::{DictionaryClient, *};
use query::{parse_sql, parser_options};
use session::{Severity, Thd};
use sql::sql_cmd_ddl;

/// Without the columns, parts of keys and private data of the engine, and without times and numbers.
fn without_engine(mut t: Table) -> Table {
    t.columns.retain(|c| !c.is_se_hidden());
    for c in &mut t.columns {
        c.se_private_data = Properties::default();
    }
    t.indexes.retain(|i| !i.hidden);
    for (n, i) in t.indexes.iter_mut().enumerate() {
        i.ordinal_position = n as u32 + 1;
        i.elements.retain(|e| !e.hidden);
        i.se_private_data = Properties::default();
        i.tablespace_id = TablespaceId::default();
    }
    (t.created, t.last_altered, t.last_checked_for_upgrade_version_id) = (0, 0, 0);
    (t.se_private_id, t.se_private_data) = (INVALID_OBJECT_ID, Properties::default());
    t.options.remove("explicit_tablespace");
    t
}

fn text(table: Table) -> String {
    String::from_utf8(serialize("Table", &without_engine(table), &NoTablespaces)).unwrap()
}

/// How the statement ended, and its conditions, as in the file.
fn run(thd: &mut Thd, statement: &str) -> (String, String) {
    thd.reset_for_next_command();
    thd.set_time();
    let options = parser_options(thd).unwrap();
    if let Ok((parsed, keep)) = parse_sql(thd, statement.as_bytes(), &options) {
        thd.da().reset_status();
        if !keep {
            thd.da().reset_conditions();
        }
        if sql_cmd_ddl::sql_command(&parsed.statement).is_none() {
            return ("no DDL".into(), String::new());
        }
        let text = parsed.cpp.text(statement.as_bytes()).to_vec();
        let ended = sql_cmd_ddl::execute(thd, &text, parsed.statement);
        assert_eq!(ended.is_err(), thd.da().is_error(), "{statement}");
    }
    let utf8 = |text: &[u8]| String::from_utf8_lossy(text).into_owned();
    let error = thd.da().error();
    let ended = error.map_or("OK".into(), |e| format!("{} {}", e.mysql_errno, utf8(&e.message_text)));
    let level = |severity| match severity {
        Severity::Note => "Note",
        Severity::Warning => "Warning",
        Severity::Error => "Error",
    };
    let quoted = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    let conditions: Vec<String> = thd
        .da()
        .conditions
        .iter()
        .map(|c| {
            let parts = [level(c.severity), &c.mysql_errno.to_string(), &utf8(&c.message_text)].map(quoted);
            format!("[{}]", parts.join(", "))
        })
        .collect();
    (ended, format!("[{}]", conditions.join(", ")))
}

#[test]
fn statements_end_as_on_mysql() {
    let dir = std::env::temp_dir().join(format!("myrust-ddl-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    dd::bootstrapper::init(".".as_ref(), true).unwrap();
    let mut thd = Thd::new(1);
    thd.variables.time_zone = Some(session::Str::Static("+00:00"));
    let (mut wrong, mut count) = (Vec::new(), 0);
    for line in include_str!("ddl.tsv").lines() {
        count += 1;
        let (statement, expected) = line.split_once('\t').unwrap();
        if let Some(name) = statement.strip_prefix("sdi ") {
            let (db, table) = name.split_once(' ').unwrap();
            let ours = DictionaryClient::acquire_table(&mut thd, db, table).unwrap();
            let Some(ours) = ours.map(|t| text(Table::clone(&t))) else {
                wrong.push(format!("{statement}: it is not there"));
                continue;
            };
            let theirs = text(deserialize("Table", expected.as_bytes(), &NoTablespaces).unwrap());
            if let Some(i) = ours.bytes().zip(theirs.bytes()).position(|(a, b)| a != b) {
                let near = |t: &str| {
                    let part = &t.as_bytes()[i.saturating_sub(60)..t.len().min(i + 60)];
                    String::from_utf8_lossy(part).into_owned()
                };
                wrong.push(format!(
                    "{statement}:\n  ours  {}\n  MySQL {}",
                    near(&ours),
                    near(&theirs)
                ));
            }
            continue;
        }
        let (ended, conditions) = run(&mut thd, statement);
        if format!("{ended}\t{conditions}") != expected {
            let theirs = expected.replace('\t', "\n        ");
            wrong.push(format!(
                "{statement}:\n  ours  {ended}\n        {conditions}\n  MySQL {theirs}"
            ));
        }
    }
    std::env::set_current_dir("/").unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(
        wrong.is_empty(),
        "{} of {count} differ\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}
