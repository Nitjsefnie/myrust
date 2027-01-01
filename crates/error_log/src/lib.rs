// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/log.cc, sql/server_component/log_builtins.cc, log_builtins_filter.cc, log_sink_trad.cc,
// log_sink_buffer.cc.

//! The error log: `log_err!(ERROR_LEVEL, ER_ABORTING)`, MySQL's `LogErr`, for every crate. A line has the time, the number
//! of the session, the priority, the number of the message and the subsystem:
//!
//! `2026-12-31T17:27:01.519129Z 0 [System] [MY-015017] [Server] MySQL Server Initialization - start.`
//!
//! Until the options are read, nobody knows where the log is and what shall be in it: the lines wait in a buffer
//! (`flush_error_log_messages`). The settings (`log_error_verbosity`, …) are here, and the system variables of that name set them.
//!
//! Of MySQL's log services there are `log_filter_internal` and `log_sink_internal`. Missing: the components
//! `log_sink_json`, `log_sink_syseventlog` and `log_filter_dragnet`, and reading the file of the run before into
//! `performance_schema.error_log`.

mod sys;

pub use errors;
use errors::{Arg, ER_SERVER_RANGE_START, symbol_to_errno};
use std::cell::Cell;
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// `loglevel`
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    System,
    Error,
    Warning,
    Information,
}
pub const SYSTEM_LEVEL: LogLevel = LogLevel::System;
pub const ERROR_LEVEL: LogLevel = LogLevel::Error;
pub const WARNING_LEVEL: LogLevel = LogLevel::Warning;
pub const INFORMATION_LEVEL: LogLevel = LogLevel::Information;

impl LogLevel {
    /// `log_label_from_prio`
    pub fn label(self) -> &'static str {
        match self {
            LogLevel::System => "System",
            LogLevel::Error => "ERROR",
            LogLevel::Warning => "Warning",
            LogLevel::Information => "Note",
        }
    }
}

/// Something failed, and the log says what: MySQL's `true` where there is no session to tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Logged;

/// `LogErr`: a message of the server by its number. A module of another subsystem defines a macro of its own on
/// [`log_message`].
#[macro_export]
macro_rules! log_err {
    ($level:expr, $code:expr $(, $arg:expr)* $(,)?) => {
        $crate::log_message($level, $code, "Server", &[$($crate::errors::Arg::from($arg)),*])
    };
}

/// `log_line`, with the parts that something reads.
#[derive(Clone, Debug)]
pub struct LogLine {
    /// Microseconds since 1970; no two lines have the same.
    pub time: u64,
    pub thread_id: u32,
    pub level: LogLevel,
    pub errcode: u32,
    pub subsystem: &'static str,
    pub message: Vec<u8>,
}

/// `LOG_BUFF_MAX`
const LOG_BUFF_MAX: usize = 8192;
/// The size of the ring buffer behind `performance_schema.error_log`.
const ERROR_LOG_BUFFER_SIZE: usize = 5 * 1024 * 1024;

/// A service of `log_error_services`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Service {
    FilterInternal,
    SinkInternal,
}

struct Log {
    /// Lines that wait: the log is not set up yet.
    buffered: Option<Vec<LogLine>>,
    services: Vec<Service>,
    file: Option<String>,
    ring: VecDeque<LogLine>,
    ring_bytes: usize,
}

static LOG: Mutex<Log> = Mutex::new(Log {
    buffered: Some(Vec::new()),
    services: Vec::new(),
    file: None,
    ring: VecDeque::new(),
    ring_bytes: 0,
});
/// Greater levels are not logged: `log_error_verbosity`, where System counts as less than Error.
static VERBOSITY: AtomicU32 = AtomicU32::new(2);
static SUPPRESSED: RwLock<Vec<u32>> = RwLock::new(Vec::new());
/// `log_timestamps=SYSTEM`
static LOCAL_TIME: AtomicBool = AtomicBool::new(false);
static PREVIOUS_TIME: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static THREAD_ID: Cell<u32> = const { Cell::new(0) };
}

/// The session whose thread this is; 0 is the server's own. Gives the one before.
pub fn set_thread_id(id: u32) -> u32 {
    THREAD_ID.replace(id)
}

/// What `set_thread_id` said last.
pub fn thread_id() -> u32 {
    THREAD_ID.get()
}

fn log() -> MutexGuard<'static, Log> {
    LOG.lock().unwrap_or_else(|e| e.into_inner())
}

/// `make_iso8601_timestamp`, for the logs: in UTC with `Z`, or in local time with its distance to UTC.
pub fn make_iso8601_timestamp(micros: u64) -> String {
    let seconds = (micros / 1_000_000) as i64;
    let (tm, zone) = if LOCAL_TIME.load(Relaxed) {
        let (tm, east) = sys::localtime(seconds);
        let (sign, m) = (if east < 0 { '-' } else { '+' }, east.abs() / 60);
        (tm, format!("{sign}{:02}:{:02}", m / 60, m % 60))
    } else {
        (sys::gmtime(seconds), "Z".into())
    };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}{zone}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        micros % 1_000_000
    )
}

fn my_micro_time() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |d| d.as_micros() as u64)
}

/// A message by its number, of a subsystem: "Server", "InnoDB", "Repl".
pub fn log_message(level: LogLevel, code: u32, subsystem: &'static str, args: &[Arg]) {
    log_text(level, code, subsystem, errors::format(errors::text(code), args));
}

/// `LogPluginErr`
pub fn log_plugin_message(level: LogLevel, code: u32, plugin: &str, args: &[Arg]) {
    let text = errors::format(errors::text(code), args);
    let text = [format!("Plugin {plugin} reported: '").as_bytes(), &text, b"'"].concat();
    log_text(level, code, "Server", text);
}

/// `LogEvent().verbatim()`: a text of its own.
pub fn log_text(level: LogLevel, code: u32, subsystem: &'static str, message: Vec<u8>) {
    // Dropped early, unless the setting may still change.
    let mut log = log();
    if log.buffered.is_none() && is_filtered(&log, level, code) {
        return;
    }
    let now = my_micro_time();
    let before = PREVIOUS_TIME.load(Relaxed);
    let time = if now <= before { before + 1 } else { now };
    PREVIOUS_TIME.store(time, Relaxed);
    let line = LogLine {
        time,
        thread_id: THREAD_ID.get(),
        level,
        errcode: code,
        subsystem,
        message,
    };
    match &mut log.buffered {
        Some(lines) => lines.push(line),
        None => log.submit(line),
    }
}

/// The rules of `log_filter_internal`: SYSTEM and ERROR pass always, the suppression list is about the others.
fn is_filtered(log: &Log, level: LogLevel, code: u32) -> bool {
    level >= LogLevel::Warning
        && log.services.contains(&Service::FilterInternal)
        && (level as u32 > VERBOSITY.load(Relaxed)
            || SUPPRESSED.read().unwrap_or_else(|e| e.into_inner()).contains(&code))
}

impl Log {
    fn submit(&mut self, line: LogLine) {
        if is_filtered(self, line.level, line.errcode) || !self.services.contains(&Service::SinkInternal) {
            return;
        }
        log_write_errstream(&log_sink_trad(&line));
        self.ring_bytes += line.message.len() + size_of::<LogLine>();
        self.ring.push_back(line);
        while self.ring_bytes > ERROR_LOG_BUFFER_SIZE {
            let Some(old) = self.ring.pop_front() else { break };
            self.ring_bytes -= old.message.len() + size_of::<LogLine>();
        }
    }
}

/// `log_sink_trad`: the line of the traditional log.
fn log_sink_trad(line: &LogLine) -> Vec<u8> {
    let head = format!(
        "{} {} [{}] [MY-{:06}] [{}] ",
        make_iso8601_timestamp(line.time),
        line.thread_id,
        line.level.label(),
        line.errcode,
        &line.subsystem[..line.subsystem.len().min(12)],
    );
    let mut text = head.into_bytes();
    // One line for each message.
    text.extend(line.message.iter().map(|&c| if c == b'\n' { b' ' } else { c }));
    text.truncate(LOG_BUFF_MAX - 1);
    text
}

/// `log_write_errstream`: a line that is no message.
pub fn log_write_errstream(line: &[u8]) {
    let mut text = Vec::with_capacity(line.len() + 1);
    text.extend_from_slice(line);
    text.push(b'\n');
    // Nobody is left to be told that the log cannot be written.
    let _ = io::stderr().write_all(&text);
}

/// `flush_error_log_messages`: writes the lines that waited. As long as the log is not set up, later ones wait again.
pub fn flush_error_log_messages() {
    let mut log = log();
    let Some(lines) = log.buffered.as_mut().map(std::mem::take) else {
        return;
    };
    let early = log.services.is_empty();
    if early {
        log.services = vec![Service::FilterInternal, Service::SinkInternal];
    }
    for line in lines {
        log.submit(line);
    }
    if early {
        log.services.clear();
    }
}

/// `discard_error_log_messages`: for a process that leaves the lines to its child.
pub fn discard_error_log_messages() {
    if let Some(lines) = &mut log().buffered {
        lines.clear();
    }
}

/// Why `log_error_services` is not taken (`log_error_stack_error`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogErrorStackError {
    /// The place in the text where the service or delimiter is wrong.
    Wrong(usize),
    NoPfsSupport,
    MultipleFilters,
}

fn parse_services(conf: &str) -> Result<Vec<Service>, LogErrorStackError> {
    let mut services = Vec::new();
    let mut at = 0;
    let mut delimited = true;
    let bytes = conf.as_bytes();
    while at < bytes.len() {
        match bytes[at] {
            b';' | b',' if delimited && !services.is_empty() => return Err(LogErrorStackError::Wrong(at)),
            b';' | b',' => delimited = true,
            c if c.is_ascii_whitespace() => {}
            _ => {
                let rest = &conf[at..];
                let end = rest.find([';', ',', ' ', '\t']).unwrap_or(rest.len());
                let service = match &rest[..end] {
                    "log_filter_internal" => Service::FilterInternal,
                    "log_sink_internal" => Service::SinkInternal,
                    _ => return Err(LogErrorStackError::Wrong(at)),
                };
                // Either is a singleton.
                if !delimited || services.contains(&service) {
                    return Err(LogErrorStackError::Wrong(at));
                }
                services.push(service);
                delimited = false;
                at += end;
                continue;
            }
        }
        at += 1;
    }
    if services.last() == Some(&Service::FilterInternal) {
        return Err(LogErrorStackError::Wrong(at));
    }
    Ok(services)
}

/// `log_builtins_error_stack(check_only)`
pub fn check_services(conf: &str) -> Result<(), LogErrorStackError> {
    let services = parse_services(conf)?;
    if !services.contains(&Service::SinkInternal) {
        return Err(LogErrorStackError::NoPfsSupport);
    }
    Ok(())
}

/// `log_builtins_error_stack`: the filters and sinks of `log_error_services`.
pub fn set_services(conf: &str) -> Result<(), LogErrorStackError> {
    let services = parse_services(conf)?;
    log().services = services;
    Ok(())
}

/// The log is set up: the lines that waited are written, and no line waits any more.
pub fn start_logging() {
    flush_error_log_messages();
    log().buffered = None;
}

/// `log_builtins_filter_update_verbosity`
pub fn set_verbosity(verbosity: u64) {
    VERBOSITY.store(verbosity as u32, Relaxed);
}

/// `log_timestamps`
pub fn set_local_time(local: bool) {
    LOCAL_TIME.store(local, Relaxed);
}

/// `log_builtins_filter_parse_suppression_list`: names and numbers of messages with commas between them; with `update` they
/// become the ones not logged. The error is the place where the list is wrong.
pub fn parse_suppression_list(list: &str, update: bool) -> Result<(), usize> {
    // `LOG_FILTER_RULE_MAX`, less the ones the filter has itself.
    const MAX_RULES: usize = 512 - 14;
    let mut codes = Vec::new();
    let mut at = 0;
    if !list.trim().is_empty() {
        for part in list.split(',') {
            let name = part.trim();
            let start = at + part.len() - part.trim_start().len();
            let code = if name.starts_with(|c: char| c.is_ascii_digit()) {
                name.parse().ok()
            } else {
                symbol_to_errno(name)
            };
            let known = code.filter(|&c| {
                (errors::EE_ERROR_FIRST..=errors::EE_ERROR_LAST).contains(&c)
                    || c >= ER_SERVER_RANGE_START && errors::message(c).is_some()
            });
            let code = known.filter(|_| codes.len() < MAX_RULES).ok_or(start)?;
            codes.push(code);
            at += part.len() + 1;
        }
    }
    if update {
        *SUPPRESSED.write().unwrap_or_else(|e| e.into_inner()) = codes;
    }
    Ok(())
}

/// `open_error_log`: the log goes to this file, and with it all that is written to the standard streams.
pub fn open_error_log(filename: &str) -> io::Result<()> {
    let mut log = log();
    redirect_to(filename)?;
    log.file = Some(filename.into());
    Ok(())
}

fn redirect_to(filename: &str) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = OpenOptions::new();
    let file: File = options.append(true).create(true).mode(0o640).open(filename)?;
    sys::redirect(&file, 2)?;
    sys::redirect(&file, 1)
}

/// `reopen_error_log`: FLUSH ERROR LOGS and SIGHUP, after the file was renamed. The error comes with the name of the file.
pub fn reopen_error_log() -> Result<(), (String, io::Error)> {
    let log = log();
    let Some(name) = &log.file else { return Ok(()) };
    redirect_to(name).map_err(|e| (name.clone(), e))
}

/// The lines that `performance_schema.error_log` shows, the oldest first.
pub fn logged_lines() -> Vec<LogLine> {
    log().ring.iter().cloned().collect()
}

/// `my_strerror`: the text of a system error, as `strerror` has it.
pub fn my_strerror(e: &io::Error) -> String {
    let text = e.to_string();
    // What the standard library puts before `gai_strerror`.
    let text = text.trim_start_matches("failed to lookup address information: ");
    match text.rfind(" (os error ") {
        Some(end) => text[..end].to_string(),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_and_lists() {
        let line = LogLine {
            time: 1_798_738_021_519_129,
            thread_id: 7,
            level: LogLevel::System,
            errcode: errors::ER_SRV_INIT_START,
            subsystem: "Server",
            message: b"MySQL Server\nInitialization - start.".to_vec(),
        };
        assert_eq!(
            String::from_utf8(log_sink_trad(&line)).unwrap(),
            "2026-12-31T17:27:01.519129Z 7 [System] [MY-015017] [Server] MySQL Server Initialization - start."
        );
        assert_eq!(check_services("log_filter_internal; log_sink_internal"), Ok(()));
        assert_eq!(
            check_services("log_filter_internal log_sink_internal"),
            Err(LogErrorStackError::Wrong(20))
        );
        assert_eq!(check_services("log_sink_syslog"), Err(LogErrorStackError::Wrong(0)));
        assert_eq!(parse_suppression_list("ER_SERVER_TEST_MESSAGE, MY-1", false), Err(24));
        assert_eq!(parse_suppression_list("10000,ER_ABORTING", false), Ok(()));
        assert_eq!(parse_suppression_list("1064", false), Err(0));
    }
}
