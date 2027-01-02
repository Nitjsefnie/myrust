// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_msr.cc, sql/rpl_info.h, sql/rpl_reporting.cc.

//! The channels of this server, and what the threads of each tell of themselves.

use crate::rpl_filter::RplFilter;
use crate::rpl_mi::MasterInfo;
use crate::rpl_rli::RelayLogInfo;
use binlog::relay_log::RelayLog;
use binlog_event::control_events::GtidEvent;
use binlog_event::gtid::Gtid;
use error_log::{ERROR_LEVEL, LogLevel, Logged, WARNING_LEVEL, log_err};
use errors::ER_RPL_CANT_HAVE_SAME_BASENAME;
use parking_lot::{Condvar, Mutex, MutexGuard, RwLock};
use session::mysqld_options::OPT;
use session::{GLOBAL, KilledState, ThdShared, my_micro_time};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

/// `MAX_CHANNELS`
const MAX_CHANNELS: usize = 256;

/// `Slave_reporting_capability::Error`
#[derive(Clone, Debug, Default)]
pub struct LastError {
    pub number: u32,
    pub message: Vec<u8>,
    /// Microseconds since 1970
    pub time: u64,
}

impl LastError {
    /// One of now; `MAX_SLAVE_ERRMSG` cuts its text.
    pub fn new(number: u32, message: &[u8]) -> LastError {
        LastError {
            number,
            message: message[..message.len().min(1023)].to_vec(),
            time: my_micro_time(),
        }
    }
}

/// `slave_running`: 0, `MYSQL_SLAVE_RUN_NOT_CONNECT`, `MYSQL_SLAVE_RUN_CONNECT`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Running {
    #[default]
    No,
    Connecting,
    Yes,
}

#[derive(Default)]
pub struct Run {
    pub running: Running,
    /// `slave_run_id`: how often it has started
    pub id: u64,
    pub thd: Option<Arc<ThdShared>>,
}

/// One of the two threads of a channel: `run_lock`, `start_cond`, `stop_cond`, `err_lock`
#[derive(Default)]
pub struct Runner {
    run: Mutex<Run>,
    changed: Condvar,
    /// `abort_slave`
    pub abort: AtomicBool,
    pub error: Mutex<LastError>,
}

impl Runner {
    pub fn lock(&self) -> MutexGuard<'_, Run> {
        self.run.lock()
    }

    pub fn running(&self) -> Running {
        self.run.lock().running
    }

    pub fn set_running(&self, running: Running) {
        self.run.lock().running = running;
    }

    /// The thread is there.
    pub fn started(&self, thd: Arc<ThdShared>, running: Running) {
        let mut run = self.run.lock();
        *self.error.lock() = LastError::default();
        self.abort.store(false, Relaxed);
        run.id += 1;
        run.running = running;
        run.thd = Some(thd);
        self.changed.notify_all();
    }

    pub fn ended(&self) {
        let mut run = self.run.lock();
        run.running = Running::No;
        run.thd = None;
        self.changed.notify_all();
    }

    /// Until the thread that was started as the one after `id` is there; `false` when it does not come.
    pub fn wait_started(&self, id: u64) -> bool {
        let mut run = self.run.lock();
        let until = Instant::now() + Duration::from_secs(60);
        while run.id == id {
            if self.changed.wait_until(&mut run, until).timed_out() {
                return false;
            }
        }
        true
    }

    /// `terminate_slave_thread`: asks the thread to end and waits for it. `false`: it has not within the time.
    pub fn stop(&self, timeout: Duration) -> bool {
        let until = Instant::now() + timeout;
        let mut run = self.run.lock();
        self.abort.store(true, Relaxed);
        while run.running != Running::No {
            if let Some(thd) = run.thd.clone() {
                MutexGuard::unlocked(&mut run, || wake(&thd));
            }
            if run.running == Running::No {
                break;
            }
            self.changed.wait_for(&mut run, Duration::from_millis(100));
            if Instant::now() > until {
                return false;
            }
        }
        true
    }

    /// `sql_slave_killed`, `io_slave_killed`
    pub fn is_killed(&self, thd: &ThdShared) -> bool {
        self.abort.load(Relaxed) || thd.killed() != KilledState::NotKilled
    }
}

/// `awake(THD::NOT_KILLED)`: the session looks up from what it waits for, and its connection ends.
fn wake(thd: &ThdShared) {
    let mut data = thd.data();
    let (vio, cond) = (data.active_vio.take(), data.current_cond.clone());
    drop(data);
    if let Some(shutdown) = vio {
        shutdown();
    }
    if let Some(wake) = cond {
        wake();
    }
}

/// `Trx_monitoring_info`; times are microseconds since 1970
#[derive(Clone, Debug, Default)]
pub struct Trx {
    /// Or `ANONYMOUS`
    pub gtid: String,
    pub original_commit: u64,
    pub immediate_commit: u64,
    pub start: u64,
    pub end: u64,
    skipped: bool,
    /// `last_transient_error`, and how often it was tried again
    pub transient: LastError,
    pub retries: u64,
}

/// `Gtid_monitoring_info`: the transaction that a thread has in hand, and the one before
#[derive(Clone, Debug, Default)]
pub struct Monitoring {
    pub processing: Option<Trx>,
    pub last: Option<Trx>,
}

impl Monitoring {
    pub fn start(&mut self, event: &GtidEvent, skipped: bool) {
        let gtid = event.gtid.as_ref().map_or("ANONYMOUS".into(), Gtid::to_string);
        if let Some(again) = self.processing.as_mut().filter(|t| t.retries > 0 && t.gtid == gtid) {
            again.skipped = skipped;
            return;
        }
        self.processing = Some(Trx {
            gtid,
            original_commit: event.original_commit_timestamp,
            immediate_commit: event.immediate_commit_timestamp,
            start: my_micro_time(),
            skipped,
            ..Trx::default()
        });
    }

    pub fn finish(&mut self) {
        if let Some(mut done) = self.processing.take().filter(|t| !t.skipped) {
            done.end = my_micro_time();
            self.last = Some(done);
        }
    }

    /// `store_transient_error`
    pub fn tried_in_vain(&mut self, number: u32, message: &[u8], retries: u64) {
        if let Some(trx) = &mut self.processing {
            trx.retries = retries;
            trx.transient = LastError::new(number, message);
        }
    }
}

/// What `performance_schema.replication_applier_status_by_worker` tells
#[derive(Clone, Debug, Default)]
pub struct WorkerStatus {
    pub error: LastError,
    pub trx: Monitoring,
}

/// `Master_info` with its `Relay_log_info`. Where two locks are taken: the relay log's first, then `mi`, then `rli`.
pub struct Channel {
    pub name: String,
    /// `m_channel_lock`: one statement at a time
    pub statement: Mutex<()>,
    pub mi: Mutex<MasterInfo>,
    pub rli: Mutex<RelayLogInfo>,
    /// `data_cond`: something was applied, or the applier has ended.
    pub data_cond: Condvar,
    pub relay_log: RelayLog,
    pub io: Runner,
    pub sql: Runner,
    pub worker: Mutex<WorkerStatus>,
    /// What the receiver has in hand
    pub received: Mutex<Monitoring>,
}

/// The channels by name; the one without a name is always there.
pub static CHANNEL_MAP: LazyLock<RwLock<BTreeMap<String, Arc<Channel>>>> = LazyLock::new(|| {
    let default = Arc::new(Channel::new(""));
    RwLock::new(BTreeMap::from([(String::new(), default)]))
});

/// `rpl_global_filter`
pub static GLOBAL_FILTER: LazyLock<Mutex<RplFilter>> = LazyLock::new(|| Mutex::new(RplFilter::from_options(None)));

fn os_text(text: Option<session::Str>) -> Option<String> {
    text.map(|t| String::from_utf8_lossy(&t).into_owned())
        .filter(|t| !t.is_empty())
}

/// `add_channel_to_relay_log_name`
fn for_channel(name: String, channel: &str) -> String {
    if channel.is_empty() {
        return name;
    }
    format!("{name}-{}", sql::sql_table::tablename_to_filename(channel))
}

/// The names of the relay log and of its index, as `init_common_variables` and `rli_init_info` make them
pub fn relay_log_names(channel: &str) -> (String, String) {
    let strip = |name: String| {
        let dir = name.rfind('/').map_or(0, |i| i + 1);
        match name[dir..].find('.') {
            Some(dot) => name[..dir + dot].to_owned(),
            None => name,
        }
    };
    let here = |name: String| if name.contains('/') { name } else { format!("./{name}") };
    let base = os_text(GLOBAL.relay_log.get()).map_or_else(
        || {
            let host = os_text(GLOBAL.hostname.get()).unwrap_or_default();
            format!("{host}-relay-bin")
        },
        strip,
    );
    let index = os_text(OPT.relay_log_index.get()).map_or(base.clone(), strip);
    (
        here(for_channel(base, channel)),
        here(for_channel(index, channel)) + ".index",
    )
}

/// The part of `init_server_components` about the relay log: the variables that tell its names, which are not to be those of the binary log.
pub fn init_relay_log_names() -> Result<(), Logged> {
    let data = os_text(GLOBAL.datadir.get()).unwrap_or_default();
    let set = |cell: &session::sys_vars::CellStr, name: &str| cell.set(Some(name.as_bytes().into()));
    let absolute = |name: String| match name.strip_prefix("./") {
        Some(name) => format!("{data}{name}"),
        None => name,
    };
    let (base, index) = relay_log_names("");
    let (base, index) = (absolute(base), absolute(index));
    let host = os_text(GLOBAL.hostname.get()).unwrap_or_default();
    if os_text(GLOBAL.relay_log.get()).is_none() {
        set(&GLOBAL.relay_log, base.rsplit('/').next().unwrap_or_default());
    }
    set(&GLOBAL.relay_log_basename, &base);
    set(&GLOBAL.relay_log_index, &index);
    if binlog::opt_bin_log() && os_text(GLOBAL.log_bin_basename.get()).as_deref() == Some(&base) {
        log_err!(
            ERROR_LEVEL,
            ER_RPL_CANT_HAVE_SAME_BASENAME,
            &base,
            "--log-bin",
            "binlog",
            &format!("{host}-bin"),
            "--relay-log",
            &format!("{host}-relay-bin")
        );
        return Err(Logged);
    }
    Ok(())
}

impl Channel {
    pub fn new(name: &str) -> Channel {
        let (base, index) = relay_log_names(name);
        let mut rli = RelayLogInfo::new();
        rli.filter = RplFilter::from_options(Some(name));
        rli.filter.copy_global(&GLOBAL_FILTER.lock());
        Channel {
            name: name.to_owned(),
            statement: Mutex::new(()),
            mi: Mutex::default(),
            rli: Mutex::new(rli),
            data_cond: Condvar::new(),
            relay_log: RelayLog::new(base, index),
            io: Runner::default(),
            sql: Runner::default(),
            worker: Mutex::default(),
            received: Mutex::default(),
        }
    }

    pub fn is_configured(&self) -> bool {
        self.mi.lock().has_source()
    }

    /// `get_for_channel_str`
    pub fn for_channel_str(&self) -> String {
        format!(" for channel '{}'", self.name)
    }

    /// `report(ERROR_LEVEL, …)` of the receiver or the applier
    pub fn report_error(&self, io: bool, number: u32, message: &[u8]) {
        let text = String::from_utf8_lossy(message).into_owned();
        let (runner, name) = if io { (&self.io, "I/O") } else { (&self.sql, "SQL") };
        *runner.error.lock() = LastError::new(number, message);
        self.log(ERROR_LEVEL, name, &text, number);
    }

    fn log(&self, level: LogLevel, name: &str, text: &str, number: u32) {
        let comma = if text.ends_with('.') { "" } else { "," };
        let text = format!(
            "Replica {name}{}: {text}{comma} Error_code: MY-{number:06}",
            self.for_channel_str()
        );
        // The number that these messages have in MySQL's log
        error_log::log_text(level, 10584, "Repl", text.into_bytes());
    }

    /// `va_report` of a worker
    pub fn report_worker_error(&self, number: u32, message: &[u8]) {
        self.log(ERROR_LEVEL, "SQL", &String::from_utf8_lossy(message), number);
    }

    /// `report(WARNING_LEVEL, …)`, which only the error log has
    pub fn report_warning(&self, io: bool, number: u32, message: &str) {
        let name = if io { "I/O" } else { "SQL" };
        self.log(WARNING_LEVEL, name, message, number);
    }

    /// `flush_master_info`
    pub fn flush_mi(&self, mi: &MasterInfo) -> Result<(), session::Reported> {
        sql::rpl_sys_table_access::write_info(crate::rpl_mi::TABLE, &mi.row(&self.name))
    }

    /// `flush_info` of the applier
    pub fn flush_rli(&self, rli: &RelayLogInfo) -> Result<(), session::Reported> {
        sql::rpl_sys_table_access::write_info(crate::rpl_rli::TABLE, &rli.row(&self.name))
    }
}

pub fn get(name: &str) -> Option<Arc<Channel>> {
    // The names of channels are the same in upper and lower case.
    CHANNEL_MAP.read().get(&name.to_lowercase()).cloned()
}

pub fn all() -> Vec<Arc<Channel>> {
    CHANNEL_MAP.read().values().cloned().collect()
}

/// `add_mi`; `None` when there are as many as there may be.
pub fn add(name: &str) -> Option<Arc<Channel>> {
    let mut map = CHANNEL_MAP.write();
    if map.len() >= MAX_CHANNELS {
        return None;
    }
    let channel = Arc::new(Channel::new(name));
    map.insert(name.to_lowercase(), channel.clone());
    Some(channel)
}

/// `delete_mi`, and for the channel without a name one that is as new
pub fn delete(name: &str) {
    let mut map = CHANNEL_MAP.write();
    map.remove(&name.to_lowercase());
    if name.is_empty() {
        map.insert(String::new(), Arc::new(Channel::new("")));
    }
}
