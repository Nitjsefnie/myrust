//! Columns as a client gets them, against `field_packets.tsv`: the packets of MySQL 9.7.4, recorded by `tools/field_packets.py`.

#[path = "../../handler/tests/common/mod.rs"]
mod common;

use common::field_of;
use handler::Record;
use protocol::mysql_com::{CLIENT_LONG_PASSWORD, CLIENT_PROTOCOL_41};
use protocol::*;
use session::{CheckFields, Thd, ThdShared};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use strings::*;

/// A client that only listens.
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

impl Listener {
    /// The packet that has come, in hexadecimal.
    fn packet(&self, thd: &mut Thd, protocol: &mut Protocol) -> String {
        protocol.flush(thd).unwrap();
        let bytes = std::mem::take(&mut *self.0.lock().unwrap());
        bytes[4..].iter().map(|b| format!("{b:02x}")).collect()
    }
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len() / 2)
        .map(|i| u8::from_str_radix(&text[2 * i..2 * i + 2], 16).unwrap())
        .collect()
}

#[test]
fn packets_are_those_of_mysql() {
    let listener = Listener::default();
    let mut protocol = Protocol::new(Net::new(Some(Box::new(listener.clone())), Arc::new(ThdShared::new(1))));
    protocol.set_client_capabilities(CLIENT_PROTOCOL_41 | CLIENT_LONG_PASSWORD);
    let thd = &mut Thd::new(1);
    thd.variables.time_zone = Some(session::Str::Static("+01:00"));
    thd.variables.sql_mode = 0;
    thd.check_for_truncated_fields = CheckFields::Warn;
    let mut current = None;
    let (mut count, mut wrong) = (0, Vec::new());
    for line in include_str!("field_packets.tsv").lines() {
        count += 1;
        match line.split('\t').collect::<Vec<_>>()[..] {
            ["T", sql_type, results, metadata] => {
                let mut field = field_of(thd, sql_type);
                (field.db_name, field.table_name) = ("core".into(), "f".into());
                let cs = match results {
                    "NULL" => None,
                    "`binary`" => Some(my_charset_bin),
                    _ => Some(find_primary(results.as_bytes()).unwrap()),
                };
                thd.variables.character_set_results =
                    session::charset::CollationId(cs.map_or(0, |cs| cs.number as u16));
                protocol.start_result_metadata(thd, 1, 0, cs).unwrap();
                protocol.start_row();
                protocol.send_field_metadata(thd, &make_send_field(&field), field.charset_for_protocol());
                protocol.end_row(thd).unwrap();
                protocol.end_result_metadata(thd).unwrap();
                let ours = listener.packet(thd, &mut protocol);
                if ours != metadata {
                    wrong.push(format!("{sql_type} {results}\n    MySQL {metadata}\n    ours  {ours}"));
                }
                current = Some((field, format!("{sql_type} {results}")));
            }
            ["V", value, ref expected @ ..] => {
                let (field, name) = current.as_ref().unwrap();
                let row = &mut Record::new(1200, 1);
                let _ = match value.strip_prefix("x'") {
                    _ if value == "NULL" => {
                        field.set_null(thd, row);
                        handler::TypeConversionStatus::Ok
                    }
                    Some(hex) => field.store_str(thd, row, &unhex(hex), my_charset_bin),
                    None => {
                        let text = value.replace("\\0", "\0");
                        field.store_str(thd, row, text.as_bytes(), my_charset_utf8mb4_0900_ai_ci)
                    }
                };
                let ours = [ProtocolType::Text, ProtocolType::Binary].map(|kind| {
                    protocol.set_protocol_type(kind);
                    protocol.start_row();
                    protocol.store_field(thd, field, row).unwrap();
                    protocol.end_row(thd).unwrap();
                    listener.packet(thd, &mut protocol)
                });
                if ours != *expected {
                    wrong.push(format!("{name} {value:?}\n    MySQL {expected:?}\n    ours  {ours:?}"));
                }
            }
            _ => panic!("{line}"),
        }
    }
    let shown: Vec<_> = wrong.iter().step_by(wrong.len().div_ceil(20).max(1)).cloned().collect();
    assert!(
        wrong.is_empty(),
        "{} of {count} differ:\n{}",
        wrong.len(),
        shown.join("\n")
    );
}
