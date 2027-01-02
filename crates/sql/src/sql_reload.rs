// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_reload.cc (handle_reload_request), sql/sql_parse.cc (sql_kill, shutdown, flush of mysql_execute_command).

//! KILL, SHUTDOWN, FLUSH and RESET PERSIST: statements to the server itself.

use crate::lock_tables;
use crate::query_logger::reopen_log_file;
use crate::rpl_source::{self, Purge};
use crate::sql_base::{LogTable, close_cached_tables};
use crate::sql_parse::Command;
use crate::table::table_name;
use errors::*;
use item::{Items, OpenTables};
pub use parser::REFRESH_LOG;
use parser::*;
use query::{Lex, ParseContext, Resolver};
use session::security_ctx::SUPER_ACL;
use session::status_vars::flush_global_status;
use session::thd_manager::THD_MANAGER;
use session::{EnumServerCommand, GLOBAL, KilledState, Reported, Severity, Thd};
use std::sync::OnceLock;

/// `handle_reload_request` of ALTER INSTANCE RELOAD TLS, which the crate with the connections has
pub static RELOAD_TLS: OnceLock<fn(&mut Thd, &[u8], bool) -> Result<(), Reported>> = OnceLock::new();

/// ALTER INSTANCE RELOAD TLS [FOR CHANNEL x] [NO ROLLBACK ON ERROR]
pub fn reload_tls(thd: &mut Thd, channel: &[u8], rollback_on_error: bool) -> Result<(), Reported> {
    if ![&b"mysql_main"[..], b"mysql_admin"]
        .iter()
        .any(|known| channel.eq_ignore_ascii_case(known))
    {
        return Err(thd.my_error(ER_SYNTAX_ERROR, &[]));
    }
    if !thd.security_ctx.skip_grants && !thd.security_ctx.has_global_grant("CONNECTION_ADMIN") {
        return Err(thd.my_error(ER_SPECIFIC_ACCESS_DENIED_ERROR, &["CONNECTION_ADMIN".into()]));
    }
    if let Some(reload) = RELOAD_TLS.get() {
        reload(thd, channel, rollback_on_error)?;
    }
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// `kill_mysql`: the program ends the server.
pub static KILL_MYSQL: OnceLock<fn()> = OnceLock::new();

/// Whether the statement is one of these.
pub fn is_reload(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::Kill { .. }
            | Statement::Shutdown
            | Statement::Flush { .. }
            | Statement::ResetPersist { .. }
            | Statement::Reset { .. }
            | Statement::PurgeTo { .. }
            | Statement::PurgeBefore(_)
    )
}

pub fn execute(command: Command, statement: Statement) -> Result<(), Reported> {
    match statement {
        Statement::Kill { only_kill_query, value } => kill(command, only_kill_query, value),
        Statement::Shutdown => shutdown(command.thd),
        Statement::Flush {
            type_,
            tables,
            opt_channel_name,
            ..
        } => {
            if type_ & REFRESH_RELAY_LOG != 0 {
                crate::rpl_replica::replication(command.thd)?
                    .flush_relay_logs(command.thd, opt_channel_name.as_deref())?;
            }
            flush(command.thd, type_, &tables, None)
        }
        Statement::ResetPersist { if_exists, name } => {
            let name = name.map(|n| String::from_utf8_lossy(&n).into_owned());
            session::persisted_variable::reset_persisted_variables(command.thd, name.as_deref(), if_exists)?;
            command.thd.my_ok(0, 0, b"");
            Ok(())
        }
        Statement::Reset {
            type_,
            opt_channel_name,
            next_binlog_file_nr,
            replica_all,
        } => {
            // RESET BINARY LOGS AND GTIDS holds the global read lock, which is asked for like that of FLUSH TABLES.
            let locks = match type_ & REFRESH_SOURCE {
                0 => 0,
                _ => REFRESH_TABLES | REFRESH_READ_LOCK,
            };
            crate::auth::precheck::check_reload(command.thd, type_ | locks)?;
            if type_ & REFRESH_REPLICA != 0 {
                crate::rpl_replica::replication(command.thd)?.reset_replica(
                    command.thd,
                    opt_channel_name.as_deref(),
                    replica_all,
                )?;
            }
            flush(command.thd, type_, &[], next_binlog_file_nr)
        }
        Statement::PurgeTo { to_log } => rpl_source::purge_source_logs(command.thd, Purge::To(&to_log)),
        Statement::PurgeBefore(time) => purge_before(command, time),
        _ => unreachable!("`is_reload` knows only the ones above"),
    }
}

/// PURGE BINARY LOGS BEFORE
fn purge_before(command: Command, time: Expr) -> Result<(), Reported> {
    let (mut items, mut tables) = (Items::default(), OpenTables::default());
    let mut lex = Lex {
        text: command.text,
        param_positions: command.param_list,
        ..Lex::default()
    };
    let mut r = Resolver {
        thd: command.thd,
        items: &mut items,
        tables: &mut tables,
        lex: &mut lex,
    };
    let block = r.new_top_level_query()?;
    let mut item = r.itemize(&mut ParseContext::new(block), time)?;
    r.fix_fields(&mut item)?;
    r.check_cols(item, 1)?;
    let mut warnings = 0;
    let time = r.eval(|cx| cx.get_timeval(item, &mut warnings))?;
    r.thd.check_error()?;
    // `UNIX_TIMESTAMP(NULL)` is taken for 0.
    let time = time.map_or(0, |time| time.tv_sec as u64);
    rpl_source::purge_source_logs(r.thd, Purge::Before(time))
}

/// `sql_kill`, `kill_one_thread`
fn kill(command: Command, only_kill_query: bool, value: Expr) -> Result<(), Reported> {
    let (mut items, mut tables) = (Items::default(), OpenTables::default());
    let mut lex = Lex {
        text: command.text,
        param_positions: command.param_list,
        ..Lex::default()
    };
    let mut r = Resolver {
        thd: command.thd,
        items: &mut items,
        tables: &mut tables,
        lex: &mut lex,
    };
    let block = r.new_top_level_query()?;
    let mut item = r.itemize(&mut ParseContext::new(block), value)?;
    if r.lex.table_or_sp_used() {
        let what = "Usage of subqueries or stored function calls as part of this statement";
        return Err(r.thd.my_error(ER_NOT_SUPPORTED_YET, &[what.into()]));
    }
    r.fix_fields(&mut item)?;
    r.check_cols(item, 1)?;
    r.optimize_lone_subqueries(block)?;
    let id = r.eval(|cx| cx.val_int(item))?;
    let thd = command.thd;
    thd.check_error()?;
    let id = id.unwrap_or(0);
    let Some(thread) = u32::try_from(id).ok().and_then(|id| THD_MANAGER.find_thd(id)) else {
        return Err(thd.my_error(ER_NO_SUCH_THREAD, &[id.into()]));
    };
    let ctx = &thd.security_ctx;
    let is_own = {
        let data = thread.data();
        data.priv_user == ctx.priv_user && data.priv_host == ctx.priv_host
    };
    let may_kill = ctx.check_access(SUPER_ACL) || ctx.has_global_grant("CONNECTION_ADMIN");
    // `THD::is_system_user`: as it was at the login, whatever was granted since.
    let is_system_user = thread.data().system_user && !thd.shared.data().system_user;
    if !is_own && (!may_kill || is_system_user) {
        return Err(thd.my_error(ER_KILL_DENIED_ERROR, &[id.into()]));
    }
    thread.awake(match only_kill_query {
        true => KilledState::KillQuery,
        false => KilledState::KillConnection,
    });
    if thd.shared.killed() == KilledState::NotKilled {
        thd.my_ok(0, 0, b"");
    }
    Ok(())
}

fn shutdown(thd: &mut Thd) -> Result<(), Reported> {
    // SHUTDOWN_ACL
    if !thd.security_ctx.check_access(1 << 7) {
        return Err(thd.my_error(ER_SPECIFIC_ACCESS_DENIED_ERROR, &["SHUTDOWN".into()]));
    }
    thd.my_ok(0, 0, b"");
    crate::query_logger::general_log_write(thd, EnumServerCommand::Query, b"");
    if let Some(kill_mysql) = KILL_MYSQL.get() {
        kill_mysql();
    }
    Ok(())
}

/// The part of `handle_reload_request` that begins the files of the general and the slow log again
pub fn reopen_query_logs(type_: u32) -> bool {
    const LOG_FILE: u64 = 2;
    let to_file = GLOBAL.log_output.get() & LOG_FILE != 0;
    let is_due = |flag: u32, is_on: bool| to_file && is_on && type_ & (REFRESH_LOG | flag) != 0;
    let slow = !is_due(REFRESH_SLOW_LOG, GLOBAL.slow_query_log.get()) || reopen_log_file(LogTable::Slow);
    let general = !is_due(REFRESH_GENERAL_LOG, GLOBAL.general_log.get()) || reopen_log_file(LogTable::General);
    slow && general
}

fn flush_query_logs(thd: &mut Thd, type_: u32) -> Result<(), Reported> {
    match reopen_query_logs(type_) {
        true => Ok(()),
        // The reason is in the error log.
        false => Err(thd.my_error(ER_UNKNOWN_ERROR, &[])),
    }
}

/// `handle_reload_request`
fn flush(thd: &mut Thd, type_: u32, tables: &[TableIdent], number: Option<u64>) -> Result<(), Reported> {
    crate::auth::precheck::check_reload(thd, type_)?;
    if type_ & REFRESH_GRANT != 0 {
        let args = ["FLUSH PRIVILEGES".into()];
        thd.push_warning(Severity::Warning, ER_WARN_DEPRECATED_SYNTAX_NO_REPLACEMENT, &args);
        crate::auth::reload(thd)?;
    }
    if type_ & REFRESH_FOR_EXPORT != 0 {
        return Err(thd.my_error(ER_NOT_SUPPORTED_YET, &["FLUSH TABLES ... FOR EXPORT".into()]));
    }
    if type_ & REFRESH_READ_LOCK != 0 {
        if thd.under_lock_tables {
            return Err(thd.my_error(ER_LOCK_OR_ACTIVE_TRANSACTION, &[]));
        }
        match tables {
            [] => crate::global_read_lock::lock_global_read_lock(thd, |thd| close_cached_tables(thd, None))?,
            tables => lock_tables::flush_and_lock(thd, tables)?,
        }
    } else if type_ & REFRESH_TABLES != 0 {
        let names: Result<Vec<_>, _> = tables.iter().map(|ident| table_name(thd, ident)).collect();
        let names = names?;
        // The tables that are locked are closed as well, and there again afterwards.
        let of_list = match &names[..] {
            [] => lock_tables::all_locked_for_write(thd)?,
            names => names.to_vec(),
        };
        let closed = lock_tables::close_for_ddl(thd, of_list)?;
        let flushed = close_cached_tables(thd, Some(&names[..]).filter(|names| !names.is_empty()));
        lock_tables::reopen(thd, closed, &[]);
        flushed?;
    }
    if type_ & REFRESH_STATUS != 0 {
        // The session's counters go into the sum, as if it had ended.
        THD_MANAGER.add_to_finished(&thd.shared.status);
        thd.shared.status.clear();
        THD_MANAGER.clear_finished();
        flush_global_status();
        crate::status_readers::status_is_flushed();
    }
    flush_query_logs(thd, type_)?;
    if type_ & (REFRESH_LOG | REFRESH_ENGINE_LOG) != 0 {
        rpl_source::ha_flush_logs(false);
    }
    if type_ & (REFRESH_LOG | REFRESH_BINARY_LOG) != 0 && binlog::binlog::is_open() {
        let rotated = binlog::binlog::rotate_and_purge(true);
        rotated.map_err(|(code, text)| thd.my_message(code, text))?;
    }
    if type_ & REFRESH_SOURCE != 0 {
        rpl_source::reset_binary_logs_and_gtids(thd, number)?;
    }
    thd.my_ok(0, 0, b"");
    Ok(())
}
