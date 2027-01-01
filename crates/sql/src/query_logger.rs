// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/log.cc (File_query_log, Query_logger, log_slow_applicable, Slow_log_throttle), sql/sys_vars.cc (the variables of both logs).

//! The general and the slow query log, each into a file, into its table in `mysql`, or into both (`log_output`).

use crate::log_tables;
use crate::sql_base::LogTable;
use crate::sql_table::FN_REFLEN;
use error_log::{ERROR_LEVEL, WARNING_LEVEL, log_err, make_iso8601_timestamp};
use errors::*;
use parking_lot::{Mutex, RwLock};
use session::query_options::OPTION_LOG_OFF;
use session::security_ctx::SUPER_ACL;
use session::set_var::{Refusal, SetValue, SetVar};
use session::sys_vars_hooks::{register_check, register_update, text_of};
use session::{
    EnumServerCommand as Com, GLOBAL, KilledState, Reported, SERVER_QUERY_NO_GOOD_INDEX_USED,
    SERVER_QUERY_NO_INDEX_USED, SERVER_QUERY_WAS_SLOW, SlowLogStart, Thd, Value, my_micro_time,
};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

// `log_output`
const LOG_NONE: u64 = 1;
const LOG_FILE: u64 = 2;
const LOG_TABLE: u64 = 4;

/// `LOG_BUFF_MAX`: a text that the server makes itself is cut there.
const LOG_BUFF_MAX: usize = 1024;

/// `File_query_log`
struct FileQueryLog {
    name: String,
    file: Option<File>,
    write_error: bool,
    /// The database that the last `use` in the file named
    db: Vec<u8>,
}

impl FileQueryLog {
    const fn new() -> FileQueryLog {
        FileQueryLog {
            name: String::new(),
            file: None,
            write_error: false,
            db: Vec::new(),
        }
    }

    fn open(&mut self) -> io::Result<()> {
        if self.file.is_some() {
            return Ok(());
        }
        self.write_error = false;
        if std::fs::metadata(&self.name).is_ok_and(|m| !m.is_file()) {
            return Err(io::Error::from_raw_os_error(0));
        }
        self.db.clear();
        let mut how = OpenOptions::new();
        how.append(true).create(true).mode(0o640);
        drop(how.open(&self.name)?);
        // Again by its real name, so that nobody puts a symbolic link in its place.
        let real = std::fs::canonicalize(&self.name)?;
        if !is_valid_log_name(real.as_os_str().as_encoded_bytes()) {
            log_err!(ERROR_LEVEL, ER_INVALID_ERROR_LOG_NAME, &*real.to_string_lossy());
            return Err(io::Error::from_raw_os_error(0));
        }
        let mut file = how.custom_flags(libc::O_NOFOLLOW).open(real)?;
        let head = format!(
            "{}, Version: {} ({}). started with:\nTcp port: {}  Unix socket: {}\nTime                 Id Command    Argument\n",
            PROGRAM.read(),
            text_of(GLOBAL.version.get()),
            text_of(GLOBAL.version_comment.get()),
            GLOBAL.port.get(),
            text_of(GLOBAL.socket.get()),
        );
        file.write_all(head.as_bytes())?;
        self.file = Some(file);
        Ok(())
    }

    fn close(&mut self) {
        if let Some(file) = self.file.take()
            && let Err(e) = file.sync_all()
        {
            self.check_and_print_write_error(&e);
        }
    }

    fn check_and_print_write_error(&mut self, e: &io::Error) {
        if !std::mem::replace(&mut self.write_error, true) {
            let (number, text) = errno_of(e);
            log_err!(ERROR_LEVEL, ER_FAILED_TO_WRITE_TO_FILE, &self.name, number, &text);
        }
    }

    fn write(&mut self, line: &[u8]) {
        let Some(file) = &mut self.file else {
            return;
        };
        if let Err(e) = file.write_all(line) {
            self.check_and_print_write_error(&e);
        }
    }
}

fn errno_of(e: &io::Error) -> (i32, String) {
    let number = e.raw_os_error().unwrap_or(0);
    (number, error_log::my_strerror(e))
}

/// `my_progname`
static PROGRAM: RwLock<String> = RwLock::new(String::new());
/// `LOCK_logger`: who writes reads it, who opens, closes or chooses writes it.
static LOCK_LOGGER: RwLock<()> = RwLock::new(());
/// `general_log_handler_list`, `slow_log_handler_list`, as the bits of `log_output`
static HANDLERS: AtomicU64 = AtomicU64::new(0);
static GENERAL_LOG: Mutex<FileQueryLog> = Mutex::new(FileQueryLog::new());
static SLOW_LOG: Mutex<FileQueryLog> = Mutex::new(FileQueryLog::new());

fn file_of(log: LogTable) -> &'static Mutex<FileQueryLog> {
    match log {
        LogTable::General => &GENERAL_LOG,
        LogTable::Slow => &SLOW_LOG,
    }
}

/// `set_handlers`
fn set_handlers(log_output: u64) {
    let _all = LOCK_LOGGER.write();
    HANDLERS.store(if log_output & LOG_NONE != 0 { 0 } else { log_output }, Relaxed);
}

/// `File_query_log::open`, and what is said when it fails
fn open_file(log: LogTable) -> bool {
    let mut file = file_of(log).lock();
    let Err(e) = file.open() else {
        return true;
    };
    let hint = match log {
        LogTable::General => ER_LOG_GENERAL_CANNOT_OPEN,
        LogTable::Slow => ER_LOG_SLOW_CANNOT_OPEN,
    };
    let (number, text) = errno_of(&e);
    let hint = errors::text(hint);
    log_err!(ERROR_LEVEL, ER_LOG_FILE_CANNOT_OPEN, &file.name, number, &text, hint);
    false
}

/// `reopen_log_file`
pub fn reopen_log_file(log: LogTable) -> bool {
    let _all = LOCK_LOGGER.write();
    file_of(log).lock().close();
    open_file(log)
}

fn is_valid_log_name(name: &[u8]) -> bool {
    let tail = name.len().checked_sub(4).filter(|at| *at > 0).map(|at| &name[at..]);
    !tail.is_some_and(|tail| tail.eq_ignore_ascii_case(b".ini") || tail.eq_ignore_ascii_case(b".cnf"))
}

/// `make_query_log_name`
pub fn make_query_log_name(log: LogTable) -> String {
    let host = text_of(GLOBAL.hostname.get());
    let host = if host.is_empty() { "mysql" } else { &host };
    let host = host.split_once('.').map_or(host, |(first, _)| first);
    let end = match log {
        LogTable::General => ".log",
        LogTable::Slow => "-slow.log",
    };
    format!("{}{host}{end}", text_of(GLOBAL.datadir.get()))
}

fn name_variable(log: LogTable) -> &'static session::sys_vars::CellStr {
    match log {
        LogTable::General => &GLOBAL.general_log_file,
        LogTable::Slow => &GLOBAL.slow_query_log_file,
    }
}

fn switch_variable(log: LogTable) -> &'static session::sys_vars::CellBool {
    match log {
        LogTable::General => &GLOBAL.general_log,
        LogTable::Slow => &GLOBAL.slow_query_log,
    }
}

/// The part of `init_common_variables` that looks at the options of the logs and gives the files their names. `false` ends the start.
pub fn check_options() -> bool {
    for (log, option, told) in [
        (LogTable::General, "--general_log_file", "--general-log-file option"),
        (LogTable::Slow, "--slow_query_log_file", "--slow-query-log-file option"),
    ] {
        let name = name_variable(log).get();
        if switch_variable(log).get() && name.is_some() && GLOBAL.log_output.get() & (LOG_FILE | LOG_NONE) == 0 {
            log_err!(WARNING_LEVEL, ER_LOG_FILES_GIVEN_LOG_OUTPUT_IS_TABLE, told);
        }
        match name.filter(|name| !name.is_empty()) {
            Some(name) if !is_valid_log_name(&name) => {
                log_err!(ERROR_LEVEL, ER_LOG_FILE_INVALID, option, &text_of(Some(name)));
                return false;
            }
            Some(_) => {}
            None => name_variable(log).set(Some(make_query_log_name(log).as_bytes().into())),
        }
    }
    true
}

/// The logs of a server that starts: a part of `init_server_components`
pub fn init(program: &str, initialize: bool) {
    *PROGRAM.write() = program.into();
    let to = GLOBAL.log_output.get();
    if initialize {
        GLOBAL.log_output.set(LOG_FILE);
    } else if to & LOG_NONE != 0 && to != LOG_NONE {
        log_err!(WARNING_LEVEL, ER_LOG_OUTPUT_CONTRADICTORY);
    }
    set_handlers(GLOBAL.log_output.get());
    for log in [LogTable::Slow, LogTable::General] {
        file_of(log).lock().name = text_of(name_variable(log).get());
        if switch_variable(log).get() && !reopen_log_file(log) {
            switch_variable(log).set(false);
        }
    }
}

/// The server stops: the tables are closed soon, so that only the files are left.
pub fn use_files_only() {
    let to = if GLOBAL.log_output.get() == LOG_NONE {
        LOG_NONE
    } else {
        LOG_FILE
    };
    set_handlers(to);
}

/// `cleanup`
pub fn cleanup() {
    GENERAL_LOG.lock().close();
    SLOW_LOG.lock().close();
}

/// A variable whose update failed without an error of its own
fn refused(thd: &mut Thd) -> Result<(), Reported> {
    thd.check_error()?;
    Err(thd.my_error(ER_WRONG_ARGUMENTS, &["SET".into()]))
}

/// `fix_general_log_state`, `fix_slow_log_state`
fn fix_state(thd: &mut Thd, log: LogTable) -> Result<(), Reported> {
    let wanted = switch_variable(log).get();
    if file_of(log).lock().file.is_some() == wanted {
        return Ok(());
    }
    let all = LOCK_LOGGER.write();
    if !wanted {
        file_of(log).lock().close();
        return Ok(());
    }
    // `activate_log_handler`: the table has to be there whatever `log_output` is.
    let activated = log_tables::activate(thd, log) && open_file(log);
    drop(all);
    if activated {
        set_handlers(GLOBAL.log_output.get());
        return Ok(());
    }
    switch_variable(log).set(false);
    refused(thd)
}

/// `fix_general_log_file`, `fix_slow_log_file`
fn fix_file(thd: &mut Thd, log: LogTable) -> Result<(), Reported> {
    let variable = name_variable(log);
    if variable.get().is_none() {
        variable.set(Some(make_query_log_name(log).as_bytes().into()));
    }
    file_of(log).lock().name = text_of(variable.get());
    if switch_variable(log).get() && !reopen_log_file(log) {
        switch_variable(log).set(false);
        return refused(thd);
    }
    Ok(())
}

/// `check_log_path`
fn check_log_path(thd: &mut Thd, set: &mut SetVar) -> Result<(), Refusal> {
    if set.value == SetValue::Default {
        return Ok(());
    }
    let Value::Str(path) = &set.save else {
        return Err(Refusal::WrongValue);
    };
    let too_long = |thd: &mut Thd, name: &str| Err(thd.my_error(ER_PATH_LENGTH, &[name.into()]).into());
    if !is_valid_log_name(path) || path.is_empty() {
        return Err(Refusal::WrongValue);
    }
    if path.len() > FN_REFLEN {
        return too_long(thd, set.var.name);
    }
    let name = String::from_utf8_lossy(path).into_owned();
    if let Ok(found) = std::fs::metadata(&name) {
        // `S_IWRITE`: its owner may write it.
        let is_writable = std::os::unix::fs::PermissionsExt::mode(&found.permissions()) & 0o200 != 0;
        return match found.is_file() && is_writable {
            true => Ok(()),
            false => Err(Refusal::WrongValue),
        };
    }
    let directory = name.rfind('/').map_or(0, |at| at + 1);
    const FN_LEN: usize = 256;
    if name.len() - directory >= FN_LEN {
        return too_long(thd, set.var.name);
    }
    let is_good = directory == 0 || mysys::my_systime::may_write(&name[..directory]);
    is_good.then_some(()).ok_or(Refusal::WrongValue)
}

/// Brings the functions of the logs' variables.
pub fn register() {
    register_check("check_log_path", check_log_path);
    register_update("fix_general_log_file", |thd, _, _| fix_file(thd, LogTable::General));
    register_update("fix_slow_log_file", |thd, _, _| fix_file(thd, LogTable::Slow));
    register_update("fix_general_log_state", |thd, _, _| fix_state(thd, LogTable::General));
    register_update("fix_slow_log_state", |thd, _, _| fix_state(thd, LogTable::Slow));
    register_update("fix_log_output", |_, _, _| {
        set_handlers(GLOBAL.log_output.get());
        Ok(())
    });
    register_update("update_log_throttle_queries_not_using_indexes", |thd, _, _| {
        let left = THROTTLE.lock().take_suppressed();
        print_summary(thd, left);
        Ok(())
    });
}

/// Who the session is: `priv_user[user] @ host [ip]`
fn user_host(thd: &Thd) -> Vec<u8> {
    let ctx = &thd.security_ctx;
    [
        &ctx.priv_user[..],
        b"[",
        &ctx.user,
        b"] @ ",
        &ctx.host,
        b" [",
        &ctx.ip,
        b"]",
    ]
    .concat()
}

/// `general_log_write`
pub fn general_log_write(thd: &mut Thd, command: Com, text: &[u8]) {
    if GLOBAL.general_log.get() {
        write_general(thd, command, text);
    }
}

/// `general_log_print`, of a text that the server makes: it is made only if somebody reads it.
pub fn general_log_print(thd: &mut Thd, command: Com, text: impl FnOnce(&Thd) -> Vec<u8>) {
    if GLOBAL.general_log.get() {
        let mut text = text(thd);
        text.truncate(LOG_BUFF_MAX - 1);
        write_general(thd, command, &text);
    }
}

#[cold]
fn write_general(thd: &mut Thd, command: Com, text: &[u8]) {
    // `log_command`
    let ctx = &thd.security_ctx;
    let is_off = thd.variables.option_bits & OPTION_LOG_OFF != 0
        && (ctx.check_access(SUPER_ACL) || ctx.has_global_grant("CONNECTION_ADMIN"));
    if is_off {
        return;
    }
    let now = my_micro_time();
    let name = command.name(false);
    let _one = LOCK_LOGGER.read();
    let handlers = HANDLERS.load(Relaxed);
    if handlers & LOG_FILE != 0 {
        let start = format!("{}\t{:5} {name}\t", make_iso8601_timestamp(now), thd.shared.thread_id);
        let line = [start.as_bytes(), text, b"\n"].concat();
        GENERAL_LOG.lock().write(&line);
    }
    if handlers & LOG_TABLE != 0 {
        log_tables::log_general(thd, now, &user_host(thd), name, text);
    }
}

/// One entry of the slow log
pub struct SlowEntry<'a> {
    pub now: u64,
    pub start: u64,
    pub user_host: &'a [u8],
    pub query_time: u64,
    pub lock_time: u64,
    pub rows_sent: u64,
    pub rows_examined: u64,
    pub text: &'a [u8],
}

/// The line that tells of suppressed entries: how many, with the time that they took together
#[derive(Clone, Copy)]
struct Suppressed {
    count: u64,
    exec_time: u64,
}

/// `slow_log_write`; `aggregate` is for the line about suppressed entries.
fn slow_log_write(thd: &mut Thd, text: Option<&[u8]>, aggregate: Option<Suppressed>) {
    if !(thd.enable_slow_log && GLOBAL.slow_query_log.get()) {
        return;
    }
    let now = my_micro_time();
    let query_time = match aggregate {
        Some(of) => of.exec_time,
        None => now.saturating_sub(thd.start_utime),
    };
    let who = match aggregate {
        // `aggregate_sctx` is nobody.
        Some(_) => b"[] @  []".to_vec(),
        None => user_host(thd),
    };
    let (sent, examined) = thd.statement_row_counts();
    let entry = SlowEntry {
        now,
        start: thd.start_time,
        user_host: &who,
        query_time,
        // shortcut: nobody measures how long a statement waits for its tables; take the time in `lock_tables` when something shows it.
        lock_time: 0,
        rows_sent: sent,
        rows_examined: examined,
        text: text.unwrap_or(thd.shared.command().name(false).as_bytes()),
    };
    let _one = LOCK_LOGGER.read();
    let handlers = HANDLERS.load(Relaxed);
    if handlers & LOG_FILE != 0 {
        write_slow(thd, &entry, text.is_none());
    }
    if handlers & LOG_TABLE != 0 {
        log_tables::log_slow(thd, &entry);
    }
}

/// `File_query_log::write_slow`
fn write_slow(thd: &mut Thd, entry: &SlowEntry, is_command: bool) {
    use std::fmt::Write as _;
    let seconds = |micros: u64| format!("{:.6}", micros as f64 / 1e6);
    let mut out = Vec::new();
    if !session::mysqld_options::OPT.log_short_format.get() {
        out.extend(format!("# Time: {}\n# User@Host: ", make_iso8601_timestamp(entry.now)).bytes());
        out.extend(entry.user_host);
        out.extend(format!("  Id: {:5}\n", thd.shared.thread_id).bytes());
    }
    let mut counts = format!(
        "# Query_time: {}  Lock_time: {} Rows_sent: {}  Rows_examined: {}",
        seconds(entry.query_time),
        seconds(entry.lock_time),
        entry.rows_sent,
        entry.rows_examined
    );
    if let Some(extra) = thd.slow_log_extra() {
        let errno = thd.da().error().map_or(0, |e| e.mysql_errno);
        let (id, killed) = (thd.shared.thread_id, thd.shared.killed() as u32);
        let _ = write!(counts, " Thread_id: {id} Errno: {errno} Killed: {killed}");
        for (name, value) in SlowLogStart::NAMES.iter().zip(extra) {
            let _ = write!(counts, " {name}: {value}");
        }
        let (start, end) = match entry.start {
            0 => (String::new(), make_iso8601_timestamp(entry.now)),
            start => (
                make_iso8601_timestamp(start),
                make_iso8601_timestamp(start + entry.query_time),
            ),
        };
        let _ = write!(counts, "  Start: {start} End: {end}");
    }
    out.extend(counts.bytes());
    out.push(b'\n');
    let mut log = SLOW_LOG.lock();
    if let Some(db) = thd.db().filter(|db| ***db != log.db[..]) {
        log.db = db.to_vec();
        out.extend([b"use ", &db[..], b";\n"].concat());
    }
    out.extend(format!("SET timestamp={};\n", entry.start / 1_000_000).bytes());
    if is_command {
        out.extend(b"# administrator command: ");
    }
    out.extend(entry.text);
    out.extend(b";\n");
    log.write(&out);
}

/// `Slow_log_throttle`, `log_throttle_qni`: statements without an index, so many a minute
struct Throttle {
    window_end: u64,
    count: u64,
    exec_time: u64,
}

static THROTTLE: Mutex<Throttle> = Mutex::new(Throttle {
    window_end: 0,
    count: 0,
    exec_time: 0,
});

impl Throttle {
    /// `LOG_THROTTLE_WINDOW_SIZE`
    const WINDOW: u64 = 60_000_000;

    /// `prepare_summary`
    fn take_suppressed(&mut self) -> Option<Suppressed> {
        let rate = GLOBAL.log_throttle_queries_not_using_indexes.get();
        let count = self.count.checked_sub(rate).filter(|n| *n > 0)?;
        self.count = 0;
        let exec_time = self.exec_time;
        Some(Suppressed { count, exec_time })
    }

    /// `log`: whether the statement is suppressed, and the summary that is due
    fn log(&mut self, now: u64, start: u64, eligible: bool) -> (bool, Option<Suppressed>) {
        let mut due = None;
        if now >= self.window_end {
            due = self.take_suppressed();
            if eligible {
                *self = Throttle {
                    window_end: now + Self::WINDOW,
                    count: 0,
                    exec_time: 0,
                };
            }
        }
        if !eligible {
            return (false, due);
        }
        self.count += 1;
        let suppress = self.count > GLOBAL.log_throttle_queries_not_using_indexes.get();
        if suppress {
            self.exec_time += now.saturating_sub(start);
        }
        (suppress, due)
    }
}

fn print_summary(thd: &mut Thd, of: Option<Suppressed>) {
    if let Some(of) = of {
        let text = format!("throttle: {:10} 'index not used' warning(s) suppressed.", of.count);
        slow_log_write(thd, Some(text.as_bytes()), Some(of));
    }
}

/// `log_slow_applicable`
fn log_slow_applicable(thd: &mut Thd) -> bool {
    if thd.in_sub_stmt != 0 || thd.shared.killed() == KilledState::KillConnection {
        return false;
    }
    if thd.da().error().is_some_and(|e| e.mysql_errno == ER_PARSE_ERROR) {
        return false;
    }
    let without = thd.server_status & (SERVER_QUERY_NO_INDEX_USED | SERVER_QUERY_NO_GOOD_INDEX_USED) != 0;
    let warn_no_index = without && GLOBAL.log_queries_not_using_indexes.get() && !thd.sql_command.is_status_command();
    let is_slow = thd.server_status & SERVER_QUERY_WAS_SLOW != 0 || warn_no_index;
    let log_this = is_slow && thd.statement_row_counts().1 >= thd.variables.min_examined_row_limit;
    if log_this {
        thd.shared.status.long_query_count.add(1);
    }
    if !(thd.enable_slow_log && GLOBAL.slow_query_log.get()) {
        return false;
    }
    let mut suppress = false;
    if GLOBAL.log_throttle_queries_not_using_indexes.get() > 0 {
        let (this, due) = THROTTLE.lock().log(my_micro_time(), thd.start_utime, warn_no_index);
        suppress = this;
        print_summary(thd, due);
    }
    log_this && !suppress
}

/// `log_slow_statement`, after `update_slow_query_status`
pub fn log_slow_statement(thd: &mut Thd) {
    if log_slow_applicable(thd) {
        let text = thd.rewritten_query.as_ref().or(thd.query()).cloned();
        slow_log_write(thd, text.as_deref(), None);
    }
}

#[test]
fn a_throttle_lets_so_many_pass() {
    GLOBAL.log_throttle_queries_not_using_indexes.set(2);
    let mut throttle = Throttle {
        window_end: 0,
        count: 0,
        exec_time: 0,
    };
    let mut log = |now, eligible| {
        let (suppress, due) = throttle.log(now, now - 5, eligible);
        (suppress, due.map(|d| (d.count, d.exec_time)))
    };
    assert_eq!(log(10, true), (false, None));
    assert_eq!(log(11, true), (false, None));
    assert_eq!(log(12, true), (true, None));
    assert_eq!(log(13, false), (false, None));
    assert_eq!(log(14, true), (true, None));
    // The window is over: another statement tells of what was suppressed.
    assert_eq!(log(Throttle::WINDOW + 10, false), (false, Some((2, 10))));
    assert_eq!(log(Throttle::WINDOW + 11, true), (false, None));
}
