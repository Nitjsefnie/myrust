// Copyright (c) 2026, the myrust contributors.

//! The statements of dml.tsv, groups.tsv and subqueries.tsv, sent one after the other to sessions of an empty server: each has to
//! answer as MySQL 9.7.4 did (tools/dml_cases.py).

use protocol::{Dispatcher, Net, Protocol, Vio, VioType};
use session::{Str, Thd};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The client: keeps what is sent.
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

/// A length and where it ends; `None` is NULL.
fn length_encoded(packet: &[u8], at: usize) -> (Option<usize>, usize) {
    let size = match packet[at] {
        251 => return (None, at + 1),
        252 => 2,
        253 => 3,
        254 => 8,
        first => return (Some(first.into()), at + 1),
    };
    let bytes = &packet[at + 1..at + 1 + size];
    let length = bytes.iter().rev().fold(0, |n, &b| n << 8 | usize::from(b));
    (Some(length), at + 1 + size)
}

fn text_values(packet: &[u8]) -> Vec<Option<&[u8]>> {
    let (mut at, mut values) = (0, Vec::new());
    while at < packet.len() {
        let (size, start) = length_encoded(packet, at);
        at = start + size.unwrap_or(0);
        values.push(size.map(|size| &packet[start..start + size]));
    }
    values
}

fn escaped(value: Option<&[u8]>) -> String {
    let Some(value) = value else { return "NULL".into() };
    let text = String::from_utf8_lossy(value);
    let text = text.replace('\\', "\\\\").replace('\t', "\\t").replace('\n', "\\n");
    format!("'{text}'")
}

fn error(packet: &[u8]) -> String {
    let code = u16::from_le_bytes([packet[1], packet[2]]);
    format!("{code} {}", escaped(Some(&packet[9..])))
}

/// The answer as the file has it.
fn described(mut sent: &[u8]) -> String {
    let mut packets = Vec::new();
    while let [a, b, c, _, rest @ ..] = sent {
        let size = usize::from(*a) | usize::from(*b) << 8 | usize::from(*c) << 16;
        packets.push(&rest[..size]);
        sent = &rest[size..];
    }
    let first = packets[0];
    if first[0] == 255 {
        return error(first);
    }
    if first[0] == 0 {
        let (changed, at) = length_encoded(first, 1);
        let (insert_id, at) = length_encoded(first, at);
        let warnings = u16::from_le_bytes([first[at + 2], first[at + 3]]);
        let text = text_values(&first[at + 4..]);
        let text = text.first().copied().flatten().unwrap_or_default();
        let numbers = (changed.unwrap(), insert_id.unwrap());
        return format!("OK {} {} {warnings} {}", numbers.0, numbers.1, escaped(Some(text)));
    }
    let is_eof = |p: &&[u8]| p[0] == 254 && p.len() < 9;
    let end = packets.iter().position(&is_eof).unwrap();
    let mut all = String::new();
    for row in packets[end + 1..].iter().take_while(|p| !is_eof(p)) {
        if row[0] == 255 {
            return error(row);
        }
        let values: Vec<String> = text_values(row).into_iter().map(escaped).collect();
        all += &format!("({})", values.join(","));
    }
    if all.is_empty() { "no rows".into() } else { all }
}

fn session(listener: &Listener, id: u32) -> (Thd, Protocol) {
    const PROTOCOL_41_AND_TRANSACTIONS: u32 = 1 | 4 | 0x200 | 0x2000 | 0x8000;
    let mut thd = Thd::new(id);
    thd.variables.time_zone = Some(Str::Static("+00:00"));
    let mut protocol = Protocol::new(Net::new(Some(Box::new(listener.clone())), thd.shared.clone()));
    protocol.set_client_capabilities(PROTOCOL_41_AND_TRANSACTIONS);
    (thd, protocol)
}

#[test]
fn statements_answer_as_on_mysql() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("dml");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    sql::handler::ha_initialize_handlerton(Arc::new(heap::HeapHton));
    sql::handler::ha_initialize_handlerton(Arc::new(temptable::TemptableHton));
    dd::bootstrapper::init_files(".".as_ref()).unwrap();
    let listener = Listener::default();
    let mut number = 1;
    let (mut thd, mut protocol) = session(&listener, number);
    let (mut wrong, mut count) = (Vec::new(), 0);
    // groups.tsv: GROUP BY ... WITH ROLLUP, window functions, EXPLAIN of statements that change rows.
    // subqueries.tsv: IN, ALL, ANY and EXISTS outside of joins, by every strategy, also prepared and in SET.
    let files = [
        include_str!("dml.tsv"),
        include_str!("groups.tsv"),
        include_str!("subqueries.tsv"),
    ];
    for line in files.into_iter().flat_map(str::lines) {
        let (statement, expected) = line.split_once('\t').unwrap();
        if statement == "-- new session" {
            sql::Sql.cleanup(&mut thd);
            number += 1;
            (thd, protocol) = session(&listener, number);
            continue;
        }
        count += 1;
        listener.0.lock().unwrap().clear();
        protocol.net.new_transaction();
        thd.set_query(Some(statement.as_bytes().into()));
        thd.set_time();
        sql::Sql.query(&mut thd, &mut protocol, statement.as_bytes(), &[]);
        protocol.send_statement_status(&mut thd);
        let _ = protocol.flush(&mut thd);
        let ours = described(&listener.0.lock().unwrap());
        if ours != expected {
            wrong.push(format!("{statement}\n  ours:  {ours:.300}\n  MySQL: {expected:.300}"));
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        wrong.is_empty(),
        "{} of {count} differ:\n{}",
        wrong.len(),
        wrong.iter().take(20).cloned().collect::<Vec<_>>().join("\n")
    );
}
