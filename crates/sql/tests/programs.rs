// Copyright (c) 2026, the myrust contributors.

//! Stored programs: the statements of programs.sql have the answers of MySQL 9.7.4 in programs.result, which its own client wrote:
//! `stdbuf -o0 mysql -uroot --force --default-character-set=utf8mb4 < programs.sql > programs.result 2>&1`, as `root@%`.

use protocol::mysql_com::{CLIENT_DEPRECATE_EOF, CLIENT_MULTI_RESULTS, CLIENT_PROTOCOL_41};
use protocol::{Dispatcher, Net, Protocol, Vio, VioType};
use session::{Thd, next_query_id};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

/// A number or a string of a packet with its length before it; `None` is NULL.
fn lenenc<'p>(packet: &mut &'p [u8]) -> Option<&'p [u8]> {
    let (first, rest) = packet.split_first().unwrap();
    let (len, rest) = match first {
        251 => {
            *packet = rest;
            return None;
        }
        252 => (u16::from_le_bytes([rest[0], rest[1]]) as usize, &rest[2..]),
        n => (*n as usize, rest),
    };
    let (value, rest) = rest.split_at(len);
    *packet = rest;
    Some(value)
}

fn error(packet: &[u8], line: usize) -> String {
    let code = u16::from_le_bytes([packet[1], packet[2]]);
    let [state, text] = [&packet[4..9], &packet[9..]].map(String::from_utf8_lossy);
    format!("ERROR {code} ({state}) at line {line}: {text}\n")
}

/// What the client prints of the answers in the bytes that it got.
fn shown(mut bytes: &[u8], line: usize) -> String {
    let mut out = String::new();
    let mut packets = Vec::new();
    while !bytes.is_empty() {
        let len = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0]) as usize;
        packets.push(&bytes[4..4 + len]);
        bytes = &bytes[4 + len..];
    }
    let mut packets = packets.into_iter();
    while let Some(first) = packets.next() {
        match first[0] {
            0 => {}
            255 => out += &error(first, line),
            columns => {
                let names = (0..columns).map(|_| {
                    let mut packet = packets.next().unwrap();
                    let name = (0..5).map(|_| lenenc(&mut packet)).last().unwrap();
                    String::from_utf8_lossy(name.unwrap()).into_owned()
                });
                let names = names.collect::<Vec<_>>().join("\t") + "\n";
                let mut rows = String::new();
                for mut packet in packets.by_ref() {
                    if packet[0] == 254 {
                        break;
                    }
                    // It throws away the rows that came before.
                    if packet[0] == 255 {
                        rows.clear();
                        out += &error(packet, line);
                        break;
                    }
                    let mut row = Vec::new();
                    while !packet.is_empty() {
                        let value = lenenc(&mut packet).map(|v| String::from_utf8_lossy(v).into_owned());
                        row.push(value.map_or("NULL".into(), |v| v.replace('\\', "\\\\").replace('\n', "\\n")));
                    }
                    rows += &(row.join("\t") + "\n");
                }
                // The client prints no names over no rows.
                if !rows.is_empty() {
                    out += &(names + &rows);
                }
            }
        }
    }
    out
}

#[test]
fn stored_programs() {
    let dir = std::env::temp_dir().join(format!("myrust-programs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_current_dir(&dir).unwrap();
    let mut thd = Thd::new(1);
    sql::handler::ha_initialize_handlerton(Arc::new(heap::HeapHton));
    sql::handler::ha_initialize_handlerton(Arc::new(temptable::TemptableHton));
    sql::init();
    dd::bootstrapper::init_files(&dir).unwrap();
    thd.security_ctx.priv_user = b"root".into();
    thd.security_ctx.priv_host = b"%".into();
    let listener = Listener::default();
    let mut protocol = Protocol::new(Net::new(Some(Box::new(listener.clone())), thd.shared.clone()));
    protocol.set_client_capabilities(CLIENT_PROTOCOL_41 | CLIENT_DEPRECATE_EOF | CLIENT_MULTI_RESULTS);
    let mut ours = String::new();
    let mut line = 1;
    for statement in include_str!("programs.sql").split("$$\n") {
        // The client tells the line in which a statement ends.
        line += statement.matches('\n').count();
        let statement = statement.strip_prefix("delimiter ").unwrap_or(statement);
        if !statement.is_empty() {
            thd.set_query(Some(statement.as_bytes().into()));
            thd.query_id = next_query_id();
            thd.set_time();
            sql::Sql.query(&mut thd, &mut protocol, statement.as_bytes(), &[]);
            protocol.send_statement_status(&mut thd);
            protocol.net.pkt_nr = 0;
            ours += &shown(&std::mem::take(&mut *listener.0.lock().unwrap()), line);
        }
        line += 1;
    }
    let theirs = include_str!("programs.result");
    let _ = std::fs::remove_dir_all(&dir);
    // SHOW CREATE TRIGGER ends with the time at which it was made.
    let timeless = |line: &str| match line.starts_with("bi\t") {
        true => line.rsplit_once('\t').unwrap().0.to_owned(),
        false => line.to_owned(),
    };
    for (n, (ours, theirs)) in ours.lines().zip(theirs.lines()).enumerate() {
        assert_eq!(timeless(ours), timeless(theirs), "line {} of programs.result", n + 1);
    }
    assert_eq!(ours.lines().count(), theirs.lines().count());
}
