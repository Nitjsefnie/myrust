// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_reload.cc (handle_reload_request), sql/sql_parse.cc (sql_kill, shutdown, flush of mysql_execute_command).

//! KILL, SHUTDOWN, FLUSH and RESET PERSIST: statements to the server itself.

use crate::rpl_source::{self, Purge};
use crate::sql_base::{close_cached_tables, tdc_remove_table};
use crate::sql_parse::Command;
use crate::table::table_name;
use ::auth::check_global_access;
use errors::*;
use item::{Items, OpenTables};
use parser::*;
use query::{Lex, ParseContext, Resolver};
use session::auth_acls::RELOAD_ACL;
use session::security_ctx::SUPER_ACL;
use session::status_vars::flush_global_status;
use session::thd_manager::THD_MANAGER;
use session::{KilledState, Reported, Thd};
use std::sync::OnceLock;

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
        Statement::Flush { type_, tables, .. } => flush(command.thd, type_, &tables, None),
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
            ..
        } => {
            check_global_access(command.thd, RELOAD_ACL)?;
            // `reset_slave_cmd`: no channel but the one without a name is there, and it has no source yet.
            if let Some(name) = opt_channel_name.filter(|name| !name.is_empty()) {
                let args = [(&name[..]).into()];
                return Err(command.thd.my_error(ER_REPLICA_CHANNEL_DOES_NOT_EXIST, &args));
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
    let Some(time) = time else {
        return Err(r.thd.my_error(ER_WRONG_ARGUMENTS, &["PURGE LOGS BEFORE".into()]));
    };
    rpl_source::purge_source_logs(r.thd, Purge::Before(time.tv_sec as u64))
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
    let is_system_user = thread.data().system_user && !ctx.has_global_grant("SYSTEM_USER");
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
    if let Some(kill_mysql) = KILL_MYSQL.get() {
        kill_mysql();
    }
    Ok(())
}

/// `handle_reload_request`. The logs other than the error log are not written yet, so nothing is to be done for them.
fn flush(thd: &mut Thd, type_: u32, tables: &[TableIdent], number: Option<u64>) -> Result<(), Reported> {
    if type_ & REFRESH_GRANT != 0 {
        crate::auth::reload(thd)?;
    }
    if type_ & (REFRESH_READ_LOCK | REFRESH_FOR_EXPORT) != 0 {
        return Err(thd.my_error(ER_NOT_SUPPORTED_YET, &["FLUSH TABLES WITH READ LOCK".into()]));
    }
    if type_ & REFRESH_TABLES != 0 {
        if tables.is_empty() {
            close_cached_tables();
        }
        for ident in tables {
            let name = table_name(thd, ident)?;
            tdc_remove_table(&name.db, &name.table_name);
        }
    }
    if type_ & REFRESH_STATUS != 0 {
        // The session's counters go into the sum, as if it had ended.
        THD_MANAGER.add_to_finished(&thd.shared.status);
        thd.shared.status.clear();
        THD_MANAGER.clear_finished();
        flush_global_status();
    }
    if type_ & (REFRESH_LOG | REFRESH_BINARY_LOG) != 0 && binlog::binlog::is_open() {
        binlog::binlog::rotate_and_purge(true);
    }
    if type_ & REFRESH_SOURCE != 0 {
        rpl_source::reset_binary_logs_and_gtids(thd, number)?;
    }
    thd.my_ok(0, 0, b"");
    Ok(())
}
