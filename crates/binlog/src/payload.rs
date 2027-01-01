// Copyright (c) 2019, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/binlog.cc (Binlog_cache_compressor), libs/mysql/binlog/event/compression/.

//! `binlog_transaction_compression`: the events of a transaction as one event that has them compressed.

use binlog_event::control_events::*;
use binlog_event::log_event::LogEvent;
use binlog_event::{ChecksumAlg, EventError, EventResult, LOG_EVENT_HEADER_LEN, event_len};

/// `compress_to_buffer_sequence`. shortcut: every level compresses as level 1, until the crate has more.
pub fn compress(events: &[u8]) -> TransactionPayloadEvent {
    use ruzstd::encoding::{CompressionLevel, compress_to_vec};
    TransactionPayloadEvent {
        compression_type: COMPRESSION_ZSTD,
        uncompressed_size: events.len() as u64,
        payload: compress_to_vec(events, CompressionLevel::Fastest),
    }
}

/// `Payload_event_object_istream`: the events of a payload, which stand where it stands; `log_pos` is its own.
pub fn events_of(event: &TransactionPayloadEvent, log_pos: u32) -> EventResult<Vec<LogEvent>> {
    let mut bytes = Vec::new();
    match event.compression_type {
        COMPRESSION_NONE => bytes.extend_from_slice(&event.payload),
        COMPRESSION_ZSTD => {
            bytes.resize(event.uncompressed_size as usize, 0);
            let mut decoder = ruzstd::decoding::FrameDecoder::new();
            let done = decoder.decode_all(&event.payload, &mut bytes);
            if done.ok() != Some(bytes.len()) {
                return Err(EventError("The payload of a transaction cannot be read"));
            }
        }
        _ => return Err(EventError("The payload of a transaction cannot be read")),
    }
    let description = FormatDescriptionEvent::new("", ChecksumAlg::Off, 0);
    let (mut rest, mut events) = (&bytes[..], Vec::new());
    while !rest.is_empty() {
        let len = if rest.len() < LOG_EVENT_HEADER_LEN {
            0
        } else {
            event_len(rest)
        };
        if len < LOG_EVENT_HEADER_LEN || len > rest.len() {
            return Err(EventError("The payload of a transaction cannot be read"));
        }
        let (first, others) = rest.split_at(len);
        let mut event = LogEvent::read(first, &description)?;
        event.header.log_pos = log_pos;
        events.push(event);
        rest = others;
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use binlog_event::log_event::Body;
    use binlog_event::{Header, LogEventType, write_event};

    #[test]
    fn events_come_back_out_of_a_payload() {
        let mut bytes = Vec::new();
        for xid in [5, 6] {
            let header = Header::new(LogEventType::XID_EVENT, 1, 1, 0);
            write_event(&mut bytes, &header, |out| Body::Xid(xid).write(out));
        }
        let payload = compress(&bytes);
        let events = events_of(&payload, 777).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!((&events[1].body, events[1].header.log_pos), (&Body::Xid(6), 777));
        let plain = TransactionPayloadEvent {
            compression_type: COMPRESSION_NONE,
            uncompressed_size: 0,
            payload: bytes[..bytes.len() - 1].to_vec(),
        };
        assert!(events_of(&plain, 0).is_err());
    }
}
