// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/binlog_reader.cc, sql/binlog_istream.cc.

//! Reading a log: its events one after the other, with their places.

use binlog_event::control_events::FormatDescriptionEvent;
use binlog_event::log_event::{Body, LogEvent};
use binlog_event::*;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};

/// `Binlog_read_error`
#[derive(Debug)]
pub enum ReadError {
    Io(io::Error),
    /// Not the first bytes of a log
    BadMagic,
    /// The file ends within an event.
    TruncEvent,
    /// A length that cannot be
    BogusEvent,
    EventTooLarge,
    ChecksumFailure,
    InvalidEvent(EventError),
}

impl ReadError {
    /// `Binlog_read_error::get_str`
    pub fn text(&self) -> String {
        match self {
            ReadError::Io(e) => format!("read failed: {e}"),
            ReadError::BadMagic => {
                "Binlog has bad magic number;  It's not a binary log file that can be used by this version of MySQL"
                    .into()
            }
            ReadError::TruncEvent => "Event truncated".into(),
            ReadError::BogusEvent => "corrupted data in log event".into(),
            ReadError::EventTooLarge => "Event too big".into(),
            ReadError::ChecksumFailure => "Event crc check failed! Most likely there is event corruption.".into(),
            ReadError::InvalidEvent(e) => e.to_string(),
        }
    }
}

impl From<io::Error> for ReadError {
    fn from(e: io::Error) -> ReadError {
        match e.kind() {
            io::ErrorKind::UnexpectedEof => ReadError::TruncEvent,
            _ => ReadError::Io(e),
        }
    }
}

/// `Basic_binlog_file_reader`
pub struct BinlogFileReader {
    file: BufReader<File>,
    pub fde: FormatDescriptionEvent,
    /// Where the next event begins
    pub pos: u64,
    pub verify_checksum: bool,
    bytes: Vec<u8>,
}

impl BinlogFileReader {
    /// The first event, the description of the format, is read and comes first all the same.
    pub fn open(name: &str, verify_checksum: bool) -> Result<BinlogFileReader, ReadError> {
        let mut file = BufReader::with_capacity(1 << 16, File::open(name)?);
        let mut magic = [0; 4];
        file.read_exact(&mut magic).map_err(|_| ReadError::BadMagic)?;
        if magic != *BINLOG_MAGIC {
            return Err(ReadError::BadMagic);
        }
        Ok(BinlogFileReader {
            file,
            fde: FormatDescriptionEvent::new("", ChecksumAlg::Undef, 0),
            pos: BIN_LOG_HEADER_SIZE,
            verify_checksum,
            bytes: Vec::new(),
        })
    }

    pub fn seek(&mut self, pos: u64) -> Result<(), ReadError> {
        self.file.seek(SeekFrom::Start(pos))?;
        self.pos = pos;
        Ok(())
    }

    /// The bytes of the next event; `None` at the end of the file.
    pub fn next_bytes(&mut self) -> Result<Option<&[u8]>, ReadError> {
        self.bytes.resize(LOG_EVENT_HEADER_LEN, 0);
        let first = self.file.read(&mut self.bytes)?;
        if first == 0 {
            return Ok(None);
        }
        self.file.read_exact(&mut self.bytes[first..])?;
        let len = event_len(&self.bytes);
        // `MAX_MAX_ALLOWED_PACKET`, and the header of a packet
        if len < LOG_EVENT_HEADER_LEN {
            return Err(ReadError::BogusEvent);
        }
        if len > (1 << 30) + 65536 {
            return Err(ReadError::EventTooLarge);
        }
        self.bytes.resize(len, 0);
        self.file.read_exact(&mut self.bytes[LOG_EVENT_HEADER_LEN..])?;
        let type_code = LogEventType::from_byte(self.bytes[EVENT_TYPE_OFFSET]);
        if type_code == LogEventType::FORMAT_DESCRIPTION_EVENT {
            let event = LogEvent::read(&self.bytes, &self.fde).map_err(ReadError::InvalidEvent)?;
            if let Body::FormatDescription(fde) = event.body {
                self.fde = fde;
            }
        }
        if self.verify_checksum && !event_checksum_test(&self.bytes, self.fde.checksum_alg) {
            return Err(ReadError::ChecksumFailure);
        }
        self.pos += len as u64;
        Ok(Some(&self.bytes))
    }

    /// The next event, with the place where it begins
    pub fn next_event(&mut self) -> Result<Option<(u64, LogEvent)>, ReadError> {
        let pos = self.pos;
        if self.next_bytes()?.is_none() {
            return Ok(None);
        }
        let event = LogEvent::read(&self.bytes, &self.fde).map_err(ReadError::InvalidEvent)?;
        Ok(Some((pos, event)))
    }
}
