// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/ngs/document_id_generator.cc, plugin/x/src/document_id_aggregator.cc.

//! The `_id` of documents that come without one.

use parking_lot::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// `Document_id_generator::Variables`
#[derive(Clone, Copy, Debug, Default)]
pub struct IdVariables {
    pub prefix: u16,
    pub offset: u16,
    pub increment: u16,
}

/// `Document_id_generator`: one of the server. The seconds are those of its start.
pub struct DocumentIdGenerator {
    timestamp_and_serial: Mutex<(u64, u64)>,
}

impl Default for DocumentIdGenerator {
    fn default() -> Self {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        DocumentIdGenerator::new(now.map_or(0, |t| t.as_secs()), 0)
    }
}

impl DocumentIdGenerator {
    pub fn new(timestamp: u64, serial: u64) -> DocumentIdGenerator {
        DocumentIdGenerator {
            timestamp_and_serial: Mutex::new((timestamp, serial)),
        }
    }

    pub fn generate(&self, vars: &IdVariables) -> String {
        let (timestamp, serial) = &mut *self.timestamp_and_serial.lock();
        let previous = *serial;
        let (offset, increment) = (u64::from(vars.offset), u64::from(vars.increment));
        *serial = match increment > 1 {
            true => {
                let steps = serial.wrapping_add(increment).wrapping_sub(offset) / increment;
                steps.wrapping_mul(increment).wrapping_add(offset)
            }
            false => serial.wrapping_add(1),
        };
        if *serial <= previous {
            *timestamp += 1;
            *serial = offset;
        }
        format!("{:04x}{timestamp:08x}{serial:016x}", vars.prefix)
    }
}

/// `Document_id_aggregator`: the variables that the session has, and the numbers it has made while a statement is there to tell them.
#[derive(Debug, Default)]
pub struct DocumentIdAggregator {
    pub variables: IdVariables,
    pub ids: Vec<String>,
    /// `Retention_guard`
    pub is_kept: bool,
}

#[test]
fn ids_count_up() {
    let generator = DocumentIdGenerator::new(0x1234, 0);
    let plain = IdVariables {
        prefix: 0,
        offset: 1,
        increment: 1,
    };
    assert_eq!(generator.generate(&plain), "0000000012340000000000000001");
    let steps = IdVariables {
        prefix: 0xAB,
        offset: 3,
        increment: 10,
    };
    assert_eq!(generator.generate(&steps), "00ab000012340000000000000003");
    assert_eq!(generator.generate(&steps), "00ab00001234000000000000000d");
    // The serial is used up: the next second begins.
    let generator = DocumentIdGenerator::new(1, u64::MAX);
    assert_eq!(generator.generate(&plain), "0000000000020000000000000001");
}
