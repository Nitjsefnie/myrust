// Copyright (c) 2009, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/binlog.cc (binlog_cache_data, binlog_cache_mngr), sql/binlog_ostream.cc.

//! What a session has to write into the log and has not: the events of its statement and of its transaction.

use binlog_event::rows_event::{RowsEvent, STMT_END_F};
use binlog_event::*;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};

/// `Binlog_cache_storage`: bytes in memory, and in a file without a name once they are more than the variable allows.
#[derive(Default)]
pub struct CacheStorage {
    mem: Vec<u8>,
    file: Option<File>,
    /// How many bytes stand in the file, before those in memory
    spilled: u64,
}

impl CacheStorage {
    pub fn len(&self) -> u64 {
        self.spilled + self.mem.len() as u64
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn uses_disk(&self) -> bool {
        self.spilled > 0
    }

    /// The place to write to. [`CacheStorage::written`] is to be called afterwards.
    pub fn memory(&mut self) -> &mut Vec<u8> {
        &mut self.mem
    }

    pub fn written(&mut self, cache_size: u64) -> io::Result<()> {
        if self.mem.len() as u64 <= cache_size {
            return Ok(());
        }
        let file = match &mut self.file {
            Some(file) => file,
            None => self.file.insert(tempfile()?),
        };
        file.seek(SeekFrom::Start(self.spilled))?;
        file.write_all(&self.mem)?;
        self.spilled += self.mem.len() as u64;
        self.mem.clear();
        Ok(())
    }

    /// What was written from there on is gone.
    pub fn truncate(&mut self, pos: u64) {
        if pos >= self.spilled {
            self.mem.truncate((pos - self.spilled) as usize);
        } else {
            self.mem.clear();
            self.spilled = pos;
        }
    }

    /// `reset`. A large buffer is given back to the system.
    pub fn clear(&mut self) {
        self.truncate(0);
        self.mem.shrink_to(1 << 16);
        self.file = None;
    }

    /// Every event in turn
    pub fn for_each_event(&mut self, mut f: impl FnMut(&[u8]) -> io::Result<()>) -> io::Result<()> {
        if self.spilled > 0
            && let Some(file) = &mut self.file
        {
            file.seek(SeekFrom::Start(0))?;
            let mut read = BufReader::with_capacity(1 << 16, file.take(self.spilled));
            let mut event = vec![0; LOG_EVENT_HEADER_LEN];
            loop {
                event.truncate(LOG_EVENT_HEADER_LEN);
                if read.read(&mut event[..1])? == 0 {
                    break;
                }
                read.read_exact(&mut event[1..])?;
                event.resize(event_len(&event), 0);
                read.read_exact(&mut event[LOG_EVENT_HEADER_LEN..])?;
                f(&event)?;
            }
        }
        let mut rest = self.mem.as_slice();
        while !rest.is_empty() {
            let (event, after) = rest.split_at(event_len(rest));
            f(event)?;
            rest = after;
        }
        Ok(())
    }
}

fn tempfile() -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = session::GLOBAL.tmpdir.get();
    let dir = dir.map_or("/tmp".into(), |d| String::from_utf8_lossy(&d).into_owned());
    let dir = dir.split(':').next().unwrap_or("/tmp").to_owned();
    // O_TMPFILE: nobody else sees it, and it is gone with the server.
    let mut options = File::options();
    options.read(true).write(true).mode(0o600);
    options.custom_flags(0o20_000_000 | 0o200_000).open(dir)
}

/// `Rows_log_event` while rows are added to it: an event whose length is not final
pub struct PendingRows {
    pub event: Vec<u8>,
    pub head: RowsEvent,
}

/// A place to go back to, and what the flags said there: `cache_state`
#[derive(Clone, Copy)]
pub struct Position {
    at: u64,
    events: u64,
    with_sbr: bool,
    with_rbr: bool,
}

/// `binlog_cache_data`
#[derive(Default)]
pub struct CacheData {
    pub storage: CacheStorage,
    pub pending: Option<PendingRows>,
    /// A buffer that the next pending event takes
    spare: Vec<u8>,
    /// `m_event_counter`
    pub events: u64,
    /// Where the events of the statement begin: `before_stmt_pos`
    pub prev_position: Option<Position>,
    pub with_xid: bool,
    /// Statements, which the event of the GTID has to tell of
    pub with_sbr: bool,
    pub with_rbr: bool,
    /// `cannot_rollback`: a table without transactions was changed, too.
    pub cannot_rollback: bool,
    pub incident: bool,
    pub finalized: bool,
    /// The cache is full: what comes is not written.
    pub write_error: Option<io::ErrorKind>,
}

/// What the variables allow
#[derive(Clone, Copy)]
pub struct Limits {
    pub cache_size: u64,
    pub max_cache_size: u64,
}

/// The bytes of an event that is not to be larger than the cache may become
#[derive(Debug)]
pub enum CacheError {
    Full,
    Io(io::Error),
}

impl CacheData {
    /// `is_binlog_empty`
    pub fn is_empty(&self) -> bool {
        self.storage.is_empty() && self.pending.is_none()
    }

    /// `write_event`
    pub fn write_event(
        &mut self,
        limits: Limits,
        header: &Header,
        body: impl FnOnce(&mut Vec<u8>),
    ) -> Result<(), CacheError> {
        let before = self.storage.len();
        write_event(self.storage.memory(), header, body);
        match header.type_code {
            LogEventType::QUERY_EVENT | LogEventType::EXECUTE_LOAD_QUERY_EVENT => {}
            LogEventType::TABLE_MAP_EVENT => self.with_rbr = true,
            LogEventType::XID_EVENT => self.with_xid = true,
            _ => {}
        }
        self.wrote(limits, before)
    }

    fn wrote(&mut self, limits: Limits, before: u64) -> Result<(), CacheError> {
        if self.storage.len() > limits.max_cache_size {
            self.storage.truncate(before);
            return Err(CacheError::Full);
        }
        self.events += 1;
        self.storage.written(limits.cache_size).map_err(CacheError::Io)
    }

    /// The buffer of a new pending event
    pub fn take_spare(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.spare)
    }

    /// `flush_pending_event`; at the end of a statement the last one of it says so.
    pub fn flush_pending_event(&mut self, limits: Limits, stmt_end: bool) -> Result<(), CacheError> {
        let Some(mut pending) = self.pending.take() else {
            return Ok(());
        };
        if stmt_end {
            let at = LOG_EVENT_HEADER_LEN + 6;
            pending.event[at] |= STMT_END_F as u8;
        }
        let len = pending.event.len() as u32;
        put_u32(&mut pending.event, EVENT_LEN_OFFSET, len);
        let before = self.storage.len();
        self.storage.memory().extend_from_slice(&pending.event);
        pending.event.clear();
        pending.event.shrink_to(1 << 16);
        self.spare = pending.event;
        self.wrote(limits, before)
    }

    /// `overwrite_cache_with_payload_event`: one event takes the place of all.
    pub fn compress(&mut self, limits: Limits, header: &Header) -> Result<(), CacheError> {
        let mut events = Vec::with_capacity(self.storage.len() as usize);
        let read = self.storage.for_each_event(|event| {
            events.extend_from_slice(event);
            Ok(())
        });
        read.map_err(CacheError::Io)?;
        let payload = crate::payload::compress(&events);
        self.storage.truncate(0);
        self.events = 0;
        self.write_event(limits, header, |out| payload.write_body(out))
    }

    /// `reset`
    pub fn reset(&mut self) {
        let (mut storage, spare) = (std::mem::take(&mut self.storage), self.take_spare());
        storage.clear();
        *self = CacheData {
            storage,
            spare,
            ..CacheData::default()
        };
    }

    /// `cache_state_checkpoint`
    pub fn position(&self) -> Position {
        Position {
            at: self.storage.len(),
            events: self.events,
            with_sbr: self.with_sbr,
            with_rbr: self.with_rbr,
        }
    }

    /// `restore_savepoint`, `restore_prev_position`
    pub fn restore(&mut self, to: Position) {
        self.pending = None;
        self.storage.truncate(to.at);
        (self.events, self.with_sbr, self.with_rbr) = (to.events, to.with_sbr, to.with_rbr);
    }
}
