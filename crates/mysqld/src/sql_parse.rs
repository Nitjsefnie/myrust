// Copyright (c) 1999, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_parse.cc (do_command, dispatch_command).

//! Reads commands, answers those that need no statement, and hands the others to the `Dispatcher`.

use crate::Server;
use crate::auth::acl_authenticate;
use crate::connection::set_protocol_dependent_variables;
use errors::*;
use protocol::mysql_com::*;
use protocol::{ComData, NetErrorState, Protocol, ProtocolType, StmtExecute, parse_packet};
use session::security_ctx::SUPER_ACL;
use session::status_vars::{GLOBAL_STATUS, com_index};
use session::thd_manager::THD_MANAGER;
use session::{
    EnumServerCommand as Com, GLOBAL, KilledState, SERVER_STATUS_AUTOCOMMIT, SERVER_STATUS_CLEAR_SET, SecurityContext,
    Severity, Thd, my_micro_time, next_query_id,
};
use sql::query_logger::{general_log_print, general_log_write, log_slow_statement};
use std::sync::LazyLock;
use std::sync::atomic::Ordering::Relaxed;

/// `server_start_time`, in microseconds since 1970.
static SERVER_START_TIME: LazyLock<u64> = LazyLock::new(my_micro_time);

/// `do_command`: one command. Returns `true` when the connection has to end.
pub fn do_command(thd: &mut Thd, protocol: &mut Protocol, server: &Server) -> bool {
    LazyLock::force(&SERVER_START_TIME);
    thd.is_fatal_error = false;
    thd.da().reset_status();
    protocol.net.set_read_timeout(thd.variables.wait_timeout);
    protocol.net.new_transaction();
    thd.shared.server_idle.store(true, Relaxed);
    protocol.net.set_idle(true);
    let packet = protocol.net.read();
    protocol.net.set_idle(false);
    thd.shared.server_idle.store(false, Relaxed);
    let packet = match packet {
        Ok(packet) => packet,
        Err(e) => {
            let _ = e.report(thd);
            protocol.send_statement_status(thd);
            return true;
        }
    };
    let (command, body) = match packet.split_first() {
        Some((&byte, body)) => (Com::from_byte(byte), body),
        None => (Com::Sleep, &b""[..]),
    };
    let attributes = protocol.has_client_capability(CLIENT_QUERY_ATTRIBUTES);
    let data = parse_packet(command, body, attributes, |id| server.dispatcher.stmt_params(thd, id));
    let end = match data {
        Ok(data) => {
            protocol.net.set_read_timeout(thd.variables.net_read_timeout);
            dispatch_command(thd, protocol, server, command, data)
        }
        Err(_) => {
            // Not fatal: the next packet begins where it should.
            let _ = thd.my_error(ER_MALFORMED_PACKET, &[]);
            protocol.send_statement_status(thd);
            false
        }
    };
    protocol.net.recycle(packet);
    end
}

fn count_com(thd: &Thd, index: usize) {
    thd.shared.status.com[index].add(1);
}

/// `dispatch_command`. Returns `true` when the connection has to end.
pub(crate) fn dispatch_command(
    thd: &mut Thd,
    protocol: &mut Protocol,
    server: &Server,
    command: Com,
    data: ComData<'_>,
) -> bool {
    let sql = &server.dispatcher;
    thd.shared.set_command(command);
    thd.start_statement_psi(session::com_class(command), None);
    if thd.shared.killed() == KilledState::KillQuery {
        thd.shared.set_killed(KilledState::NotKilled);
    }
    thd.set_time();
    thd.query_id = next_query_id();
    THD_MANAGER.inc_thread_running();
    thd.begin_slow_log();
    if !command.skips_questions() {
        thd.shared.status.questions.add(1);
    }
    thd.server_status &= !SERVER_STATUS_CLEAR_SET;
    if matches!(
        command,
        Com::StmtPrepare | Com::StmtExecute | Com::StmtFetch | Com::StmtReset
    ) {
        thd.reset_for_next_command();
    }
    let mut end = false;
    let is_checked_later = matches!(
        command,
        Com::Query
            | Com::StmtClose
            | Com::StmtSendLongData
            | Com::Ping
            | Com::Quit
            | Com::StmtPrepare
            | Com::StmtExecute
    );
    if thd.security_ctx.password_expired && !is_checked_later {
        let _ = thd.my_error(ER_MUST_CHANGE_PASSWORD, &[]);
        protocol.send_statement_status(thd);
        thd.end_statement_psi();
        thd.shared.set_command(Com::Sleep);
        return false;
    }
    match data {
        ComData::InitDb(db) => {
            count_com(thd, const { com_index("change_db") });
            if sql.init_db(thd, db).is_ok() {
                let db = thd.db().cloned().unwrap_or_default();
                general_log_write(thd, command, &db);
                thd.my_ok(0, 0, b"");
            }
        }
        ComData::Query { query, parameters } => {
            // `alloc_query`: spaces and semicolons around the statement are not part of it.
            let query = trim_query(query);
            thd.set_query(Some(query.into()));
            if GLOBAL.log_raw.get() {
                general_log_write(thd, command, query);
            }
            end = sql.query(thd, protocol, query, &parameters);
        }
        ComData::FieldList { table_name, wild } => {
            let args = ["COM_FIELD_LIST".into(), "SHOW COLUMNS FROM statement".into()];
            thd.push_warning(Severity::Warning, ER_WARN_DEPRECATED_SYNTAX, &args);
            count_com(thd, const { com_index("show_fields") });
            general_log_print(thd, command, |_| [table_name, b" ", wild].concat());
            sql.field_list(thd, protocol, table_name, wild);
        }
        ComData::StmtPrepare(query) => {
            thd.set_query(Some(query.into()));
            sql.stmt_prepare(thd, protocol, query);
        }
        ComData::StmtExecute {
            stmt_id,
            open_cursor,
            parameters,
            has_new_types,
        } => {
            let execute = StmtExecute {
                stmt_id,
                open_cursor: open_cursor & !PARAMETER_COUNT_AVAILABLE,
                parameters: &parameters,
                has_new_types,
            };
            protocol.set_protocol_type(ProtocolType::Binary);
            sql.stmt_execute(thd, protocol, execute);
            protocol.set_protocol_type(ProtocolType::Text);
        }
        ComData::StmtFetch { stmt_id, num_rows } => {
            protocol.set_protocol_type(ProtocolType::Binary);
            sql.stmt_fetch(thd, protocol, stmt_id, num_rows);
            protocol.set_protocol_type(ProtocolType::Text);
        }
        ComData::StmtSendLongData {
            stmt_id,
            param_number,
            data,
        } => {
            thd.da().disable_status();
            sql.stmt_send_long_data(thd, stmt_id, param_number, data);
        }
        ComData::StmtClose(stmt_id) => {
            thd.da().disable_status();
            sql.stmt_close(thd, stmt_id);
        }
        ComData::StmtReset(stmt_id) => sql.stmt_reset(thd, stmt_id),
        ComData::SetOption(option) => {
            count_com(thd, const { com_index("set_option") });
            match option {
                0 => protocol.add_client_capability(CLIENT_MULTI_STATEMENTS),
                1 => protocol.remove_client_capability(CLIENT_MULTI_STATEMENTS),
                _ => {
                    let _ = thd.my_error(ER_UNKNOWN_COM_ERROR, &[]);
                }
            }
            thd.my_eof();
        }
        ComData::Other(packet) => end = other_command(thd, protocol, server, command, packet),
    }
    // A killed statement that has not said so itself.
    if thd.shared.killed() != KilledState::NotKilled && !thd.da().is_set() {
        let _ = thd.check_killed();
    }
    thd.update_slow_query_status();
    protocol.send_statement_status(thd);
    thd.end_statement_psi();
    log_slow_statement(thd);
    if binlog::binlog::is_aborting() {
        std::process::abort();
    }
    thd.set_query(None);
    thd.shared.set_command(Com::Sleep);
    thd.leave_stage();
    THD_MANAGER.dec_thread_running();
    end
}

/// The start of `alloc_query`, and the end without spaces and semicolons.
fn trim_query(query: &[u8]) -> &[u8] {
    let space = |c: &u8| c.is_ascii_whitespace() || *c == 0x0B;
    let start = query.iter().position(|c| !space(c)).unwrap_or(query.len());
    let end = query.iter().rposition(|c| !space(c) && *c != b';').map_or(0, |i| i + 1);
    &query[start..end.max(start)]
}

fn other_command(thd: &mut Thd, protocol: &mut Protocol, server: &Server, command: Com, packet: &[u8]) -> bool {
    match command {
        Com::Quit => {
            general_log_write(thd, command, b"");
            protocol.net.error = NetErrorState::Unset;
            thd.da().disable_status();
            return true;
        }
        Com::Ping => thd.my_ok(0, 0, b""),
        Com::Statistics => {
            general_log_write(thd, command, b"");
            count_com(thd, const { com_index("show_status") });
            let text = statistics(thd);
            let sent = protocol.net.write(text.as_bytes()).and_then(|()| protocol.net.flush());
            match sent {
                Ok(()) => thd.da().disable_status(),
                Err(e) => drop(e.report(thd)),
            }
        }
        Com::ResetConnection => {
            cleanup_connection(thd, protocol, server);
            thd.my_ok(0, 0, b"");
        }
        Com::Debug => {
            if thd.security_ctx.check_access(SUPER_ACL) {
                general_log_write(thd, command, b"");
                thd.my_eof();
            } else {
                let _ = thd.my_error(ER_SPECIFIC_ACCESS_DENIED_ERROR, &["SUPER".into()]);
            }
        }
        Com::ChangeUser => {
            cleanup_connection(thd, protocol, server);
            let SecurityContext { host, ip, .. } = thd.security_ctx.clone();
            let now = SecurityContext {
                host,
                ip,
                ..SecurityContext::nobody()
            };
            let (before, db) = (std::mem::replace(&mut thd.security_ctx, now), thd.db().cloned());
            thd.set_db(None);
            if acl_authenticate(thd, protocol, server, Some(packet)).is_err() {
                let password_used = thd.security_ctx.password_used;
                thd.security_ctx = before;
                thd.publish_security_ctx();
                thd.set_db(db);
                let used = text_in(if password_used { ER_YES } else { ER_NO }, thd.message_language);
                let (user, host) = (thd.security_ctx.user.clone(), thd.security_ctx.host_or_ip().to_vec());
                // The client is told of the first error, why it was refused.
                let args = [(&user).into(), (&host).into(), used.into()];
                let _ = thd.my_error(ER_ACCESS_DENIED_CHANGE_USER_ERROR, &args);
                thd.shared.set_killed(KilledState::KillConnection);
                return true;
            }
        }
        Com::BinlogDump | Com::BinlogDumpGtid | Com::RegisterSlave | Com::Clone => {
            return server.dispatcher.other(thd, protocol, command, packet);
        }
        _ => {
            let _ = thd.my_error(ER_UNKNOWN_COM_ERROR, &[]);
        }
    }
    false
}

/// `THD::cleanup_connection`: the session is as new, with the user it has.
fn cleanup_connection(thd: &mut Thd, protocol: &Protocol, server: &Server) {
    THD_MANAGER.add_to_finished(&thd.shared.status);
    server.dispatcher.cleanup(thd);
    thd.shared.set_killed(KilledState::NotKilled);
    thd.init_variables();
    thd.variables.pseudo_thread_id = thd.shared.thread_id;
    thd.user_time = 0;
    thd.first_successful_insert_id_in_prev_stmt = 0;
    thd.forced_insert_id = 0;
    thd.trans_reset_one_shot_chistics();
    thd.server_status = SERVER_STATUS_AUTOCOMMIT;
    set_protocol_dependent_variables(thd, protocol);
    thd.da().reset_status();
    thd.da().reset_conditions();
}

/// COM_STATISTICS
fn statistics(thd: &Thd) -> String {
    let sum = THD_MANAGER.sum_of_all_status();
    let uptime = thd.start_utime.saturating_sub(*SERVER_START_TIME) / 1_000_000;
    let queries = thd.query_id;
    let per_second1000 = (queries * 1000).checked_div(uptime).unwrap_or(0);
    format!(
        "Uptime: {uptime}  Threads: {}  Questions: {queries}  Slow queries: {}  Opens: {}  Flush tables: {}  \
         Open tables: {}  Queries per second avg: {}.{:03}",
        THD_MANAGER.get_thd_count(),
        sum.long_query_count.get(),
        sum.opened_tables.get(),
        GLOBAL_STATUS.refresh_version.get(),
        // The table cache is `sql`'s.
        0,
        per_second1000 / 1000,
        per_second1000 % 1000,
    )
}
