// Copyright (c) 2026, Oracle and/or its affiliates.

//! `dump FILE`: the events of a log, one on a line, without what differs from run to run: times and the numbers of tables and transactions.

use binlog_event::binlog_event::*;
use binlog_event::control_events::FormatDescriptionEvent;
use binlog_event::log_event::{Body, LogEvent};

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
            "{} flags {:x} len {} {:?}",
            h.type_code.name(),
            h.flags,
            h.data_written,
            event.body
        );
    }
}
