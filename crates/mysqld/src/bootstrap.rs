// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/bootstrap.cc, sql/mysqld.cc (process_bootstrap).

//! Statements that no client sends: those of `--initialize` and of the file of `--init-file`. A thread of its own runs
//! them, in a session without a connection, through the same `Dispatcher` as a client's.

use crate::Server;
use crate::options::{log_my_error, opt_initialize};
use crate::sql_bootstrap::{BootstrapParser, NextQuery};
use crate::sql_initialize::CompiledInCommandIterator;
use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, Logged, WARNING_LEVEL, log_err, my_strerror};
use errors::*;
use protocol::mysql_com::CLIENT_MULTI_RESULTS;
use protocol::{Net, Protocol};
use session::query_options::OPTION_BIN_LOG;
use session::system_variables::find_definition;
use session::thd_manager::THD_MANAGER;
use session::{GLOBAL, InternalErrorHandler, SqlCondition, Thd, ThdShared, ThreadType, next_query_id};
use std::any::Any;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::thread;

/// `Command_iterator`
pub trait CommandIterator {
    fn begin(&mut self) -> Result<(), Logged> {
        Ok(())
    }
    fn next(&mut self) -> NextQuery;
    fn end(&mut self) {}
}

/// `File_command_iterator`
impl<R: BufRead> CommandIterator for BootstrapParser<R> {
    fn next(&mut self) -> NextQuery {
        self.next_query()
    }
}

/// An index of the server's own tables may be longer than the row format allows.
struct KeyLengthErrorHandler;
impl InternalErrorHandler for KeyLengthErrorHandler {
    fn handle_condition(&mut self, condition: &mut SqlCondition) -> bool {
        condition.mysql_errno == ER_TOO_LONG_KEY
    }
    fn as_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

/// `process_iterator`: `false` when a statement failed, after which none runs.
fn process_iterator(thd: &mut Thd, protocol: &mut Protocol, server: &Server, it: &mut dyn CommandIterator) -> bool {
    let mut good = it.begin().is_ok();
    while good {
        thd.da().reset_status();
        thd.da().reset_conditions();
        match it.next() {
            Ok(None) => break,
            Ok(Some(query)) => {
                thd.set_query(Some(query.as_slice().into()));
                thd.query_id = next_query_id();
                thd.set_time();
                thd.push_internal_handler(Box::new(KeyLengthErrorHandler));
                server.dispatcher.query(thd, protocol, &query, &[]);
                thd.pop_internal_handler();
            }
            Err(text) => {
                let _ = thd.my_message(ER_UNKNOWN_ERROR, text.into_bytes());
            }
        }
        // shortcut: `--initialize` goes on after a statement that is not ported, and after one whose table such a statement should have made;
        // until all of its scripts' are.
        let not_ported = thd.da().error();
        let not_ported = not_ported.filter(|e| matches!(e.mysql_errno, ER_NOT_SUPPORTED_YET | ER_NO_SUCH_TABLE));
        if opt_initialize()
            && let Some(text) = not_ported.map(|e| e.message_text.clone())
        {
            log_err!(WARNING_LEVEL, ER_LOG_PRINTF_MSG, &text);
            thd.da().reset_status();
            thd.my_ok(0, 0, b"");
        }
        good = !thd.da().is_error();
        protocol.send_statement_status(thd);
    }
    it.end();
    good
}

/// `handle_bootstrap_impl`
fn handle_bootstrap(
    thd: &mut Thd,
    protocol: &mut Protocol,
    server: &Server,
    init_file: Option<BootstrapParser<BufReader<File>>>,
) -> bool {
    thd.security_ctx.user = b"boot".to_vec();
    thd.publish_security_ctx();
    protocol.add_client_capability(CLIENT_MULTI_RESULTS);
    if thd.system_thread == ThreadType::ServerInitialize {
        // Disable_binlog_guard, Disable_sql_log_bin_guard
        let (bits, log_bin) = (thd.variables.option_bits, thd.variables.sql_log_bin);
        thd.variables.option_bits &= !OPTION_BIN_LOG;
        thd.variables.sql_log_bin = false;
        server
            .dispatcher
            .query(thd, protocol, b"SET @is_mysql_encrypted = 'N'", &[]);
        let done = process_iterator(
            thd,
            protocol,
            server,
            &mut CompiledInCommandIterator::new(&*server.hooks),
        );
        thd.variables.option_bits = thd.variables.option_bits & !OPTION_BIN_LOG | bits & OPTION_BIN_LOG;
        thd.variables.sql_log_bin = log_bin;
        thd.system_thread = ThreadType::InitFile;
        if !done {
            return false;
        }
    }
    init_file.is_none_or(|mut file| process_iterator(thd, protocol, server, &mut file))
}

/// `run_bootstrap_thread`: `false` when something went wrong, which the log has.
fn run_bootstrap_thread(
    server: &Arc<Server>,
    init_file: Option<BootstrapParser<BufReader<File>>>,
    system_thread: ThreadType,
) -> bool {
    let id = THD_MANAGER.get_new_thread_id();
    let shared = Arc::new(ThdShared::new_system(id));
    THD_MANAGER.add_thd(shared.clone());
    let (own, own_server) = (shared.clone(), server.clone());
    let run = move || {
        catch_unwind(AssertUnwindSafe(|| {
            let mut thd = Thd::from_shared(own.clone());
            thd.system_thread = system_thread;
            // The scripts are written for the compiled-in values, whatever the options say.
            for name in [
                "sql_mode",
                "completion_type",
                "explicit_defaults_for_timestamp",
                "collation_server",
                "collation_connection",
                "default_table_encryption",
                "transaction_read_only",
            ] {
                if let Some(var) = find_definition(name) {
                    var.store_in(&mut thd.variables, &var.default);
                }
            }
            let mut protocol = Protocol::new(Net::new(None, own.clone()));
            let done = handle_bootstrap(&mut thd, &mut protocol, &own_server, init_file);
            own_server.dispatcher.cleanup(&mut thd);
            done
        }))
        .unwrap_or(false)
    };
    let builder = thread::Builder::new()
        .name("bootstrap".into())
        .stack_size(GLOBAL.thread_stack.get() as usize);
    let done = match builder.spawn(run) {
        Ok(handle) => handle.join().unwrap_or(false),
        Err(e) => {
            log_err!(WARNING_LEVEL, ER_BOOTSTRAP_CANT_THREAD, e.raw_os_error().unwrap_or(0));
            false
        }
    };
    THD_MANAGER.release_thread_id(id);
    THD_MANAGER.remove_thd(&shared);
    done
}

/// `process_bootstrap`: the statements of `--initialize`, then those of `--init-file`. A failure in the latter ends the
/// server only when it initializes.
pub fn process_bootstrap(server: &Arc<Server>) -> Result<(), Logged> {
    let name = GLOBAL.init_file.get().map(|n| String::from_utf8_lossy(&n).into_owned());
    let mut file = None;
    if let Some(name) = &name {
        let opened = if name.is_empty() {
            None
        } else {
            log_err!(INFORMATION_LEVEL, ER_BEG_INITFILE, name);
            let report = |e: &std::io::Error| {
                let errno = e.raw_os_error().unwrap_or(0);
                log_my_error(EE_FILENOTFOUND, &[name.into(), errno.into(), (&my_strerror(e)).into()]);
            };
            File::open(name).inspect_err(report).ok()
        };
        let Some(opened) = opened else {
            log_err!(ERROR_LEVEL, ER_INIT_CANT_OPEN_BOOTSTRAP_FILE, name);
            return Err(Logged);
        };
        file = Some(BootstrapParser::new(name, BufReader::new(opened)));
    }
    if file.is_none() && !opt_initialize() {
        return Ok(());
    }
    let system_thread = if opt_initialize() {
        ThreadType::ServerInitialize
    } else {
        ThreadType::InitFile
    };
    let done = run_bootstrap_thread(server, file, system_thread);
    if let Some(name) = &name {
        log_err!(INFORMATION_LEVEL, ER_END_INITFILE, name);
    }
    if opt_initialize() {
        if !done {
            return Err(Logged);
        }
        server.hooks.init_system_views()?;
    }
    Ok(())
}
