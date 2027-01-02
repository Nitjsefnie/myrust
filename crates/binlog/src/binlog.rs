// Copyright (c) 2009, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/binlog.cc (MYSQL_BIN_LOG), sql/rpl_commit_stage_manager.cc, sql/rpl_trx_tracking.cc.

//! The log: its files, and the order in which transactions come into it.
//!
//! Sessions that commit at the same time are written by the first of them, and synced together. MySQL's first session also commits for the others in the
//! engines; here each does so itself, one after the other in the order of the log, since a session belongs to its thread.

use crate::binlog_cache::CacheData;
use crate::binlog_index::{BinlogIndex, create};
use crate::binlog_reader::BinlogFileReader;
use crate::rpl_gtid_state::{gtid_state, save_gtids_of_last_binlog_into_table, update_on_end};
use crate::write_set::{Dependencies, DependencyTracker, WriteSet};
use binlog_event::control_events::*;
use binlog_event::gtid::{GtidSet, GtidSpecification, OwnedGtid};
use binlog_event::log_event::Body;
use binlog_event::*;
use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, Logged, WARNING_LEVEL, log_err};
use errors::*;
use parking_lot::{Condvar, Mutex, MutexGuard};
use session::{GLOBAL, KilledState, Reported, Severity, SqlCondition, Thd, my_micro_time};
use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};

/// `MAX_LOG_UNIQUE_FN_EXT`
const MAX_LOG_UNIQUE_FN_EXT: u64 = 0x7FFF_FFFF;
/// `MAX_ALLOWED_FN_EXT_RESET_BIN_LOGS`: from here on the numbers run low.
const MAX_ALLOWED_FN_EXT_RESET_BIN_LOGS: u64 = 2_000_000_000;

/// The file that is written to: what `LOCK_log` guards
pub(crate) struct LogFile {
    pub(crate) file: Arc<File>,
    /// As the index has it
    pub(crate) name: String,
    pub(crate) pos: u64,
    pub(crate) alg: ChecksumAlg,
    /// What is not in the file yet
    buf: Vec<u8>,
    /// `Logical_clock`: the last number of a transaction
    clock: i64,
    tracker: DependencyTracker,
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

/// Whose turn it is to commit in the engines, and how many transactions of the log have not. MySQL counts only the prepared
/// ones (`m_atomic_prep_xids`); the next log has to know the GTIDs of the others, too.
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
pub static FLUSH_ENGINES: OnceLock<fn(bool)> = OnceLock::new();

fn flush_engines(binlog_group_flush: bool) {
    if let Some(flush) = FLUSH_ENGINES.get() {
        flush(binlog_group_flush);
    }
}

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
    if highest >= MAX_LOG_UNIQUE_FN_EXT {
        log_err!(ERROR_LEVEL, ER_BINLOG_FILE_EXTENSION_NUMBER_EXHAUSTED, highest);
        log_err!(ERROR_LEVEL, ER_FAILED_TO_GENERATE_UNIQUE_LOGFILE, base);
        return Err(io::ErrorKind::QuotaExceeded.into());
    }
    let number = wanted.unwrap_or(highest + 1);
    if number > MAX_ALLOWED_FN_EXT_RESET_BIN_LOGS {
        let rest = MAX_LOG_UNIQUE_FN_EXT - number;
        log_err!(WARNING_LEVEL, ER_BINLOG_FILE_EXTENSION_NUMBER_RUNNING_LOW, number, rest);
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

    /// The numbers go on where the log before this one has ended.
    fn continues(mut self, clock: i64) -> LogFile {
        self.clock = clock;
        self.tracker.rotate(clock);
        self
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
            tracker: DependencyTracker::default(),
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

/// What is wrong with the log, as the client hears it: the number and the text
pub type Fault = (u32, Vec<u8>);

fn condition((code, text): Fault) -> SqlCondition {
    SqlCondition::new(code, Severity::Error, text)
}

static ABORTING: AtomicBool = AtomicBool::new(false);

/// The log cannot go on, and the server ends as soon as the client has its answer.
pub fn is_aborting() -> bool {
    ABORTING.load(Acquire)
}

/// `binlog_error_action`
fn aborts_server() -> bool {
    GLOBAL.binlog_error_action.get() == 1
}

/// `exec_binlog_error_action_abort`. Who has the client sends the answer and ends the server; a thread without one is not waited for.
fn exec_binlog_error_action_abort(text: &str) -> Fault {
    log_err!(ERROR_LEVEL, ER_BINLOG_LOGGING_NOT_POSSIBLE, text);
    error_log::flush_error_log_messages();
    if !ABORTING.swap(true, AcqRel) {
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(2));
            std::process::abort();
        });
    }
    let code = ER_BINLOG_LOGGING_IMPOSSIBLE;
    (code, format(text_in(code, "eng"), &[text.into()]))
}

/// The log is closed, and the server goes on without one.
fn turn_off(log: &mut Option<LogFile>) {
    IS_OPEN.store(false, Release);
    *log = None;
}

/// `handle_binlog_flush_or_sync_error`; `message` of what is no fault of the file
fn flush_or_sync_failed(log: &mut Option<LogFile>, stage: &str, message: Option<u32>) -> Option<Fault> {
    let action = ["IGNORE_ERROR", "ABORT_SERVER"][usize::from(aborts_server())];
    let text = message.map_or_else(
        || format!("An error occurred during {stage} stage of the commit. 'binlog_error_action' is set to '{action}'."),
        |code| text_in(code, "eng").to_owned(),
    );
    if aborts_server() {
        return Some(exec_binlog_error_action_abort(&format!(
            "{text} Server is being stopped."
        )));
    }
    if let Some(mut open) = log.take() {
        log_err!(ERROR_LEVEL, ER_TURNING_LOGGING_OFF_FOR_THE_DURATION, &text);
        open.write_body(LogEventType::STOP_EVENT, 0, &Body::Stop);
        let _ = open.close();
    }
    turn_off(log);
    message.map(|code| (code, text.into_bytes()))
}

/// Why the log could not go on in a new file
struct NotRotated {
    raised: Vec<SqlCondition>,
    /// The log stays in use.
    goes_on: bool,
    /// As the error log has it
    why: String,
    name: String,
    errno: i32,
}

impl NotRotated {
    fn no_name(base: &str) -> NotRotated {
        let message = format(text_in(ER_NO_UNIQUE_LOGFILE, "eng"), &[base.into()]);
        NotRotated {
            why: String::from_utf8_lossy(&message).trim_end().to_owned(),
            raised: vec![condition((ER_NO_UNIQUE_LOGFILE, message))],
            goes_on: false,
            name: base.to_owned(),
            errno: 0,
        }
    }

    /// `code` is `ER_ERROR_ON_WRITE` or `ER_CANT_OPEN_FILE`.
    fn of_file(code: u32, name: &str, e: &io::Error) -> NotRotated {
        let (errno, text) = (e.raw_os_error().unwrap_or(0), error_log::my_strerror(e));
        let message = format(text_in(code, "eng"), &[name.into(), errno.into(), (&text).into()]);
        NotRotated {
            why: String::from_utf8_lossy(&message).into_owned(),
            raised: vec![condition((code, message))],
            goes_on: false,
            name: name.to_owned(),
            errno,
        }
    }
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
    let name = next_name(&names.base, None).map_err(|_| {
        log_err!(ERROR_LEVEL, ER_BINLOG_CANT_GENERATE_NEW_FILE_NAME);
        Logged
    })?;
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
        let is_gtid = matches!(event.body, Body::Gtid(_));
        let events = if let Body::TransactionPayload(payload) = &event.body {
            crate::payload::events_of(payload, event.header.log_pos)
        } else {
            Ok(vec![event])
        };
        let Ok(events) = events else { break };
        for event in events {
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
        }
        if !in_transaction && !is_gtid {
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
fn new_file(log: &mut Option<LogFile>) -> Result<(), NotRotated> {
    let Some(mut old) = log.take() else {
        return Ok(());
    };
    // The next crash has to look into the last log only.
    let mut turns = TURNS.lock();
    TURN_COND.wait_while(&mut turns, |t| t.prepared > 0);
    drop(turns);
    flush_engines(false);
    if let Err(raised) = save_gtids_of_last_binlog_into_table() {
        let goes_on = old.pos < GLOBAL.max_binlog_size.get();
        let (level, text) = match goes_on {
            true => (
                ERROR_LEVEL,
                "Current binlog file was flushed to disk and will be kept in use.",
            ),
            false => (WARNING_LEVEL, "Binary logging going to be disabled."),
        };
        if goes_on || !aborts_server() {
            log_err!(level, ER_BINLOG_UNABLE_TO_ROTATE_GTID_TABLE_READONLY, text);
        }
        *log = Some(old);
        return Err(NotRotated {
            raised,
            goes_on,
            why: "Gtid table is not ready to be used. Table 'mysql.gtid_executed' cannot be opened.".into(),
            name: "new file".into(),
            errno: 0,
        });
    }
    let base = &names().base;
    let name = next_name(base, None).map_err(|_| NotRotated::no_name(base))?;
    let ident = name.rsplit('/').next().unwrap_or(&name).as_bytes().to_vec();
    let rotate = RotateEvent {
        pos: BIN_LOG_HEADER_SIZE,
        new_log_ident: ident,
    };
    old.write_body(LogEventType::ROTATE_EVENT, 0, &Body::Rotate(rotate));
    let (old_name, old_pos) = (old.name.clone(), old.pos);
    old.flush()
        .map_err(|e| NotRotated::of_file(ER_ERROR_ON_WRITE, &old_name, &e))?;
    END_POS.update(&old_name, old_pos);
    let clock = old.clock;
    let closed = old.close();
    closed.map_err(|e| NotRotated::of_file(ER_ERROR_ON_WRITE, &old_name, &e))?;
    let mut index = index();
    // Somebody may have changed the file with the names.
    *index =
        BinlogIndex::open(&names().index).map_err(|e| NotRotated::of_file(ER_CANT_OPEN_FILE, &names().index, &e))?;
    let previous = {
        let state = gtid_state();
        let mut logged = state.executed_gtids.clone();
        logged.remove_gtid_set(&state.gtids_only_in_table);
        logged
    };
    let opened = index.register(std::slice::from_ref(&name)).and_then(|()| {
        let new = LogFile::open(name.clone(), 0, Some(&previous))?;
        index.add(&new.name)?;
        Ok(new.continues(clock))
    });
    let new = opened.map_err(|e| NotRotated::of_file(ER_CANT_OPEN_FILE, &name, &e))?;
    index.forget_register();
    drop(index);
    END_POS.update(&new.name, new.pos);
    *log = Some(new);
    Ok(())
}

/// `rotate_and_purge`: FLUSH BINARY LOGS, or a log that has become too long
pub fn rotate_and_purge(force_rotate: bool) -> Result<(), Vec<SqlCondition>> {
    let mut log = LOCK_LOG.lock();
    let large = log.as_ref().is_some_and(|l| l.pos >= GLOBAL.max_binlog_size.get());
    if !force_rotate && !large {
        return Ok(());
    }
    if let Err(e) = new_file(&mut log) {
        if e.goes_on {
            return Err(e.raised);
        }
        if aborts_server() {
            let text = format!("{}, while rotating the binlog. Aborting the server", e.why);
            return Err(vec![condition(exec_binlog_error_action_abort(&text))]);
        }
        log_err!(ERROR_LEVEL, ER_BINLOG_CANT_OPEN_FOR_LOGGING, &e.name, e.errno);
        turn_off(&mut log);
        return Err(e.raised);
    }
    drop(log);
    auto_purge();
    Ok(())
}

/// `auto_purge`
fn auto_purge() {
    let seconds = GLOBAL.binlog_expire_logs_seconds.get();
    if !is_open() || !GLOBAL.binlog_expire_logs_auto_purge.get() || seconds == 0 {
        return;
    }
    let before = (my_micro_time() / 1_000_000).saturating_sub(seconds);
    let _ = purge_logs_before_date(before, None);
}

/// What PURGE tells of a file
pub enum PurgeNote {
    /// It was not there.
    Gone(String),
    /// Nothing is known of it, or it could not be removed.
    Failed(&'static str, String),
    /// It is written to, and stays.
    Active(String),
    /// So many threads read it. It stays, and so do those behind it: how many are gone, and how many were to go.
    InUse(String, usize, usize, usize),
}

/// The notes for the client, if one has asked for it
pub type PurgeNotes<'a> = Option<&'a mut Vec<PurgeNote>>;

fn note(notes: &mut PurgeNotes, what: PurgeNote) {
    if let Some(notes) = notes {
        notes.push(what);
    }
}

/// `log_info_lst`: which log a thread reads
static READERS: Mutex<Vec<(u32, String)>> = Mutex::new(Vec::new());

/// `register_log_info`: until it is dropped no PURGE takes the log away.
pub struct LogInUse(u32);

pub fn register_log_info(thread_id: u32, name: &str) -> LogInUse {
    READERS.lock().push((thread_id, name.to_owned()));
    LogInUse(thread_id)
}

impl LogInUse {
    /// The thread goes on with another log.
    pub fn moves_to(&self, name: &str) {
        let mut readers = READERS.lock();
        if let Some(own) = readers.iter_mut().find(|r| r.0 == self.0) {
            name.clone_into(&mut own.1);
        }
    }
}

impl Drop for LogInUse {
    fn drop(&mut self) {
        let mut readers = READERS.lock();
        if let Some(own) = readers.iter().position(|r| r.0 == self.0) {
            readers.swap_remove(own);
        }
    }
}

/// `log_in_use`
fn readers_of(name: &str) -> usize {
    READERS.lock().iter().filter(|r| r.1 == name).count()
}

/// `purge_logs`: the first `n` logs go, and with them what they had of GTIDs.
fn purge_first(index: &mut BinlogIndex, n: usize, notes: &mut PurgeNotes) -> io::Result<()> {
    if n == 0 {
        return Ok(());
    }
    let mut failed = None;
    index.purge(n, |name, e| {
        if e.kind() == io::ErrorKind::NotFound {
            note(notes, PurgeNote::Gone(name.to_owned()));
            return log_err!(INFORMATION_LEVEL, ER_BINLOG_CANT_DELETE_FILE, name);
        }
        note(notes, PurgeNote::Failed("deleting", name.to_owned()));
        failed = Some(io::Error::from(e.kind()));
    })?;
    if let Some(e) = failed {
        log_err!(ERROR_LEVEL, ER_BINLOG_PURGE_LOGS_FAILED_TO_PURGE_LOG);
        return Err(e);
    }
    if let Ok((_, lost)) = init_gtid_sets(&index.logs()[..index.logs().len().min(1)]) {
        let mut state = gtid_state();
        let only_in_table = state.gtids_only_in_table.clone();
        state.lost_gtids = lost;
        state.lost_gtids.add_gtid_set(&only_in_table);
    }
    Ok(())
}

/// `purge_logs(to_log)`. `false`: the index has no such log.
pub fn purge_logs_to(to_log: &str, notes: PurgeNotes) -> io::Result<bool> {
    let mut notes = notes;
    let mut index = index();
    let Some(wanted) = index.position(to_log) else {
        let name = log_name_of(to_log);
        log_err!(ERROR_LEVEL, ER_BINLOG_PURGE_LOGS_CALLED_WITH_FILE_NOT_IN_INDEX, &name);
        return Ok(false);
    };
    let active = END_POS.get().0;
    let mut n = 0;
    while n < wanted {
        let name = &index.logs()[n];
        if *name == active {
            note(&mut notes, PurgeNote::Active(name.clone()));
            break;
        }
        let readers = readers_of(name);
        if readers > 0 {
            note(&mut notes, PurgeNote::InUse(name.clone(), readers, n, wanted));
            break;
        }
        n += 1;
    }
    purge_first(&mut index, n, &mut notes).map(|()| true)
}

/// `purge_logs_before_date`, in seconds since 1970; the log in use stays.
pub fn purge_logs_before_date(before: u64, notes: PurgeNotes) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let mut notes = notes;
    let mut index = index();
    let active = END_POS.get().0;
    let (mut n, mut purged) = (0, 0);
    for (i, name) in index.logs().iter().enumerate() {
        if *name == active {
            note(&mut notes, PurgeNote::Active(name.clone()));
            break;
        }
        match std::fs::metadata(name) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                note(
                    &mut notes,
                    PurgeNote::Failed("getting info on being purged", name.clone()),
                );
                return Err(e);
            }
            Ok(m) if m.mtime() as u64 >= before => break,
            Ok(_) => {}
        }
        let readers = readers_of(name);
        if readers > 0 {
            let rest = index.logs()[i..].iter().take_while(|name| **name != active);
            let old = |name: &&String| std::fs::metadata(name).is_ok_and(|m| (m.mtime() as u64) < before);
            let wanted = purged + 1 + rest.take_while(old).count();
            note(&mut notes, PurgeNote::InUse(name.clone(), readers, purged, wanted));
            break;
        }
        (n, purged) = (i + 1, purged + 1);
    }
    purge_first(&mut index, n, &mut notes)
}

/// `make_log_name`: a log by the last part of its name, as the index has it
pub fn log_name_of(ident: &str) -> String {
    let base = &names().base;
    let dir = base.rfind('/').map_or("", |i| &base[..=i]);
    format!("{dir}{}", ident.rsplit('/').next().unwrap_or(ident))
}

/// `reset_logs`: all logs and the history of GTIDs go; the next log has that number.
pub fn reset_logs(number: Option<u64>, notes: &mut Vec<PurgeNote>) -> Result<(), Vec<SqlCondition>> {
    let fatal = || {
        let text = text_in(ER_BINLOG_PURGE_FATAL_ERR, "eng");
        vec![condition((ER_BINLOG_PURGE_FATAL_ERR, text.into()))]
    };
    let mut log = LOCK_LOG.lock();
    let mut turns = TURNS.lock();
    TURN_COND.wait_while(&mut turns, |t| t.prepared > 0);
    drop(turns);
    let clock = log.as_ref().map_or(0, |old| old.clock);
    let mut index = index();
    let mut failed = false;
    index.delete(|name, e| {
        let is_gone = e.kind() == io::ErrorKind::NotFound;
        let level = if is_gone { INFORMATION_LEVEL } else { ERROR_LEVEL };
        log_err!(level, ER_BINLOG_CANT_DELETE_FILE, name);
        notes.push(match is_gone {
            true => PurgeNote::Gone(name.to_owned()),
            false => PurgeNote::Failed("deleting", name.to_owned()),
        });
        failed |= !is_gone;
        is_gone
    });
    if failed {
        turn_off(&mut log);
        return Err(fatal());
    }
    // The log begins anew all the same.
    let cleared = crate::rpl_gtid_state::clear();
    let opened = BinlogIndex::open(&names().index).and_then(|new| {
        *index = new;
        let name = next_name(&names().base, Some(number.unwrap_or(1)))?;
        let new = LogFile::open(name, now(), Some(&GtidSet::default()))?.continues(clock);
        index.add(&new.name)?;
        Ok(new)
    });
    match opened {
        Ok(new) => {
            END_POS.update(&new.name, new.pos);
            *log = Some(new);
            cleared
        }
        Err(e) => {
            log_err!(
                ERROR_LEVEL,
                ER_BINLOG_CANT_USE_FOR_LOGGING,
                &names().base,
                e.raw_os_error().unwrap_or(0)
            );
            turn_off(&mut log);
            Err(fatal())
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

/// `next_file_id`: the number of a file that LOAD DATA brings into the log
pub fn next_file_id() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(1);
    NEXT.fetch_add(1, Relaxed)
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
    dependencies: Dependencies,
    sequence_number: i64,
    original_commit_timestamp: Option<u64>,
    original_server_version: Option<u32>,
    /// What the client gets to hear; whether the engines commit all the same
    error: Option<(Fault, bool)>,
    turn: Option<u64>,
    /// It counts in `Turns::prepared`.
    prepared: bool,
}

static FLUSH_QUEUE: Mutex<Vec<Arc<Entry>>> = Mutex::new(Vec::new());

/// The number that the transactions of a session that prepares now depend on: `get_max_committed_timestamp`
pub fn max_committed_timestamp() -> i64 {
    MAX_COMMITTED.load(Acquire) as i64
}

/// Why a transaction does not come into the log
enum NotWritten {
    NoGtid,
    File,
}

impl From<io::Error> for NotWritten {
    fn from(_: io::Error) -> NotWritten {
        NotWritten::File
    }
}

/// `write_transaction`, `assign_automatic_gtids_to_flush_group`, of one session
fn write_entry(log: &mut LogFile, state: &mut EntryState) -> Result<(), NotWritten> {
    if state.owned_gtid == OwnedGtid::None {
        match gtid_state().assign_gtid(state.thread_id, &state.gtid_next) {
            Some(gtid) => state.owned_gtid = gtid,
            None => return Err(NotWritten::NoGtid),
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
        state.sequence_number = log.clock;
        let (last_committed, sequence_number) = log.tracker.get_dependency(&state.dependencies, log.clock);
        let immediate = my_micro_time();
        let mut gtid = GtidEvent {
            gtid: match &state.owned_gtid {
                OwnedGtid::Gtid(gtid) => Some(gtid.clone()),
                _ => None,
            },
            may_have_sbr_stmts: cache.with_sbr || !cache.with_rbr,
            last_committed,
            sequence_number,
            original_commit_timestamp: state.original_commit_timestamp.unwrap_or(immediate),
            immediate_commit_timestamp: immediate,
            transaction_length: 0,
            original_server_version: state.original_server_version.unwrap_or(version),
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
    flush_engines(true);
    let order = GLOBAL.binlog_order_commits.get();
    let mut failed = None;
    for (i, entry) in group.iter().enumerate() {
        let mut state = entry.state.lock();
        let Some(log) = guard.as_mut() else { break };
        if let Err(e) = write_entry(log, &mut state) {
            failed = Some((i, e));
            break;
        }
        let mut turns = TURNS.lock();
        state.prepared = true;
        turns.prepared += u64::from(state.prepared);
        if order {
            state.turn = Some(turns.given);
            turns.given += 1;
        }
    }
    let mut sync = None;
    if let Some(log) = guard.as_mut() {
        let period = GLOBAL.sync_binlog.get();
        log.sync_counter += 1;
        if log.flush().is_err() {
            failed = failed.or(Some((0, NotWritten::File)));
        } else if period > 0 && log.sync_counter >= period {
            log.sync_counter = 0;
            sync = Some((log.file.clone(), log.name.clone(), log.pos));
        } else {
            END_POS.update(&log.name, log.pos);
        }
    }
    if let Some((i, why)) = failed {
        let message = match why {
            NotWritten::NoGtid => Some(ER_GNO_EXHAUSTED),
            NotWritten::File => None,
        };
        let fault = flush_or_sync_failed(&mut guard, "flush", message);
        group[i].state.lock().error = fault.map(|fault| (fault, !is_aborting()));
        sync = None;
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
            Err(_) => {
                let fault = flush_or_sync_failed(&mut LOCK_LOG.lock(), "sync", None);
                group[0].state.lock().error = fault.map(|fault| (fault, false));
            }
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
    pub dependencies: Dependencies,
}

/// `ordered_commit`: writes the transaction, then commits it in the engines when its turn comes. The caches come back empty, and the
/// GTID is one of those executed.
pub fn ordered_commit(
    thd: &mut Thd,
    to_commit: ToCommit,
    commit: impl FnOnce(&mut Thd) -> Result<(), Reported>,
) -> ([CacheData; 2], WriteSet, Result<(), Reported>) {
    let (original_commit_timestamp, original_server_version) = take_original(thd);
    let entry = Arc::new(Entry {
        state: Mutex::new(EntryState {
            done: false,
            server_id: thd.server_id,
            caches: to_commit.caches,
            thread_id: thd.shared.thread_id,
            gtid_next: thd.gtid_next.clone(),
            owned_gtid: std::mem::take(&mut thd.owned_gtid),
            when: (thd.start_time / 1_000_000) as u32,
            dependencies: to_commit.dependencies,
            sequence_number: 0,
            original_commit_timestamp,
            original_server_version,
            error: None,
            turn: None,
            prepared: false,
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
    let (error, turn, prepared) = (state.error.take(), state.turn, state.prepared);
    let sequence_number = state.sequence_number;
    let mut write_set = std::mem::take(&mut state.dependencies.write_set);
    write_set.clear();
    drop(state);
    caches.iter_mut().for_each(CacheData::reset);
    if let Some(turn) = turn {
        let mut turns = TURNS.lock();
        TURN_COND.wait_while(&mut turns, |t| t.now != turn);
    }
    let result = match error {
        Some(((code, text), commits)) => {
            let done = if commits { commit(thd) } else { Ok(()) };
            done.and_then(|()| Err(thd.my_message(code, text)))
        }
        // Nobody commits any more.
        None if is_aborting() => loop {
            std::thread::park();
        },
        None => commit(thd),
    };
    // A log that is made from then on names the GTID among those before it.
    update_on_end(thd, result.is_ok());
    let mut turns = TURNS.lock();
    turns.now += u64::from(turn.is_some());
    turns.prepared -= u64::from(prepared);
    TURN_COND.notify_all();
    drop(turns);
    let log = LOCK_LOG.lock();
    let large = log.as_ref().is_some_and(|l| l.pos >= GLOBAL.max_binlog_size.get());
    drop(log);
    MAX_COMMITTED.fetch_max(sequence_number as u64, AcqRel);
    // The transaction is committed: what is wrong with the next file is in the error log.
    let _rotated = if large { rotate_and_purge(false) } else { Ok(()) };
    (caches, write_set, result)
}

/// `original_commit_timestamp` and `original_server_version`, which the log of another server gives for one transaction. They are 0 when a
/// transaction of another server comes without them, and `None` for one of this server.
fn take_original(thd: &mut Thd) -> (Option<u64>, Option<u32>) {
    let unknown = thd.is_slave_thread() || thd.is_binlog_applier();
    let variables = &mut thd.variables;
    variables.immediate_server_version = UNDEFINED_SERVER_VERSION;
    let time = std::mem::replace(&mut variables.original_commit_timestamp, UNDEFINED_COMMIT_TIMESTAMP);
    let version = std::mem::replace(&mut variables.original_server_version, UNDEFINED_SERVER_VERSION);
    let time = (time != UNDEFINED_COMMIT_TIMESTAMP).then_some(time);
    let version = (version != UNDEFINED_SERVER_VERSION).then_some(version);
    (time.or(unknown.then_some(0)), version.or(unknown.then_some(0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_knows_the_transactions_inside_a_payload() {
        let dir = std::env::temp_dir().join(format!("myrust-binlog-recover-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = |name: &str| dir.join(name).to_str().unwrap().to_owned();
        let names = Names {
            base: path("log"),
            index: path("log.index"),
        };
        let name = path("log.000001");
        std::fs::write(&names.index, format!("{name}\n")).unwrap();
        let mut log = LogFile::open(name.clone(), 0, None).unwrap();
        log.write_body(LogEventType::XID_EVENT, 0, &Body::Xid(5));
        let mut events = Vec::new();
        let header = Header::new(LogEventType::XID_EVENT, 1, 1, 0);
        write_event(&mut events, &header, |out| Body::Xid(6).write(out));
        let payload = Body::TransactionPayload(crate::payload::compress(&events));
        log.write_body(LogEventType::TRANSACTION_PAYLOAD_EVENT, 0, &payload);
        log.flush().unwrap();
        let whole = log.pos;
        // The crash came in the middle of the next one.
        log.write_body(LogEventType::TRANSACTION_PAYLOAD_EVENT, 0, &payload);
        log.flush().unwrap();
        File::options()
            .write(true)
            .open(&name)
            .unwrap()
            .set_len(log.pos - 3)
            .unwrap();
        drop(log);
        assert_eq!(recover(&names), HashSet::from([5, 6]));
        assert_eq!(std::fs::metadata(&name).unwrap().len(), whole);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
