// Copyright (c) 2023, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, libs/mysql/serialization/variable_length_integers.h, serializer_default_impl.hpp,
// libs/mysql/binlog/event/control_events.h (Gtid_event::define_fields).

//! The body of an event of a GTID with a tag: numbered fields, each number of it in as many bytes as it needs.

use crate::binlog_event::{EventError, EventResult, Reader};
use crate::control_events::GtidEvent;
use crate::gtid::{Gtid, Tsid, UUID_BYTE_LENGTH, Uuid};

/// How many more bytes come is told by the ones at the low end of the first, ended by a zero.
pub fn put_varlen(out: &mut Vec<u8>, n: u64) {
    let bits = 64 - n.leading_zeros().min(63);
    let more = (bits - 1) / 7;
    if more >= 8 {
        out.push(0xFF);
        return out.extend(n.to_le_bytes());
    }
    let shifted = u128::from(n) << (more + 1) | ((1 << more) - 1);
    out.extend(&shifted.to_le_bytes()[..more as usize + 1]);
}

fn varlen(r: &mut Reader) -> EventResult<u64> {
    let first = r.u8()?;
    let more = first.trailing_ones();
    if more == 8 {
        return r.u64();
    }
    let rest = r.uint(more as usize)?;
    Ok(((u128::from(rest) << 8 | u128::from(first)) >> (more + 1)) as u64)
}

/// A signed number: its sign at the low end
fn put_signed(out: &mut Vec<u8>, n: i64) {
    put_varlen(out, (n << 1 ^ n >> 63) as u64);
}

fn signed(r: &mut Reader) -> EventResult<i64> {
    let n = varlen(r)?;
    Ok((n >> 1) as i64 ^ -((n & 1) as i64))
}

const SERIALIZATION_VERSION: u64 = 1;

pub fn write_body(event: &GtidEvent, out: &mut Vec<u8>) {
    let gtid = event.gtid.clone().unwrap_or_default();
    let mut f = Vec::with_capacity(96);
    // The last field that a reader may not pass over
    put_varlen(&mut f, 0);
    put_varlen(&mut f, 0);
    put_varlen(&mut f, event.may_have_sbr_stmts.into());
    put_varlen(&mut f, 1);
    gtid.tsid.uuid.0.iter().for_each(|b| put_varlen(&mut f, (*b).into()));
    put_varlen(&mut f, 2);
    put_signed(&mut f, gtid.gno);
    put_varlen(&mut f, 3);
    put_varlen(&mut f, gtid.tsid.tag.len() as u64);
    f.extend_from_slice(gtid.tsid.tag.as_bytes());
    put_varlen(&mut f, 4);
    put_signed(&mut f, event.last_committed);
    put_varlen(&mut f, 5);
    put_signed(&mut f, event.sequence_number);
    let mut field = |n: u64, value: Option<u64>| {
        if let Some(value) = value {
            put_varlen(&mut f, n);
            put_varlen(&mut f, value);
        }
    };
    let (immediate, original) = (event.immediate_commit_timestamp, event.original_commit_timestamp);
    field(6, Some(immediate));
    field(7, (original != immediate).then_some(original));
    field(8, Some(event.transaction_length));
    let (immediate, original) = (event.immediate_server_version, event.original_server_version);
    field(9, Some(immediate.into()));
    field(10, (original != immediate).then_some(original.into()));
    field(11, event.commit_group_ticket);
    // The size counts itself and the version before it.
    let mut head = Vec::new();
    for size_len in 1.. {
        head.clear();
        put_varlen(&mut head, SERIALIZATION_VERSION);
        put_varlen(&mut head, (f.len() + 1 + size_len) as u64);
        if head.len() == 1 + size_len {
            break;
        }
    }
    out.extend_from_slice(&head);
    out.extend_from_slice(&f);
}

pub fn read(r: &mut Reader) -> EventResult<GtidEvent> {
    const LAST_KNOWN_FIELD: u64 = 11;
    let (_version, _size, last_non_ignorable) = (varlen(r)?, varlen(r)?, varlen(r)?);
    if last_non_ignorable > LAST_KNOWN_FIELD + 1 {
        return Err(EventError("Unknown non-ignorable fields"));
    }
    let (mut uuid, mut tag, mut gno) = (Uuid::default(), String::new(), 0);
    let mut event = GtidEvent {
        gtid: None,
        may_have_sbr_stmts: false,
        last_committed: 0,
        sequence_number: 0,
        original_commit_timestamp: 0,
        immediate_commit_timestamp: 0,
        transaction_length: 0,
        original_server_version: 0,
        immediate_server_version: 0,
        commit_group_ticket: None,
    };
    let (mut timestamp, mut version) = (None, None);
    while !r.is_empty() {
        match varlen(r)? {
            0 => event.may_have_sbr_stmts = varlen(r)? & 1 != 0,
            1 => {
                for i in 0..UUID_BYTE_LENGTH {
                    uuid.0[i] = varlen(r)? as u8;
                }
            }
            2 => gno = signed(r)?,
            3 => {
                let len = varlen(r)? as usize;
                tag = String::from_utf8_lossy(r.bytes(len)?).into_owned();
            }
            4 => event.last_committed = signed(r)?,
            5 => event.sequence_number = signed(r)?,
            6 => event.immediate_commit_timestamp = varlen(r)?,
            7 => timestamp = Some(varlen(r)?),
            8 => event.transaction_length = varlen(r)?,
            9 => event.immediate_server_version = varlen(r)? as u32,
            10 => version = Some(varlen(r)? as u32),
            11 => event.commit_group_ticket = Some(varlen(r)?),
            _ => drop(r.rest()),
        }
    }
    event.original_commit_timestamp = timestamp.unwrap_or(event.immediate_commit_timestamp);
    event.original_server_version = version.unwrap_or(event.immediate_server_version);
    event.gtid = Some(Gtid {
        tsid: Tsid { uuid, tag },
        gno,
    });
    Ok(event)
}
