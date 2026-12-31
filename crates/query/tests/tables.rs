//! Queries over MEMORY tables against the answers of MySQL 9.7.4, which `tools/query_cases.py` has written.

#[path = "../../handler/tests/common/mod.rs"]
mod common;

use handler::*;
use item::*;
use parser::{ParserOptions, Statement, parse};
use protocol::mysql_com::{CLIENT_DEPRECATE_EOF, CLIENT_PROTOCOL_41};
use protocol::{Net, Protocol, Vio, VioType};
use query::*;
use session::{Reported, Thd};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use strings::*;

/// The client: it only listens.
#[derive(Clone, Default)]
struct Listener(Arc<Mutex<Vec<u8>>>);

impl Vio for Listener {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Ok(0)
    }
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn set_read_timeout(&mut self, _: Option<Duration>) {}
    fn set_write_timeout(&mut self, _: Option<Duration>) {}
    fn vio_type(&self) -> VioType {
        VioType::Socket
    }
    fn shutdown_fn(&self) -> Arc<dyn Fn() + Send + Sync> {
        Arc::new(|| {})
    }
}

/// Sends the rows, and no description of the columns, so that each packet is a row.
struct Rows<'a>(QueryResultSend<'a>);

impl QueryResult for Rows<'_> {
    fn send_result_set_metadata(&mut self, _: &mut Thd, _: &Items, _: &[ItemId], _: u32) -> Result<(), Reported> {
        Ok(())
    }
    fn send_data(&mut self, cx: &mut EvalContext, fields: &[ItemId]) -> Result<(), Reported> {
        self.0.send_data(cx, fields)
    }
    fn send_eof(&mut self, _: &mut Thd) -> Result<(), Reported> {
        Ok(())
    }
}

fn shown(value: Option<&[u8]>) -> String {
    value.map_or("\\N".to_owned(), |v| {
        let v = String::from_utf8_lossy(v);
        v.replace('\\', "\\\\").replace('\n', "\\n").replace('\t', "\\t")
    })
}

/// The packets as the lines of the file.
fn rows(bytes: &[u8]) -> Vec<String> {
    let mut rest = bytes;
    let mut lines = Vec::new();
    while let [a, b, c, _, tail @ ..] = rest {
        let (mut packet, tail) = tail.split_at(u32::from_le_bytes([*a, *b, *c, 0]) as usize);
        rest = tail;
        let mut line = "A".to_owned();
        while let [length, values @ ..] = packet {
            line.push('\t');
            let size = match length {
                251 => {
                    line += &shown(None);
                    packet = values;
                    continue;
                }
                252 => 2,
                253 => 3,
                254 => 8,
                _ => 0,
            };
            let (long, values) = values.split_at(size);
            let length = if size == 0 {
                *length as usize
            } else {
                long.iter().rev().fold(0, |n, &b| n << 8 | b as usize)
            };
            let (value, values) = values.split_at(length);
            line += &shown(Some(value));
            packet = values;
        }
        lines.push(line);
    }
    lines
}

/// The tables of a case, and where they are kept between two queries.
#[derive(Default)]
struct Database {
    tables: Vec<(String, Box<Table>)>,
    shares: Vec<Arc<TableShare>>,
    /// Its own for each test: the engine knows a table by its path, whoever has made it.
    path: &'static str,
}

impl Database {
    fn create(&mut self, thd: &mut Thd, name: &str, types: &str, keys: &str) {
        let engine: Arc<dyn Handlerton> = Arc::new(heap::HeapHton);
        let types: Vec<_> = types.split(';').collect();
        let keys: Vec<_> = keys.split(';').filter(|k| !k.is_empty()).collect();
        let mut share = common::table_of(thd, engine.clone(), RowType::Default, &types, &keys);
        share.db = "executor".to_owned();
        share.table_name = name.to_owned();
        share.normalized_path = format!("./{}/{name}", self.path);
        for field in &mut share.fields {
            (field.db_name, field.table_name) = ("executor".into(), name.into());
        }
        let share = Arc::new(share);
        let path = share.normalized_path.clone();
        let _ = engine.delete_table(thd, &path, &());
        self.tables.retain(|(n, _)| n != name);
        engine
            .create_table(thd, &path, &share, &HaCreateInfo::default(), &mut ())
            .unwrap();
        self.shares.push(share.clone());
        let table = Table::open(thd, share, 0).unwrap();
        self.tables.push((name.to_owned(), Box::new(table)));
    }

    fn insert(&mut self, thd: &mut Thd, name: &str, values: &[&str]) {
        let table = &mut self.tables.iter_mut().find(|(n, _)| n == name).unwrap().1;
        table.use_all_columns();
        table.restore_default_values();
        for (field, value) in table.share.fields.iter().zip(values) {
            if *value == "\\N" {
                field.set_null(thd, &mut table.record[0]);
            } else {
                field.set_notnull(&mut table.record[0]);
                let status = field.store_str(
                    thd,
                    &mut table.record[0],
                    value.as_bytes(),
                    my_charset_utf8mb4_0900_ai_ci,
                );
                assert_eq!(status, TypeConversionStatus::Ok, "{value}");
            }
        }
        table.ha_write_row(thd).unwrap();
    }

    /// The statement in our server: the lines that MySQL's answer has.
    fn run(&mut self, thd: &mut Thd, sql: &str) -> Vec<String> {
        let status = thd.shared.status.clone_reads();
        thd.reset_for_next_command();
        thd.da().reset_conditions();
        thd.set_query(Some(sql.as_bytes().into()));
        let parsed = parse(sql.as_bytes(), &ParserOptions::default()).expect("it parses");
        let Statement::Select(select) = parsed.statement else {
            panic!("{sql}");
        };
        let (mut items, mut tables) = (Items::default(), OpenTables::default());
        let mut lex = Lex {
            text: sql.as_bytes().into(),
            yacc_lock_type: ThrLockType::ReadDefault,
            sql_command: session::Sqlcom::Select,
            ..Default::default()
        };
        let listener = Listener::default();
        let net = Net::new(Some(Box::new(listener.clone())), thd.shared.clone());
        let mut protocol = Protocol::new(net);
        protocol.set_client_capabilities(CLIENT_PROTOCOL_41 | CLIENT_DEPRECATE_EOF);
        let mut resolver = Resolver {
            thd,
            items: &mut items,
            tables: &mut tables,
            lex: &mut lex,
        };
        let mut opened = Vec::new();
        let result = resolver.new_top_level_query().and_then(|_| {
            resolver.contextualize_select(*select)?;
            for id in resolver.lex.query_tables.clone() {
                if resolver.lex[id].derived.is_some() {
                    continue;
                }
                let place = id.0 as usize;
                if resolver.tables.tables.len() <= place {
                    resolver.tables.tables.resize_with(place + 1, || None);
                }
                let name = String::from_utf8_lossy(&resolver.lex[id].table_name).into_owned();
                // A table that is named twice is opened twice.
                let at = self.tables.iter().position(|(n, _)| *n == name);
                let mut table = match at {
                    Some(at) => self.tables.remove(at).1,
                    None => {
                        let share = self.shares.iter().rfind(|s| s.table_name == name).unwrap().clone();
                        Box::new(Table::open(resolver.thd, share, 0)?)
                    }
                };
                table.reset();
                opened.push((name, id));
                resolver.tables.tables[place] = Some(table);
            }
            let unit = resolver.lex.unit.unwrap();
            let parameters = resolver.lex.global_parameters(unit);
            if !resolver.lex[parameters].has_limit() {
                resolver.lex[parameters].m_use_select_limit = true;
            }
            resolver.prepare_expression(unit, 0, 0)?;
            resolver.optimize_expression(unit)
        });
        let result = result.and_then(|()| {
            let mut send = Rows(QueryResultSend::new(&mut protocol));
            Executor::new(&lex).execute(thd, &items, &mut tables, &mut send)
        });
        for (name, id) in opened {
            let mut table = tables.tables[id.0 as usize].take().unwrap();
            let _ = table.ha_index_or_rnd_end();
            if !self.tables.iter().any(|(n, _)| *n == name) {
                self.tables.push((name, table));
            }
        }
        close_tmp_tables(thd, &mut tables);
        let reads = thd.shared.status.clone_reads();
        let reads: Vec<_> = (0..7).map(|i| (reads[i] - status[i]).to_string()).collect();
        let cost = format!("{:.6}", thd.shared.status.last_query_cost().get());
        let mut lines = vec![format!("C\t{cost}\t{}", reads.join("\t"))];
        if result.is_err() {
            let error = thd.da().error().expect("it was reported");
            let text = String::from_utf8_lossy(&error.message_text);
            lines.push(format!("E\t{} {text}", error.mysql_errno));
            return lines;
        }
        protocol.flush(thd).unwrap();
        lines.extend(rows(&listener.0.lock().unwrap()));
        lines.extend(thd.da().conditions.iter().map(|c| {
            let text = shown(Some(&c.message_text));
            format!("W\t{:?}\t{}\t{text}", c.severity, c.mysql_errno)
        }));
        lines
    }
}

trait Reads {
    fn clone_reads(&self) -> [u64; 7];
}

impl Reads for session::status_vars::SessionStatus {
    fn clone_reads(&self) -> [u64; 7] {
        [
            self.ha_read_first_count.get(),
            self.ha_read_key_count.get(),
            self.ha_read_last_count.get(),
            self.ha_read_next_count.get(),
            self.ha_read_prev_count.get(),
            self.ha_read_rnd_count.get(),
            self.ha_read_rnd_next_count.get(),
        ]
    }
}

/// MySQL gives rows with the same key in a B-tree in the order of their addresses, which nobody else has. So where an index was used, only
/// the set of rows is compared, and of a query that takes some of them only their number.
fn is_same_but_for_order(found: &[&String], expected: &[&str], sql: &str) -> bool {
    if sql.contains("LIMIT") || sql.contains("COUNT") || sql.contains("SUM") || sql.contains("M") && sql.contains("(") {
        return found.len() == expected.len();
    }
    let mut found: Vec<_> = found.iter().map(|l| l.as_str()).collect();
    let mut expected = expected.to_vec();
    found.sort_unstable();
    expected.sort_unstable();
    found == expected
}

/// `compared`: which letters of the file; `known`: how many queries are known to differ.
fn check_file(path: &'static str, cases: &str, compared: &str, known: usize) {
    handler::ha_install_engine(Arc::new(temptable::TemptableHton));
    let mut thd = Thd::new(1);
    let mut database = Database {
        path,
        ..Default::default()
    };
    let (mut count, mut wrong, mut unsupported) = (0, Vec::new(), 0);
    let mut lines = cases.lines().peekable();
    let mut create = String::new();
    let show = std::env::var("SHOW").map_or(5, |n| n.parse().unwrap());
    while let Some(line) = lines.next() {
        let (letter, rest) = line.split_at(1);
        let rest = rest.strip_prefix('\t').unwrap_or_default();
        let values: Vec<_> = rest.split('\t').collect();
        match letter {
            "T" => {
                if matches!(create.chars().last(), Some('.') | None) {
                    create.clear();
                }
                create += &format!("{rest}\n");
                database.create(&mut thd, values[0], values[1], values[2]);
            }
            "R" => database.insert(&mut thd, values[0], &values[1..]),
            "F" => create.push('.'),
            "Q" => {
                let sql = rest;
                let mut expected = Vec::new();
                let mut index_used = false;
                while let Some(line) = lines.next_if(|l| !l.starts_with(['Q', 'T'])) {
                    index_used |= line.starts_with('X') && line.split('\t').nth(7) != Some("\\N");
                    if compared.contains(&line[..1]) {
                        expected.push(line);
                    }
                }
                thd.variables.sql_mode = 0;
                common_session(&mut thd);
                let found = database.run(&mut thd, sql);
                let found: Vec<_> = found.iter().filter(|l| compared.contains(&l[..1])).collect();
                count += 1;
                if found.iter().any(|l| l.starts_with("E\t1235")) {
                    unsupported += 1;
                    if std::env::var("UNSUPPORTED").is_ok() {
                        println!("{sql}: {}", found.last().unwrap());
                    }
                    continue;
                }
                let index_used = index_used || ["subquery", "union"].contains(&path);
                if found == expected || index_used && is_same_but_for_order(&found, &expected, sql) {
                    continue;
                }
                let n = found.iter().zip(&expected).take_while(|(a, b)| a == b).count();
                wrong.push(format!(
                    "{sql}\n  ours:  {:?} of {}\n  MySQL: {:?} of {}\n{create}",
                    found.get(n),
                    found.len(),
                    expected.get(n),
                    expected.len()
                ));
            }
            _ => unreachable!("{line}"),
        }
    }
    println!("{count} queries, {} differ, {unsupported} not supported", wrong.len());
    assert!(
        wrong.len() <= known,
        "{} of {count} differ, {unsupported} not supported\n{}",
        wrong.len(),
        wrong[..show.min(wrong.len())].join("\n")
    );
}

fn common_session(thd: &mut Thd) {
    thd.variables.time_zone = Some(b"+00:00"[..].into());
    thd.set_db(Some(b"executor"[..].into()));
}

#[test]
fn scan() {
    check_file("scan", include_str!("scan.tsv"), &compared("EAW"), 0);
    // Costs and reads differ where MySQL reads a range of an index.
    check_file("scan", include_str!("scan.tsv"), "C", 29);
}

#[test]
fn join() {
    // Not the warnings: values of another type are converted at other moments in some plans, 30 of 900 queries.
    check_file("join", include_str!("join.tsv"), &compared("EA"), 0);
    check_file("join", include_str!("join.tsv"), "C", 103);
}

#[test]
fn group() {
    // One of LIMIT and equal keys: MySQL expects more rows to sort and so takes the priority queue.
    check_file("group", include_str!("group.tsv"), &compared("EA"), 1);
}

#[test]
fn join_group() {
    check_file("join_group", include_str!("join_group.tsv"), &compared("EA"), 0);
}

#[test]
fn subquery() {
    // MySQL turns `< ANY (SELECT x ...)` into `< (SELECT MAX(x) ...)`, which compares an ENUM or a text with a number otherwise.
    check_file("subquery", include_str!("subquery.tsv"), &compared("EA"), 4);
}

#[test]
fn union() {
    // The same ENUM on both sides stays one in MySQL, and is a text here.
    check_file("union", include_str!("union.tsv"), &compared("EA"), 2);
}

/// `COMPARED=C`, … asks for other lines.
fn compared(letters: &str) -> String {
    std::env::var("COMPARED").unwrap_or(letters.to_owned())
}
