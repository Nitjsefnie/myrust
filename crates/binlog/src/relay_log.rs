// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/binlog.cc (MYSQL_BIN_LOG with `is_relay_log`), sql/rpl_rli.cc (the relay log of a channel).

//! The log in which a channel keeps what its source has sent until it is applied.

use crate::binlog::{EndPos, LogFile, checksum_alg, next_name};
use crate::binlog_index::BinlogIndex;
use binlog_event::control_events::RotateEvent;
use binlog_event::gtid::GtidSet;
use binlog_event::log_event::Body;
use binlog_event::*;
use parking_lot::{MappedMutexGuard, Mutex, MutexGuard};
use session::GLOBAL;
use std::io;
use std::sync::Arc;

/// `Relay_log_info::relay_log`
pub struct RelayLog {
    base: String,
    index_name: String,
    /// `LOCK_log`
    inner: Mutex<Option<Open>>,
    /// How far the applier may read
    pub end: Arc<EndPos>,
}

/// The relay log that is written to. Who has it has `LOCK_log`.
pub struct Open {
    file: LogFile,
    index: BinlogIndex,
    /// `relay_log_checksum_alg`
    pub alg: ChecksumAlg,
    /// Events since the file was synced
    sync_counter: u64,
}

impl RelayLog {
    /// Nothing is opened yet: a channel without a source has no files.
    pub fn new(base: String, index_name: String) -> RelayLog {
        RelayLog {
            base,
            index_name,
            inner: Mutex::new(None),
            end: Arc::default(),
        }
    }

    pub fn index_name(&self) -> &str {
        &self.index_name
    }

    pub fn is_open(&self) -> bool {
        self.inner.lock().is_some()
    }

    /// `open_index_file`, `open_binlog`: the log goes on in a new file. `previous` is what the files before it have.
    pub fn open(&self, previous: &GtidSet) -> io::Result<()> {
        let mut inner = self.inner.lock();
        if inner.is_some() {
            return Ok(());
        }
        let mut index = BinlogIndex::open(&self.index_name)?;
        let alg = checksum_alg();
        let file = self.new_file(&mut index, alg, previous)?;
        self.end.update(&file.name, file.pos);
        *inner = Some(Open {
            file,
            index,
            alg,
            sync_counter: 0,
        });
        Ok(())
    }

    /// The names of the files that the last run of the server has left
    pub fn old_logs(&self) -> io::Result<Vec<String>> {
        Ok(BinlogIndex::open(&self.index_name)?.logs().to_vec())
    }

    fn new_file(&self, index: &mut BinlogIndex, alg: ChecksumAlg, previous: &GtidSet) -> io::Result<LogFile> {
        let name = next_name(&self.base, None)?;
        index.register(std::slice::from_ref(&name))?;
        let file = LogFile::open_with(name, 0, Some(previous), alg, LOG_EVENT_RELAY_LOG_F)?;
        index.add(&file.name)?;
        index.forget_register();
        Ok(file)
    }

    /// `LOCK_log`; `None` when no file is open.
    pub fn lock(&self) -> Option<MappedMutexGuard<'_, Open>> {
        MutexGuard::try_map(self.inner.lock(), Option::as_mut).ok()
    }

    pub fn logs(&self) -> Vec<String> {
        let inner = self.inner.lock();
        inner.as_ref().map_or(Vec::new(), |o| o.index.logs().to_vec())
    }

    /// `get_current_log`
    pub fn current(&self) -> Option<(String, u64)> {
        self.inner.lock().as_ref().map(|o| (o.file.name.clone(), o.file.pos))
    }

    /// `make_log_name`: a file by the last part of its name, as the index has it
    pub fn log_name_of(&self, ident: &str) -> String {
        let dir = self.base.rfind('/').map_or("", |i| &self.base[..=i]);
        format!("{dir}{}", ident.rsplit('/').next().unwrap_or(ident))
    }

    /// `log_space_total`
    pub fn space(&self) -> u64 {
        let inner = self.inner.lock();
        let Some(open) = inner.as_ref() else { return 0 };
        let old = open.index.logs().iter().filter(|name| **name != open.file.name);
        let old: u64 = old.map(|name| std::fs::metadata(name).map_or(0, |m| m.len())).sum();
        old + open.file.pos
    }

    /// `rotate_relay_log`: `description` is the event of the source that says how its events are written.
    pub fn rotate(&self, open: &mut Open, description: Option<&[u8]>, previous: &GtidSet) -> io::Result<()> {
        let name = next_name(&self.base, None)?;
        let ident = name.rsplit('/').next().unwrap_or(&name).as_bytes().to_vec();
        let rotate = RotateEvent {
            pos: BIN_LOG_HEADER_SIZE,
            new_log_ident: ident,
        };
        open.file
            .write_body(LogEventType::ROTATE_EVENT, LOG_EVENT_RELAY_LOG_F, &Body::Rotate(rotate));
        open.file.flush()?;
        self.end.update(&open.file.name, open.file.pos);
        let mut file = self.new_file(&mut open.index, open.alg, previous)?;
        if let Some(description) = description {
            file.append_raw(description);
            file.flush()?;
        }
        open.file.file.sync_all()?;
        self.end.update(&file.name, file.pos);
        open.file = file;
        Ok(())
    }

    /// `purge_logs(…, included = false)`: the files before this one are applied.
    pub fn purge_before(&self, name: &str) -> io::Result<u64> {
        let mut inner = self.inner.lock();
        let Some(open) = inner.as_mut() else { return Ok(0) };
        let n = open.index.position(name).unwrap_or(0);
        if n == 0 { Ok(0) } else { open.index.purge(n, |_, _| {}) }
    }

    /// `reset_logs`: all files go, and with `delete_only` no new one comes.
    pub fn reset(&self, delete_only: bool) -> io::Result<()> {
        let mut inner = self.inner.lock();
        let mut index = match inner.take() {
            Some(open) => open.index,
            None => BinlogIndex::open(&self.index_name)?,
        };
        index.delete(|_, _| true);
        drop(inner);
        self.end.update("", 0);
        match delete_only {
            true => Ok(()),
            false => self.open(&GtidSet::default()),
        }
    }

    /// The server stops, or the channel is no more in use: the file is ended.
    pub fn close(&self) {
        if let Some(mut open) = self.inner.lock().take() {
            open.file
                .write_body(LogEventType::STOP_EVENT, LOG_EVENT_RELAY_LOG_F, &Body::Stop);
            let _ = open.file.flush();
            let _ = open.file.file.sync_all();
        }
    }
}

impl Open {
    pub fn name(&self) -> &str {
        &self.file.name
    }

    pub fn pos(&self) -> u64 {
        self.file.pos
    }

    /// `write_buffer`: an event as the source has sent it
    pub fn write_raw(&mut self, event: &[u8]) {
        self.file.append_raw(event);
    }

    /// `write_event`: an event of the replica's own, as if it were the source's; `pos` is where it stands there.
    pub fn write_made(&mut self, type_code: LogEventType, flags: u16, body: &Body) {
        let header = Header::new(type_code, 0, 0, flags);
        let mut event = Vec::new();
        write_event(&mut event, &header, |out| body.write(out));
        let alg = std::mem::replace(&mut self.file.alg, self.alg);
        self.file.append(&event);
        self.file.alg = alg;
    }

    /// `flush_and_sync`, `update_binlog_end_pos`
    pub fn flush(&mut self, end: &EndPos) -> io::Result<()> {
        self.file.flush()?;
        self.sync_counter += 1;
        let period = u64::from(GLOBAL.sync_relay_log.get());
        if period > 0 && self.sync_counter >= period {
            self.sync_counter = 0;
            self.file.file.sync_data()?;
        }
        end.update(&self.file.name, self.file.pos);
        Ok(())
    }
}
