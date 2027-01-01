// Copyright (c) 2026, Oracle and/or its affiliates.

//! `dump FILE`: the events of a log, one on a line, without what differs from run to run: times and the numbers of tables and transactions.

use binlog_event::control_events::FormatDescriptionEvent;
use binlog_event::log_event::{Body, LogEvent};
use binlog_event::*;

fn main() {
    let name = std::env::args().nth(1).expect("the name of a log");
    let log = std::fs::read(name).expect("a log");
    let mut rest = &log[BINLOG_MAGIC.len()..];
    let mut fde = FormatDescriptionEvent::new("", ChecksumAlg::Crc32, 0);
    while rest.len() > LOG_EVENT_HEADER_LEN {
        let (bytes, after) = rest.split_at(event_len(rest));
        rest = after;
        let mut event = match LogEvent::read(bytes, &fde) {
            Ok(event) => event,
            Err(e) => {
                println!("{e}");
                continue;
            }
        };
        match &mut event.body {
            Body::FormatDescription(e) => {
                fde = e.clone();
                e.created = e.created.min(1);
            }
            Body::Gtid(e) => {
                e.immediate_commit_timestamp = 0;
                e.original_commit_timestamp = 0;
                if let Some(gtid) = &mut e.gtid {
                    gtid.tsid.uuid = Default::default();
                }
            }
            Body::Query(e) => {
                e.thread_id = 0;
                e.status.ddl_xid = e.status.ddl_xid.map(|_| 0);
            }
            Body::Xid(xid) => *xid = 0,
            Body::TableMap(e) => e.table_id = 0,
            Body::Rows(e) => e.table_id = 0,
            _ => {}
        }
        let h = event.header;
        println!(
            "{} {:x} {} {}",
            h.type_code.name(),
            h.flags,
            h.data_written,
            short(&format!("{:?}", event.body))
        );
    }
}

/// Without the fields that say nothing, and with bytes as text where they are one
fn short(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('[') {
        out += &rest[..start];
        rest = &rest[start..];
        let end = rest.find(']').unwrap_or(rest.len() - 1);
        let bytes: Option<Vec<u8>> = rest[1..end].split(", ").map(|n| n.parse().ok()).collect();
        match bytes {
            Some(bytes) if bytes.iter().all(|b| (b' '..=b'~').contains(b)) => {
                out += &format!("'{}'", String::from_utf8_lossy(&bytes));
                rest = &rest[end + 1..];
            }
            Some(_) => {
                out += &rest[..=end];
                rest = &rest[end + 1..];
            }
            None => {
                out.push('[');
                rest = &rest[1..];
            }
        }
    }
    out += rest;
    let fields = out
        .split(", ")
        .filter(|f| !f.ends_with(": None") && !f.ends_with(": 0") && !f.ends_with(": []"));
    fields.collect::<Vec<_>>().join(", ")
}
