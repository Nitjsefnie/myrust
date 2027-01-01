// Copyright (c) 2026, Oracle and/or its affiliates.

//! A log that MySQL 9.7.4 wrote is read and written again: the same bytes. Its statements: every type of column, transactions with and without tag, XA,
//! statements with variables, parts of rows, a compressed transaction.

use binlog_event::binlog_event::*;
use binlog_event::control_events::*;
use binlog_event::log_event::{Body, LogEvent};
use std::collections::BTreeMap;

const LOG: &[u8] = include_bytes!("mysql-9.7.4.binlog");

fn events() -> Vec<(LogEvent, &'static [u8])> {
    let mut fde = FormatDescriptionEvent::new("9.7.4", ChecksumAlg::Crc32, 0);
    let (mut events, mut rest) = (Vec::new(), &LOG[BINLOG_MAGIC.len()..]);
    while !rest.is_empty() {
        let (bytes, after) = rest.split_at(event_len(rest));
        rest = after;
        let event = LogEvent::read(bytes, &fde).unwrap();
        assert!(event_checksum_test(bytes, ChecksumAlg::Crc32), "{event:?}");
        if let Body::FormatDescription(read) = &event.body {
            fde = read.clone();
        }
        events.push((event, bytes));
    }
    events
}

#[test]
fn the_same_bytes() {
    let mut pos = BIN_LOG_HEADER_SIZE;
    let mut counts = BTreeMap::new();
    for (event, bytes) in events() {
        *counts.entry(event.header.type_code.name()).or_insert(0) += 1;
        let mut out = Vec::new();
        write_event(&mut out, &event.header, |out| event.body.write(out));
        let mut log = Vec::new();
        append_to_log(&mut log, &out, pos, ChecksumAlg::Crc32);
        // The flag of a file in use is not in the checksum.
        let mut expected = bytes.to_vec();
        if pos == BIN_LOG_HEADER_SIZE {
            (expected[FLAGS_OFFSET], log[FLAGS_OFFSET]) = (0, 0);
        }
        assert_eq!(log, expected, "{event:?}");
        pos += bytes.len() as u64;
    }
    println!("{counts:?}");
    assert!(counts.len() >= 15);
}

#[test]
fn the_start_of_a_log() {
    let (event, _) = &events()[0];
    let Body::FormatDescription(read) = &event.body else {
        panic!("{event:?}");
    };
    assert_eq!(
        *read,
        FormatDescriptionEvent::new("9.7.4", ChecksumAlg::Crc32, read.created)
    );
}

#[test]
fn lengths_of_transactions() {
    let (mut gtid, mut sum, mut seen) = (None::<GtidEvent>, 0, 0);
    let check = |gtid: &Option<GtidEvent>, sum: u64| {
        let Some(gtid) = gtid else { return 0 };
        let mut again = gtid.clone();
        again.set_transaction_length(sum, ChecksumAlg::Crc32);
        assert_eq!(again, *gtid);
        1
    };
    for (event, bytes) in events() {
        match event.body {
            Body::Gtid(next) => {
                seen += check(&gtid, sum);
                (gtid, sum) = (Some(next), 0);
            }
            Body::Rotate(_) => seen += check(&gtid, sum),
            _ => sum += bytes.len() as u64,
        }
    }
    assert!(seen > 15, "{seen}");
}
