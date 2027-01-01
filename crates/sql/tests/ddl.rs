// Copyright (c) 2026, the myrust contributors.

//! The statements of ddl.sql, one after the other on an empty data directory: each must end as on MySQL 9.7.4 (ddl.tsv, made by
//! tools/ddl_cases.py), with the same conditions, and leave the same descriptions of tables, but for what an engine adds to them.

use dd::sdi::{NoTablespaces, deserialize, serialize};
use dd::{DictionaryClient, INVALID_OBJECT_ID, Properties, Table, TablespaceId};
use errors::HaError;
use handler::*;
use query::{parse_sql, parser_options};
use session::sys_vars::Value;
use session::system_variables::find_definition;
use session::{Severity, Thd};
use sql::mdl::{MdlContext, MdlType, metadata_locks};
use sql::sql_base::{OpenedTable, cached_tables, close_table, open_table};
use sql::sql_cmd_ddl;
use sql::table::TableName;
use std::any::Any;
use std::sync::Arc;

/// The engine as the server asks it while a table is made. It keeps nothing.
#[derive(Debug)]
struct Innodb;

struct NoRows(HaStatistics);

impl Handler for NoRows {
    fn table_type(&self) -> &'static str {
        "InnoDB"
    }
    fn table_flags(&self, _: &Thd) -> TableFlags {
        HA_PRIMARY_KEY_IN_READ_INDEX
            | HA_NULL_IN_KEY
            | HA_CAN_INDEX_BLOBS
            | HA_CAN_GEOMETRY
            | HA_CAN_FULLTEXT
            | HA_CAN_RTREEKEYS
            | HA_BINLOG_ROW_CAPABLE
            | HA_GENERATED_COLUMNS
            | HA_CAN_INDEX_VIRTUAL_GENERATED_COLUMN
            | HA_DESCENDING_INDEX
            | HA_SUPPORTS_DEFAULT_EXPRESSION
            | HA_MULTI_VALUED_KEY_SUPPORT
    }
    fn index_flags(&self, share: &TableShare, idx: u32, _: u32, _: bool) -> IndexFlags {
        if share.keys[idx as usize].algorithm == KeyAlgorithm::Fulltext {
            return 0;
        }
        HA_READ_NEXT | HA_READ_PREV | HA_READ_ORDER | HA_READ_RANGE | HA_KEYREAD_ONLY
    }
    fn max_supported_keys(&self) -> u32 {
        64
    }
    fn max_supported_key_length(&self) -> u32 {
        3500
    }
    fn max_supported_key_part_length(&self, info: &HaCreateInfo) -> u32 {
        match info.row_type {
            RowType::Compact | RowType::Redundant => 767,
            _ => 3072,
        }
    }
    fn get_default_index_algorithm(&self) -> KeyAlgorithm {
        KeyAlgorithm::Btree
    }
    fn is_index_algorithm_supported(&self, algorithm: KeyAlgorithm) -> bool {
        matches!(
            algorithm,
            KeyAlgorithm::Btree | KeyAlgorithm::Rtree | KeyAlgorithm::Fulltext
        )
    }
    fn get_real_row_type(&self, info: &HaCreateInfo) -> RowType {
        match info.row_type {
            RowType::Redundant | RowType::Compact | RowType::Compressed => info.row_type,
            _ if info.key_block_size != 0 => RowType::Compressed,
            _ => RowType::Dynamic,
        }
    }
    fn ref_length(&self) -> u32 {
        6
    }
    fn open(&mut self, _: &mut HaContext, _: &str, _: u32) -> HaResult<()> {
        Ok(())
    }
    fn close(&mut self) -> HaResult<()> {
        Ok(())
    }
    fn rnd_init(&mut self, _: &mut HaContext, _: bool) -> HaResult<()> {
        Ok(())
    }
    fn rnd_next(&mut self, _: &mut HaContext, _: &mut Record) -> HaResult<()> {
        Err(HaError::END_OF_FILE)
    }
    fn rnd_pos(&mut self, _: &mut HaContext, _: &mut Record, _: &[u8]) -> HaResult<()> {
        Err(HaError::UNSUPPORTED)
    }
    fn position(&mut self, _: &TableShare, _: &Record, _: &mut Vec<u8>) {}
    fn info(&mut self, _: &mut HaContext, _: u32) -> HaResult<()> {
        Ok(())
    }
    fn stats(&self) -> &HaStatistics {
        &self.0
    }
}

impl Handlerton for Innodb {
    fn name(&self) -> &'static str {
        "InnoDB"
    }
    fn comment(&self) -> &'static str {
        ""
    }
    fn can_partition(&self) -> bool {
        true
    }
    fn db_type(&self) -> u8 {
        12
    }
    fn flags(&self) -> u32 {
        HTON_SUPPORTS_EXTENDED_KEYS
            | HTON_SUPPORTS_FOREIGN_KEYS
            | HTON_SUPPORTS_ATOMIC_DDL
            | HTON_CAN_RECREATE
            | HTON_SUPPORTS_SECONDARY_ENGINE
            | HTON_SUPPORTS_TABLE_ENCRYPTION
            | HTON_SUPPORTS_GENERATED_INVISIBLE_PK
    }
    fn create_handler(&self, _: bool) -> Box<dyn Handler> {
        Box::new(NoRows(HaStatistics::default()))
    }
    fn create_table(
        &self,
        _: &mut Thd,
        _: &str,
        _: &Arc<TableShare>,
        _: &HaCreateInfo,
        _: &mut dyn Any,
    ) -> HaResult<()> {
        Ok(())
    }
    fn delete_table(&self, _: &mut Thd, _: &str, _: &dyn Any) -> HaResult<()> {
        Ok(())
    }
    fn rename_table(&self, _: &mut Thd, _: &str, _: &str, _: &dyn Any, _: &mut dyn Any) -> HaResult<()> {
        Ok(())
    }
}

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
        let ended = sql_cmd_ddl::execute(thd, &text, parsed.statement, Default::default());
        // `mysql_execute_command` does this at the end of a statement.
        MdlContext::release_transactional_locks(thd);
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
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("ddl");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    sql::handler::ha_initialize_handlerton(Arc::new(Innodb));
    sql::handler::ha_initialize_handlerton(Arc::new(temptable::TemptableHton));
    dd::bootstrapper::init_files(".".as_ref()).unwrap();
    let mut thd = Thd::new(1);
    (thd.security_ctx.priv_user, thd.security_ctx.priv_host) = (b"root".to_vec(), b"localhost".to_vec());
    thd.variables.time_zone = Some(session::Str::Static("+00:00"));
    let (mut wrong, mut count) = (Vec::new(), 0);
    for line in include_str!("ddl.tsv").lines() {
        count += 1;
        let (statement, expected) = line.split_once('\t').unwrap();
        if let Some(name) = statement.strip_prefix("sdi ") {
            let (db, table) = name.split_once(' ').unwrap();
            // What was stored: in the cache the constraints are sorted.
            dd::cache::dictionary().reset_cache();
            let ours = DictionaryClient::acquire_table(&mut thd, db, table).unwrap();
            let Some(ours) = ours.map(|t| text(Table::clone(&t))) else {
                if expected != "not there" {
                    wrong.push(format!("{statement}: it is not there"));
                }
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
        if let Some((name, value)) = statement.strip_prefix("SET ").and_then(|s| s.split_once(" = ")) {
            let var = find_definition(name).unwrap();
            let value = match value {
                "DEFAULT" => var.compiled_default(),
                "''" => Value::Uint(0),
                number => Value::Uint(number.parse().unwrap()),
            };
            var.store_in(&mut thd.variables, &value);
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
    tables_are_shared_and_locked(&mut thd);
    std::env::set_current_dir("/").unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(
        wrong.is_empty(),
        "{} of {count} differ\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// A table is opened once for two statements, and DROP TABLE waits for the transaction that reads it.
fn tables_are_shared_and_locked(thd: &mut Thd) {
    for statement in [
        "CREATE DATABASE o",
        "USE o",
        "CREATE TABLE t (a INT)",
        "CREATE TEMPORARY TABLE tt (a INT)",
    ] {
        assert_eq!(run(thd, statement).0, "OK");
    }
    let name = |table: &str| TableName {
        db: "o".into(),
        table_name: table.into(),
    };
    let open = |thd: &mut Thd, table: &str| {
        thd.da().reset_status();
        match open_table(thd, &name(table), MdlType::SharedRead) {
            Ok(OpenedTable::Table(table)) => Ok(table),
            Ok(OpenedTable::View(_)) => panic!("there are no views"),
            Err(_) => Err(thd.da().error().unwrap().mysql_errno),
        }
    };
    let first = open(thd, "t").unwrap();
    let share = first.share.clone();
    let second = open(thd, "t").unwrap();
    assert!(Arc::ptr_eq(&second.share, &share));
    close_table(thd, first);
    close_table(thd, second);
    assert_eq!(cached_tables(), (1, 2));
    let hits = |thd: &Thd| thd.shared.status.table_open_cache_hits.get();
    let before = hits(thd);
    let again = open(thd, "t").unwrap();
    assert_eq!((cached_tables(), hits(thd)), ((1, 1), before + 1));
    // The temporary table can be used once at a time.
    let temporary = open(thd, "tt").unwrap();
    assert_eq!(open(thd, "tt").err(), Some(errors::ER_CANT_REOPEN_TABLE));
    close_table(thd, temporary);
    assert_eq!(open(thd, "nothing").err(), Some(errors::ER_NO_SUCH_TABLE));

    let drop = std::thread::spawn(|| run(&mut Thd::new(2), "DROP TABLE o.t").0);
    while metadata_locks().iter().all(|l| l.2) {
        std::thread::yield_now();
    }
    close_table(thd, again);
    MdlContext::release_transactional_locks(thd);
    assert_eq!(drop.join().unwrap(), "OK");
    assert_eq!(cached_tables(), (0, 0));
    run(thd, "DROP DATABASE o");
    assert_eq!(run(thd, "SELECT 1").0, "no DDL");
    assert!(metadata_locks().is_empty());
}
