// Copyright (c) 2009, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/binlog.cc (MYSQL_BIN_LOG), sql/rpl_commit_stage_manager.cc, sql/rpl_trx_tracking.cc.

//! The log: its files, and the order in which transactions come into it.
//!
//! Sessions that commit at the same time are written by the first of them, and synced together. MySQL's first session also commits for the others in the
//! engines; here each does so itself, one after the other in the order of the log, since a session belongs to its thread.

use crate::binlog_cache::CacheData;
use crate::binlog_index::{BinlogIndex, create};
use crate::binlog_reader::BinlogFileReader;
use crate::rpl_gtid_state::{gtid_state, save_gtids_of_last_binlog_into_table};
use binlog_event::control_events::*;
use binlog_event::gtid::{GtidSet, GtidSpecification, OwnedGtid};
use binlog_event::log_event::Body;
use binlog_event::*;
use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, Logged, log_err};
use errors::*;
use parking_lot::{Condvar, Mutex, MutexGuard};
use session::{GLOBAL, KilledState, Reported, Thd, my_micro_time};
use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};

/// `MAX_LOG_UNIQUE_FN_EXT`
const MAX_LOG_UNIQUE_FN_EXT: u64 = 0x7FFF_FFFF;

/// The file that is written to: what `LOCK_log` guards
pub(crate) struct LogFile {
    pub(crate) file: Arc<File>,
    /// As the index has it
    pub(crate) name: String,
    pub(crate) pos: u64,
    pub(crate) alg: ChecksumAlg,
    /// What is not in the file yet
    buf: Vec<u8>,
    /// `Logical_clock`: the last number of a transaction in this log
    clock: i64,
    sync_counter: u32,
}

/// The log is open. The locks are taken in the order in which they stand here.
static LOCK_LOG: Mutex<Option<LogFile>> = Mutex::new(None);
static LOCK_SYNC: Mutex<()> = Mutex::new(());
static LOCK_INDEX: Mutex<Option<BinlogIndex>> = Mutex::new(None);
static IS_OPEN: AtomicBool = AtomicBool::new(false);
/// `max_committed_transaction`: what every transaction that prepares from now on has seen
static MAX_COMMITTED: AtomicU64 = AtomicU64::new(0);

/// `LOCK_binlog_end_pos`, `update_cond`: the log that is written to, and how far it may be read by others
#[derive(Default)]
pub struct EndPos {
    at: Mutex<(String, u64)>,
    changed: Condvar,
}

impl EndPos {
    /// `update_binlog_end_pos`
    pub fn update(&self, name: &str, pos: u64) {
        let mut at = self.at.lock();
        if at.0 != name {
            name.clone_into(&mut at.0);
        }
        at.1 = pos;
        self.changed.notify_all();
    }

    pub fn get(&self) -> (String, u64) {
        self.at.lock().clone()
    }

    /// Those who wait look again.
    pub fn wake(&self) {
        let _at = self.at.lock();
        self.changed.notify_all();
    }

    /// `wait_for_update`: until the log has more than `pos` bytes, goes on in another file, or the session is to stop. `false`: the time was over first.
    pub fn wait(self: &Arc<Self>, thd: &Thd, (name, pos): (&str, u64), timeout: Option<Duration>) -> bool {
        let own = self.clone();
        thd.shared.enter_cond(move || own.wake());
        let until = timeout.map(|t| Instant::now() + t);
        let mut at = self.at.lock();
        let mut in_time = true;
        while in_time && at.0 == name && at.1 <= pos && thd.shared.killed() == KilledState::NotKilled {
            match until {
                Some(until) => in_time = !self.changed.wait_until(&mut at, until).timed_out(),
                None => self.changed.wait(&mut at),
            }
        }
        drop(at);
        thd.shared.exit_cond();
        in_time
    }
}

pub static END_POS: LazyLock<Arc<EndPos>> = LazyLock::new(Arc::default);

/// Whose turn it is to commit in the engines, and how many prepared transactions of the log have not (`m_atomic_prep_xids`)
#[derive(Default)]
struct Turns {
    given: u64,
    now: u64,
    prepared: u64,
}
static TURNS: Mutex<Turns> = Mutex::new(Turns {
    given: 0,
    now: 0,
    prepared: 0,
});
static TURN_COND: Condvar = Condvar::new();

/// `ha_flush_logs`: the engines' logs go to the disk before this one tells of what they prepared. Brought at the start.
pub static FLUSH_ENGINES: OnceLock<fn()> = OnceLock::new();

/// `is_open`
pub fn is_open() -> bool {
    IS_OPEN.load(Acquire)
}

fn index() -> parking_lot::MappedMutexGuard<'static, BinlogIndex> {
    MutexGuard::map(LOCK_INDEX.lock(), |i| i.get_or_insert_default())
}

/// `generate_new_name`, `find_uniq_filename`: the number after the highest one of the files that are there
pub(crate) fn next_name(base: &str, wanted: Option<u64>) -> io::Result<String> {
    let (dir, file) = base
        .rsplit_once('/')
        .map_or((".", base), |(d, f)| (if d.is_empty() { "/" } else { d }, f));
    let mut highest = 0;
    for entry in std::fs::read_dir(dir)?.flatten() {
        let name = entry.file_name();
        let number = name
            .to_str()
            .and_then(|n| n.strip_prefix(file)?.strip_prefix('.')?.parse().ok());
        highest = highest.max(number.unwrap_or(0));
    }
    let number = wanted.unwrap_or(highest + 1);
    if number > MAX_LOG_UNIQUE_FN_EXT {
        return Err(io::Error::other(format!(
            "Log filename extension number exhausted: {number:06}"
        )));
    }
    Ok(format!("{base}.{number:06}"))
}

pub(crate) fn checksum_alg() -> ChecksumAlg {
    ChecksumAlg::from_byte(GLOBAL.binlog_checksum.get() as u8)
}

fn now() -> u32 {
    (my_micro_time() / 1_000_000) as u32
}

impl LogFile {
    /// `open_binlog`: a new file with the events that begin a log. `created` is the time if the server has started just now.
    fn open(name: String, created: u32, previous: Option<&GtidSet>) -> io::Result<LogFile> {
        let mut log = LogFile::open_with(name, created, previous, checksum_alg(), 0)?;
        // The flag stands outside of the checksum.
        let at = BIN_LOG_HEADER_SIZE + FLAGS_OFFSET as u64;
        log.file.write_all_at(&[LOG_EVENT_BINLOG_IN_USE_F as u8], at)?;
        log.sync_counter = 0;
        log.file.sync_all()?;
        Ok(log)
    }

    /// The same for a log of any kind; `flags` are those of its first events.
    pub(crate) fn open_with(
        name: String,
        created: u32,
        previous: Option<&GtidSet>,
        alg: ChecksumAlg,
        flags: u16,
    ) -> io::Result<LogFile> {
        let mut log = LogFile {
            file: Arc::new(create(&name)?),
            name,
            pos: 0,
            alg,
            buf: BINLOG_MAGIC.to_vec(),
            clock: 0,
            sync_counter: 0,
        };
        log.pos = BIN_LOG_HEADER_SIZE;
        let version = session::sys_vars_hooks::text_of(GLOBAL.version.get());
        let fde = FormatDescriptionEvent::new(&version, alg, created);
        let header = log.header(LogEventType::FORMAT_DESCRIPTION_EVENT, flags);
        let mut event = Vec::new();
        write_event(&mut event, &header, |out| fde.write_body(out));
        // It has a checksum whether others have one or not.
        append_to_log(&mut log.buf, &event, log.pos, ChecksumAlg::Crc32);
        log.pos += (event.len() + BINLOG_CHECKSUM_LEN) as u64;
        if let Some(previous) = previous {
            let body = Body::PreviousGtids(previous.clone());
            log.write_body(
                LogEventType::PREVIOUS_GTIDS_LOG_EVENT,
                LOG_EVENT_IGNORABLE_F | flags,
                &body,
            );
        }
        log.flush()?;
        Ok(log)
    }

    fn header(&self, type_code: LogEventType, flags: u16) -> Header {
        Header::new(type_code, now(), GLOBAL.server_id.get() as u32, flags)
    }

    pub(crate) fn append(&mut self, event: &[u8]) {
        append_to_log(&mut self.buf, event, self.pos, self.alg);
        self.pos += (event.len() + self.alg.len()) as u64;
    }

    pub(crate) fn write_body(&mut self, type_code: LogEventType, flags: u16, body: &Body) {
        let (header, mut event) = (self.header(type_code, flags), Vec::new());
        write_event(&mut event, &header, |out| body.write(out));
        self.append(&event);
    }

    /// An event of another server, with its checksum, as it is
    pub(crate) fn append_raw(&mut self, event: &[u8]) {
        self.buf.extend_from_slice(event);
        self.pos += event.len() as u64;
    }

    pub(crate) fn flush(&mut self) -> io::Result<()> {
        let written = (&*self.file).write_all(&self.buf);
        self.buf.clear();
        self.buf.shrink_to(1 << 20);
        written
    }

    /// `close`: the file was ended well.
    fn close(mut self) -> io::Result<()> {
        self.flush()?;
        let flags = [0; 2];
        self.file
            .write_all_at(&flags, BIN_LOG_HEADER_SIZE + FLAGS_OFFSET as u64)?;
        self.file.sync_all()
    }
}

/// `exec_binlog_error_action_abort`, or with `IGNORE_ERROR` the log is closed and the server goes on without one.
fn write_failed(log: &mut Option<LogFile>, e: &io::Error) {
    let errno = e.raw_os_error().unwrap_or(0);
    let name = log.as_ref().map_or(String::new(), |l| l.name.clone());
    const ABORT_SERVER: u64 = 1;
    if GLOBAL.binlog_error_action.get() == ABORT_SERVER {
        log_err!(
            ERROR_LEVEL,
            ER_BINLOG_LOGGING_NOT_POSSIBLE,
            "An error occurred during flush or sync stage of the commit. 'binlog_error_action' is set to 'ABORT_SERVER'. Server is being stopped."
        );
        error_log::flush_error_log_messages();
        std::process::abort();
    }
    log_err!(ERROR_LEVEL, ER_BINLOG_CANT_USE_FOR_LOGGING, &name, errno);
    *log = None;
    IS_OPEN.store(false, Release);
}

/// The names of the log without its number, and of the index, as they stand in the index
pub struct Names {
    pub base: String,
    pub index: String,
}

static NAMES: OnceLock<Names> = OnceLock::new();

fn names() -> &'static Names {
    NAMES.get().expect("set when the log was opened")
}

/// `init_gtid_sets`: what stands in all logs, and what was in those that are gone: `gtids_in_binlog`, `purged_gtids_from_binlog`
fn init_gtid_sets(logs: &[String]) -> Result<(GtidSet, GtidSet), Logged> {
    let read = |name: &str, whole: bool| {
        let mut previous = None;
        let mut all = GtidSet::default();
        let failed = |e: crate::binlog_reader::ReadError| {
            log_err!(ERROR_LEVEL, ER_BINLOG_FILE_OPEN_FAILED, &e.text());
            Logged
        };
        let mut reader = BinlogFileReader::open(name, GLOBAL.source_verify_checksum.get()).map_err(failed)?;
        // A log that ends within an event is one of a crash: what stands before is good.
        while let Ok(Some((_, event))) = reader.next_event() {
            match event.body {
                Body::PreviousGtids(set) => {
                    all.add_gtid_set(&set);
                    previous = Some(set);
                    if !whole {
                        break;
                    }
                }
                Body::Gtid(gtid) => {
                    if let Some(gtid) = gtid.gtid {
                        all.add_gtid(&gtid.tsid, gtid.gno);
                    } else if !whole {
                        break;
                    }
                }
                _ => {}
            }
        }
        Ok((previous, all))
    };
    let simple = GLOBAL.binlog_gtid_simple_recovery.get();
    let mut all = GtidSet::default();
    for name in logs.iter().rev() {
        let (previous, found) = read(name, true)?;
        if previous.is_some() || simple {
            all = found;
            break;
        }
    }
    let mut lost = GtidSet::default();
    for name in logs {
        let (previous, _) = read(name, false)?;
        if let Some(previous) = previous {
            lost = previous;
            break;
        }
        if simple {
            break;
        }
    }
    Ok((all, lost))
}

/// `open_index_file`, `open_binlog` at the start of the server, and what `mysqld_main` does for the sets of GTIDs then.
pub fn open_at_start(names: Names) -> Result<(), Logged> {
    let names = NAMES.get_or_init(|| names);
    let failed = |e: io::Error| {
        log_err!(
            ERROR_LEVEL,
            ER_BINLOG_CANT_USE_FOR_LOGGING,
            &names.base,
            e.raw_os_error().unwrap_or(0)
        );
        Logged
    };
    let mut index = BinlogIndex::open(&names.index).map_err(failed)?;
    let (in_binlog, purged) = init_gtid_sets(index.logs())?;
    let mut state = gtid_state();
    let mut new = in_binlog.clone();
    new.remove_gtid_set(&state.executed_gtids);
    if !new.is_empty() {
        // The table did not hear of the last log.
        crate::rpl_gtid_state::persistor().save(&new).map_err(|_| Logged)?;
        state.executed_gtids.add_gtid_set(&new);
    }
    let mut only_in_table = state.executed_gtids.clone();
    only_in_table.remove_gtid_set(&in_binlog);
    state.lost_gtids.add_gtid_set(&only_in_table);
    state.lost_gtids.add_gtid_set(&purged);
    state.gtids_only_in_table = only_in_table;
    state.previous_gtids_logged = in_binlog.clone();
    drop(state);
    let name = next_name(&names.base, None).map_err(failed)?;
    index.register(std::slice::from_ref(&name)).map_err(failed)?;
    let log = LogFile::open(name, now(), Some(&in_binlog)).map_err(failed)?;
    index.add(&log.name).map_err(failed)?;
    index.forget_register();
    END_POS.update(&log.name, log.pos);
    *LOCK_INDEX.lock() = Some(index);
    *LOCK_LOG.lock() = Some(log);
    IS_OPEN.store(true, Release);
    auto_purge();
    Ok(())
}

/// `open_binlog(opt_name)`, `Binlog_recovery::recover`: the transactions of the last log, if the server did not end it. What a crash has left behind the
/// last whole transaction is cut off. Before the engines start.
pub fn recover(names: &Names) -> HashSet<u64> {
    let mut xids = HashSet::new();
    let text = std::fs::read_to_string(&names.index).unwrap_or_default();
    let Some(last) = text.lines().rfind(|l| !l.is_empty()) else {
        return xids;
    };
    let in_use = |flag: &[u8; 1]| flag[0] & LOG_EVENT_BINLOG_IN_USE_F as u8 != 0;
    let mut flag = [0; 1];
    let at = BIN_LOG_HEADER_SIZE + FLAGS_OFFSET as u64;
    let Ok(file) = File::options().read(true).write(true).open(last) else {
        return xids;
    };
    if file.read_exact_at(&mut flag, at).is_err() || !in_use(&flag) {
        return xids;
    }
    log_err!(INFORMATION_LEVEL, ER_BINLOG_RECOVERING_AFTER_CRASH_USING, last);
    let Ok(mut reader) = BinlogFileReader::open(last, false) else {
        return xids;
    };
    let (mut valid, mut in_transaction) = (reader.pos, false);
    while let Ok(Some((_, event))) = reader.next_event() {
        match &event.body {
            Body::Query(e) if e.query == b"BEGIN" || e.query.starts_with(b"XA START") => in_transaction = true,
            Body::Query(e) if e.query == b"COMMIT" || e.query == b"ROLLBACK" => in_transaction = false,
            Body::Query(e) => xids.extend(e.status.ddl_xid),
            Body::Xid(xid) => {
                xids.insert(*xid);
                in_transaction = false;
            }
            Body::XaPrepare(_) => in_transaction = false,
            _ => {}
        }
        if !in_transaction && !matches!(event.body, Body::Gtid(_)) {
            valid = reader.pos;
        }
    }
    let _ = file.set_len(valid);
    let _ = file.write_all_at(&[flag[0] & !(LOG_EVENT_BINLOG_IN_USE_F as u8)], at);
    let _ = file.sync_all();
    xids
}

/// The server stops: `close(LOG_CLOSE_INDEX | LOG_CLOSE_STOP_EVENT)`
pub fn close_at_end() {
    if !is_open() {
        return;
    }
    let _ = save_gtids_of_last_binlog_into_table();
    IS_OPEN.store(false, Release);
    if let Some(mut log) = LOCK_LOG.lock().take() {
        log.write_body(LogEventType::STOP_EVENT, 0, &Body::Stop);
        let _ = log.close();
    }
}

/// `new_file_impl`: the log goes on in a new file.
fn new_file(log: &mut Option<LogFile>) -> io::Result<()> {
    let Some(mut old) = log.take() else {
        return Ok(());
    };
    // The next crash has to look into the last log only.
    let mut turns = TURNS.lock();
    TURN_COND.wait_while(&mut turns, |t| t.prepared > 0);
    drop(turns);
    let _ = save_gtids_of_last_binlog_into_table();
    let name = next_name(&names().base, None)?;
    let ident = name.rsplit('/').next().unwrap_or(&name).as_bytes().to_vec();
    let rotate = RotateEvent {
        pos: BIN_LOG_HEADER_SIZE,
        new_log_ident: ident,
    };
    old.write_body(LogEventType::ROTATE_EVENT, 0, &Body::Rotate(rotate));
    let (old_name, old_pos) = (old.name.clone(), old.pos);
    old.flush()?;
    END_POS.update(&old_name, old_pos);
    let mut index = index();
    index.register(std::slice::from_ref(&name))?;
    let previous = {
        let state = gtid_state();
        let mut logged = state.executed_gtids.clone();
        logged.remove_gtid_set(&state.gtids_only_in_table);
        logged
    };
    let new = LogFile::open(name, 0, Some(&previous))?;
    index.add(&new.name)?;
    index.forget_register();
    drop(index);
    old.close()?;
    MAX_COMMITTED.store(0, Release);
    END_POS.update(&new.name, new.pos);
    *log = Some(new);
    Ok(())
}

/// `rotate_and_purge`: FLUSH BINARY LOGS, or a log that has become too long
pub fn rotate_and_purge(force_rotate: bool) {
    let mut log = LOCK_LOG.lock();
    let large = log.as_ref().is_some_and(|l| l.pos >= GLOBAL.max_binlog_size.get());
    if !force_rotate && !large {
        return;
    }
    if let Err(e) = new_file(&mut log) {
        write_failed(&mut log, &e);
    }
    drop(log);
    auto_purge();
}

/// `Sys_var_enum_binlog_checksum::global_update`: another checksum begins with another file.
pub fn rotate_for_checksum(store: impl FnOnce()) {
    let mut log = LOCK_LOG.lock();
    store();
    if let Err(e) = new_file(&mut log) {
        write_failed(&mut log, &e);
    }
}

/// `auto_purge`
fn auto_purge() {
    let seconds = GLOBAL.binlog_expire_logs_seconds.get();
    if !is_open() || !GLOBAL.binlog_expire_logs_auto_purge.get() || seconds == 0 {
        return;
    }
    let before = (my_micro_time() / 1_000_000).saturating_sub(seconds);
    let _ = purge_logs_before_date(before, &mut |_, _| {});
}

/// What PURGE tells of a file that it could not remove
pub type PurgeWarning<'a> = &'a mut dyn FnMut(&str, &io::Error);

/// `purge_logs`: the first `n` logs go, and with them what they had of GTIDs.
fn purge_first(index: &mut BinlogIndex, n: usize, warn: PurgeWarning) -> io::Result<()> {
    if n == 0 {
        return Ok(());
    }
    index.purge(n, |name, e| {
        log_err!(INFORMATION_LEVEL, ER_BINLOG_CANT_DELETE_FILE, name);
        warn(name, e);
    })?;
    if let Ok((_, lost)) = init_gtid_sets(&index.logs()[..index.logs().len().min(1)]) {
        let mut state = gtid_state();
        let only_in_table = state.gtids_only_in_table.clone();
        state.lost_gtids = lost;
        state.lost_gtids.add_gtid_set(&only_in_table);
    }
    Ok(())
}

/// `purge_logs(to_log)`. `false`: the index has no such log.
pub fn purge_logs_to(to_log: &str, warn: PurgeWarning) -> io::Result<bool> {
    let mut index = index();
    let name = log_name_of(to_log);
    let Some(n) = index.position(&name) else {
        return Ok(false);
    };
    purge_first(&mut index, n, warn).map(|()| true)
}

/// `purge_logs_before_date`, in seconds since 1970; the log in use stays.
pub fn purge_logs_before_date(before: u64, warn: PurgeWarning) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let mut index = index();
    let old = |name: &String| std::fs::metadata(name).map_or(true, |m| (m.mtime() as u64) < before);
    let most = index.logs().len().saturating_sub(1);
    let n = index.logs()[..most].iter().take_while(|name| old(name)).count();
    purge_first(&mut index, n, warn)
}

/// `make_log_name`: a log by the last part of its name, as the index has it
pub fn log_name_of(ident: &str) -> String {
    let base = &names().base;
    let dir = base.rfind('/').map_or("", |i| &base[..=i]);
    format!("{dir}{}", ident.rsplit('/').next().unwrap_or(ident))
}

/// `reset_logs`: all logs and the history of GTIDs go; the next log has that number.
pub fn reset_logs(number: Option<u64>) -> io::Result<()> {
    let mut log = LOCK_LOG.lock();
    let mut turns = TURNS.lock();
    TURN_COND.wait_while(&mut turns, |t| t.prepared > 0);
    drop(turns);
    *log = None;
    let mut index = index();
    index.delete(|name, _| {
        log_err!(INFORMATION_LEVEL, ER_BINLOG_CANT_DELETE_FILE, name);
    });
    crate::rpl_gtid_state::clear();
    let opened = BinlogIndex::open(&names().index).and_then(|new| {
        *index = new;
        let name = next_name(&names().base, Some(number.unwrap_or(1)))?;
        let new = LogFile::open(name, now(), Some(&GtidSet::default()))?;
        index.add(&new.name)?;
        Ok(new)
    });
    MAX_COMMITTED.store(0, Release);
    match opened {
        Ok(new) => {
            END_POS.update(&new.name, new.pos);
            *log = Some(new);
            Ok(())
        }
        Err(e) => {
            write_failed(&mut log, &e);
            Err(e)
        }
    }
}

/// `get_current_log`: its name as the index has it, and its length
pub fn get_current_log() -> Option<(String, u64)> {
    LOCK_LOG.lock().as_ref().map(|l| (l.name.clone(), l.pos))
}

/// All logs, as the index has them
pub fn logs() -> Vec<String> {
    index().logs().to_vec()
}

/// A transaction on its way into the log
struct Entry {
    state: Mutex<EntryState>,
    cond: Condvar,
}

struct EntryState {
    done: bool,
    server_id: u32,
    caches: [CacheData; 2],
    thread_id: u32,
    gtid_next: GtidSpecification,
    owned_gtid: OwnedGtid,
    when: u32,
    last_committed: i64,
    original_commit_timestamp: Option<u64>,
    error: Option<u32>,
    turn: Option<u64>,
}

static FLUSH_QUEUE: Mutex<Vec<Arc<Entry>>> = Mutex::new(Vec::new());

/// The number that the transactions of a session that prepares now depend on: `get_max_committed_timestamp`
pub fn max_committed_timestamp() -> i64 {
    MAX_COMMITTED.load(Acquire) as i64
}

/// `write_transaction`, `assign_automatic_gtids_to_flush_group`, of one session. `Err` in `state` is an error of the session, one that is returned of the file.
fn write_entry(log: &mut LogFile, state: &mut EntryState) -> io::Result<()> {
    if state.owned_gtid == OwnedGtid::None {
        match gtid_state().assign_gtid(state.thread_id, &state.gtid_next) {
            Some(gtid) => state.owned_gtid = gtid,
            None => {
                state.error = Some(ER_GNO_EXHAUSTED);
                return Ok(());
            }
        }
    }
    let version = session::sys_vars_hooks::text_of(GLOBAL.version.get());
    let mut numbers = version
        .split(|c: char| !c.is_ascii_digit())
        .map(|n| n.parse::<u32>().unwrap_or(0));
    let version = (0..3).fold(0, |v, _| v * 100 + numbers.next().unwrap_or(0));
    for cache in &mut state.caches {
        if !cache.finalized {
            continue;
        }
        log.clock += 1;
        let immediate = my_micro_time();
        let mut gtid = GtidEvent {
            gtid: match &state.owned_gtid {
                OwnedGtid::Gtid(gtid) => Some(gtid.clone()),
                _ => None,
            },
            may_have_sbr_stmts: cache.with_sbr || !cache.with_rbr,
            last_committed: state.last_committed.min(log.clock - 1),
            sequence_number: log.clock,
            original_commit_timestamp: state.original_commit_timestamp.unwrap_or(immediate),
            immediate_commit_timestamp: immediate,
            transaction_length: 0,
            original_server_version: version,
            immediate_server_version: version,
            commit_group_ticket: None,
        };
        gtid.set_transaction_length(cache.storage.len() + cache.events * log.alg.len() as u64, log.alg);
        let mut event = Vec::with_capacity(128);
        let header = Header::new(gtid.type_code(), state.when, state.server_id, 0);
        write_event(&mut event, &header, |out| gtid.write_body(out));
        log.append(&event);
        cache.storage.for_each_event(|event| {
            log.append(event);
            if log.buf.len() > 1 << 20 { log.flush() } else { Ok(()) }
        })?;
    }
    Ok(())
}

/// The flush and the sync stage for all that wait. Gives `LOCK_log` back before it syncs, so that the next ones can be written meanwhile.
fn lead(mut guard: MutexGuard<'static, Option<LogFile>>) {
    let group = std::mem::take(&mut *FLUSH_QUEUE.lock());
    if let Some(flush) = FLUSH_ENGINES.get() {
        flush();
    }
    let order = GLOBAL.binlog_order_commits.get();
    let mut failed = None;
    for entry in &group {
        let mut state = entry.state.lock();
        let Some(log) = guard.as_mut() else { break };
        if let Err(e) = write_entry(log, &mut state) {
            failed = Some(e);
            break;
        }
        let mut turns = TURNS.lock();
        if state.caches.iter().any(|c| c.with_xid && c.finalized) {
            turns.prepared += 1;
        }
        if order {
            state.turn = Some(turns.given);
            turns.given += 1;
        }
    }
    let mut sync = None;
    if let Some(log) = guard.as_mut() {
        let period = GLOBAL.sync_binlog.get();
        log.sync_counter += 1;
        if let Err(e) = log.flush() {
            failed = failed.or(Some(e));
        } else if period > 0 && log.sync_counter >= period {
            log.sync_counter = 0;
            sync = Some((log.file.clone(), log.name.clone(), log.pos));
        } else {
            END_POS.update(&log.name, log.pos);
        }
    }
    if let Some(e) = failed {
        write_failed(&mut guard, &e);
    }
    let syncing = sync.map(|sync| (LOCK_SYNC.lock(), sync));
    drop(guard);
    if let Some((_one, (file, name, pos))) = syncing {
        let delay = GLOBAL.binlog_group_commit_sync_delay.get();
        if delay > 0 {
            std::thread::sleep(Duration::from_micros(delay as u64));
        }
        match file.sync_data() {
            Ok(()) => END_POS.update(&name, pos),
            Err(e) => write_failed(&mut LOCK_LOG.lock(), &e),
        }
    }
    for entry in group {
        entry.state.lock().done = true;
        entry.cond.notify_one();
    }
}

/// What the session gives for its transaction
pub struct ToCommit {
    /// Of the statement and of the transaction; what is not finalized in them is not written.
    pub caches: [CacheData; 2],
    pub last_committed: i64,
}

/// `ordered_commit`: writes the transaction, then commits it in the engines when its turn comes. The caches come back empty. The GTID is the session's until
/// the caller tells that the transaction has ended.
pub fn ordered_commit(
    thd: &mut Thd,
    to_commit: ToCommit,
    commit: impl FnOnce(&mut Thd) -> Result<(), Reported>,
) -> ([CacheData; 2], Result<(), Reported>) {
    let entry = Arc::new(Entry {
        state: Mutex::new(EntryState {
            done: false,
            server_id: thd.server_id,
            caches: to_commit.caches,
            thread_id: thd.shared.thread_id,
            gtid_next: thd.gtid_next.clone(),
            owned_gtid: std::mem::take(&mut thd.owned_gtid),
            when: (thd.start_time / 1_000_000) as u32,
            last_committed: to_commit.last_committed,
            original_commit_timestamp: take_original_commit_timestamp(thd),
            error: None,
            turn: None,
        }),
        cond: Condvar::new(),
    });
    let leads = {
        let mut queue = FLUSH_QUEUE.lock();
        queue.push(entry.clone());
        queue.len() == 1
    };
    if leads {
        lead(LOCK_LOG.lock());
    }
    let mut state = entry.state.lock();
    entry.cond.wait_while(&mut state, |s| !s.done);
    let mut caches = std::mem::take(&mut state.caches);
    thd.owned_gtid = std::mem::take(&mut state.owned_gtid);
    let (error, turn) = (state.error, state.turn);
    drop(state);
    let prepared = caches.iter().any(|c| c.with_xid && c.finalized);
    caches.iter_mut().for_each(CacheData::reset);
    if let Some(turn) = turn {
        let mut turns = TURNS.lock();
        TURN_COND.wait_while(&mut turns, |t| t.now != turn);
    }
    let result = match error {
        Some(code) => Err(thd.my_error(code, &[])),
        None => commit(thd),
    };
    let mut turns = TURNS.lock();
    turns.now += u64::from(turn.is_some());
    turns.prepared -= u64::from(prepared && error.is_none());
    TURN_COND.notify_all();
    drop(turns);
    let log = LOCK_LOG.lock();
    let large = log.as_ref().is_some_and(|l| l.pos >= GLOBAL.max_binlog_size.get());
    if let Some(log) = log.as_ref() {
        MAX_COMMITTED.fetch_max(log.clock as u64, AcqRel);
    }
    drop(log);
    if large {
        rotate_and_purge(false);
    }
    (caches, result)
}

/// `original_commit_timestamp`, which the log of another server gives for one transaction
fn take_original_commit_timestamp(thd: &mut Thd) -> Option<u64> {
    const UNDEFINED_COMMIT_TIMESTAMP: u64 = 1 << 55;
    let time = std::mem::replace(&mut thd.variables.original_commit_timestamp, UNDEFINED_COMMIT_TIMESTAMP);
    (time != UNDEFINED_COMMIT_TIMESTAMP).then_some(time)
}
