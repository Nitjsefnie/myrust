// Copyright (c) 1999, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_parse.cc (COM_QUERY of dispatch_command, dispatch_sql_command, mysql_execute_command).

//! Runs the statements of a COM_QUERY one after the other.

use crate::auth::precheck;
use crate::decide_logging_format::is_ddl_gtid_compatible;
use crate::mdl::MdlContext;
use crate::opt_explain::{self, Format, SqlCmdExplain};
use crate::rpl_replica::passes_filters;
use crate::sql_rewrite::{Consumer, rewrite_query};
use crate::sql_select::MakeCmd;
use crate::{
    Sql, global_read_lock, lock_tables, set_var, sql_admin, sql_cmd_ddl, sql_db, sql_delete, sql_insert, sql_load,
    sql_prepare, sql_reload, sql_select, sql_show, sql_table, sql_update, statement_log, transaction,
};
use crate::{events, query_logger, sp, sql_component, sql_get_diagnostics, sql_handler, sql_signal, sql_trigger};
use binlog::rpl_gtid_state::{GtidStatementStatus, gtid_pre_statement_checks, gtid_reacquire_ownership_if_anonymous};
use binlog_event::gtid::GtidSpecification;
use errors::{
    ER_CANT_DO_IMPLICIT_COMMIT_IN_TRX_WHEN_GTID_NEXT_IS_SET, ER_CANT_EXECUTE_IN_READ_ONLY_TRANSACTION,
    ER_MUST_CHANGE_PASSWORD, ER_NOT_SUPPORTED_YET, ER_PLUGGABLE_PROTOCOL_COMMAND_NOT_SUPPORTED,
};
use item::UserLocks;
use item::item_func_var::UserVars;
use item::item_udf_func::find_udf;
use parser::EnumSpType;
use parser::{
    AlterInstance, ExplainFormatType, Explainable, Parsed, ParserOptions, PtExplain, PtShow, Statement, XaCommand,
};
use protocol::mysql_com::CLIENT_MULTI_STATEMENTS;
use protocol::{Dispatcher, Net, Protocol, PsParam, StmtExecute, StmtParam};
use query::{ParamValue, parse_sql, parser_options};
use session::query_options::OPTION_TABLE_LOCK;
use session::{
    EnumServerCommand, KilledState, Reported, SERVER_MORE_RESULTS_EXISTS, Sqlcom, Thd, ThreadType, next_query_id,
};
use std::sync::Arc;

/// A statement on its way: MySQL finds all of it through `thd`.
pub struct Command<'a> {
    pub thd: &'a mut Thd,
    pub protocol: &'a mut Protocol,
    /// The text without version comments, in which `Pos::cpp` counts.
    pub text: Arc<[u8]>,
    /// Where each `?` stands.
    pub param_list: Vec<u32>,
    /// What EXECUTE gives them.
    pub params: Vec<ParamValue>,
    /// PREPARE: the statement is only resolved; with a number, the client is told of it.
    pub only_prepare: Option<Option<u32>>,
}

/// The parameters of a statement: where each `?` stands, and what EXECUTE gives them
#[derive(Default)]
pub struct Params {
    pub list: Vec<u32>,
    pub values: Vec<ParamValue>,
}

impl Dispatcher for Sql {
    fn query(&self, thd: &mut Thd, protocol: &mut Protocol, query: &[u8], _: &[PsParam<'_>]) -> bool {
        let mut rest = query;
        loop {
            // Its error is in the diagnostics area, where the answer is made from.
            // The stack of the session is measured from here.
            session::stack_overrun(0);
            let next = dispatch_sql_command(thd, protocol, rest);
            let Some(next) = next.filter(|_| thd.shared.killed() == KilledState::NotKilled && !thd.da().is_error())
            else {
                return false;
            };
            thd.update_slow_query_status();
            protocol.send_statement_status(thd);
            thd.end_statement_psi();
            query_logger::log_slow_statement(thd);
            thd.begin_slow_log();
            rest = &rest[next..];
            let space = |c: &u8| c.is_ascii_whitespace() || *c == 0x0B;
            rest = &rest[rest.iter().position(|c| !space(c)).unwrap_or(rest.len())..];
            thd.query_id = next_query_id();
            thd.start_statement_psi(session::com_class(EnumServerCommand::Query), None);
            thd.set_query(Some(rest.into()));
            thd.shared.status.questions.add(1);
            thd.set_time();
        }
    }

    fn init_db(&self, thd: &mut Thd, db: &[u8]) -> Result<(), Reported> {
        let changed = sql_db::mysql_change_db(thd, db, false);
        MdlContext::release_statement_locks(thd);
        changed
    }

    fn stmt_params(&self, thd: &mut Thd, stmt_id: u32) -> Option<Vec<StmtParam>> {
        sql_prepare::stmt_params(thd, stmt_id)
    }

    fn stmt_prepare(&self, thd: &mut Thd, protocol: &mut Protocol, query: &[u8]) {
        sql_prepare::stmt_prepare(thd, protocol, query);
    }

    fn stmt_execute(&self, thd: &mut Thd, protocol: &mut Protocol, execute: StmtExecute<'_>) {
        sql_prepare::stmt_execute(thd, protocol, execute);
    }

    fn stmt_fetch(&self, thd: &mut Thd, protocol: &mut Protocol, stmt_id: u32, num_rows: u32) {
        sql_prepare::stmt_fetch(thd, protocol, stmt_id, num_rows);
    }

    fn stmt_send_long_data(&self, thd: &mut Thd, stmt_id: u32, param_number: u16, data: &[u8]) {
        sql_prepare::stmt_send_long_data(thd, stmt_id, param_number, data);
    }

    fn stmt_close(&self, thd: &mut Thd, stmt_id: u32) {
        sql_prepare::stmt_close(thd, stmt_id);
    }

    fn stmt_reset(&self, thd: &mut Thd, stmt_id: u32) {
        sql_prepare::stmt_reset(thd, stmt_id);
    }

    fn other(&self, thd: &mut Thd, protocol: &mut Protocol, command: EnumServerCommand, packet: &[u8]) -> bool {
        match crate::rpl_replica::replication(thd) {
            Ok(replication) => replication.other(thd, protocol, command, packet),
            Err(_) => false,
        }
    }

    fn cleanup(&self, thd: &mut Thd) {
        sql_prepare::clear(thd);
        lock_tables::unlock_locked_tables(thd);
        sql_handler::mysql_ha_cleanup(thd);
        thd.slot::<UserVars>().clear();
        thd.slot::<UserLocks>().release_all();
        sql_table::close_temporary_tables(thd);
        // `THD::cleanup`, `ha_close_connection`
        let _ = transaction::trans_rollback_implicit(thd);
        crate::xa::close(thd);
        handler::ha_close_connection(thd);
        binlog::session_log::close_connection(thd);
        // The locks are given back when the context goes.
        thd.take_slot::<MdlContext>();
    }
}

/// `dd::execute_query`: a statement of the server itself, whose answer nobody reads
pub fn execute_query(thd: &mut Thd, text: &str) -> Result<(), Reported> {
    execute_query_bytes(thd, text.as_bytes())
}

/// The same with a text in `character_set_client`
pub fn execute_query_bytes(thd: &mut Thd, text: &[u8]) -> Result<(), Reported> {
    let mut protocol = Protocol::new(Net::new(None, thd.shared.clone()));
    thd.set_query(Some(text.into()));
    dispatch_sql_command(thd, &mut protocol, text);
    thd.check_error()
}

/// `dispatch_sql_command`: runs the first statement of the text. Gives the place of the next one, if there is one.
fn dispatch_sql_command(thd: &mut Thd, protocol: &mut Protocol, text: &[u8]) -> Option<usize> {
    thd.reset_for_next_command();
    let options = ParserOptions {
        multi_statements: protocol.has_client_capability(CLIENT_MULTI_STATEMENTS),
        digest: wants_digest(thd),
        ..parser_options(thd).ok()?
    };
    let Ok((parsed, keep_conditions)) = parse_sql(thd, text, &options) else {
        // Nobody knows whether there is a password in it. Who looks for broken statements needs the text.
        if let Some(text) = thd.query().cloned() {
            thd.set_query_for_display(&text);
        }
        thd.refine_statement_psi(session::sql_class(None));
        return None;
    };
    set_digest(thd, &parsed);
    thd.refine_statement_psi(session::sql_class(sql_command(&parsed.statement)));
    let next = parsed.next_statement;
    if let Some(next) = next {
        // Without the semicolon.
        thd.set_query(Some(Arc::from(&text[..next - 1])));
        thd.server_status |= SERVER_MORE_RESULTS_EXISTS;
    }
    thd.rewritten_query = text_for_display(thd, &parsed);
    if let Some(text) = thd.rewritten_query.as_ref().or(thd.query()).cloned() {
        thd.set_query_for_display(&text);
        if !session::GLOBAL.log_raw.get() {
            query_logger::general_log_write(thd, EnumServerCommand::Query, &text);
        }
    }
    // Its error is reported.
    let _ = mysql_execute_command(thd, protocol, text, parsed, keep_conditions, Vec::new());
    next
}

/// EXPLAIN; with `only_prepare` the statement that it is about is only resolved.
pub fn explain_statement(command: Command, explain: PtExplain) -> Result<(), Reported> {
    let options = explain.options;
    let kind = options
        .explain_format_type
        .unwrap_or(match command.thd.variables.explain_format {
            // `traditional_strict` has the number 1.
            0 | 1 if !options.is_analyze => ExplainFormatType::Traditional,
            3 => ExplainFormatType::Json,
            _ => ExplainFormatType::Tree,
        });
    let format = Format {
        kind,
        is_analyze: options.is_analyze,
        into: options.explain_into_variable_name.map(|name| name.as_bytes().into()),
    };
    let refused = |thd: &mut Thd, what: &str| Err(thd.my_error(ER_NOT_SUPPORTED_YET, &[what.into()]));
    match explain.explainable {
        Explainable::Statement(inner) => match command_of(*inner) {
            Ok((sqlcom, make_cmd)) if sqlcom != Sqlcom::Do => {
                let explained: MakeCmd = Box::new(move |r| {
                    r.lex.is_explain = true;
                    Ok(Box::new(SqlCmdExplain {
                        cmd: make_cmd(r)?,
                        format,
                    }))
                });
                explain_in_schema(command, explain.schema_name_for_explain.as_deref(), |command| {
                    sql_select::execute(command, sqlcom, explained)
                })
            }
            _ => refused(command.thd, "EXPLAIN of this statement"),
        },
        Explainable::ForConnection { thread_id } => opt_explain::explain_other(command.thd, thread_id),
    }
}

/// `mysql_rewrite_query`: what is shown in place of a statement with a password
pub fn text_for_display(thd: &Thd, parsed: &Parsed) -> Option<Arc<[u8]>> {
    let rewritten = parsed
        .contains_plaintext_password
        .then(|| rewrite_query(thd, &parsed.statement, Consumer::TextLog));
    rewritten.flatten().map(Arc::from)
}

/// How long a digest may be, if somebody wants one of this statement
pub fn wants_digest(thd: &mut Thd) -> Option<usize> {
    let wanted = thd.statement_psi_locker().is_some_and(|locker| locker.wants_digest());
    wanted.then(|| session::GLOBAL.max_digest_length.get() as usize)
}

/// The digest of the statement before: most often the next one has the same.
#[derive(Default)]
struct LastDigest(Option<Arc<psi::Digest>>);

impl session::Slot for LastDigest {}

/// What `digest_end` hands over
pub fn digest_of(thd: &mut Thd, parsed: &Parsed) -> Option<Arc<psi::Digest>> {
    let cs = thd.variables.character_set_client.0.into();
    let tokens = parsed.digest.as_ref()?.bytes();
    let last = &mut thd.slot::<LastDigest>().0;
    if let Some(last) = last
        && last.tokens == tokens
        && last.cs == cs
    {
        return Some(last.clone());
    }
    let tokens = tokens.to_vec();
    let digest = Arc::new(psi::Digest { tokens, cs });
    *last = Some(digest.clone());
    Some(digest)
}

/// `mysql_digest_end`
pub fn set_digest(thd: &mut Thd, parsed: &Parsed) -> Option<Arc<psi::Digest>> {
    let digest = digest_of(thd, parsed)?;
    thd.statement_psi_locker()?.set_digest(digest.clone());
    Some(digest)
}

/// What an account with an expired password may still do
fn changes_password(statement: &Statement) -> bool {
    match statement {
        Statement::AlterUser(_) => true,
        Statement::Set(set) => matches!(set.list, parser::PtStartOptionValueList::Password(_)),
        _ => false,
    }
}

/// `mysql_execute_command`
pub fn mysql_execute_command(
    thd: &mut Thd,
    protocol: &mut Protocol,
    text: &[u8],
    parsed: Parsed,
    keep_conditions: bool,
    params: Vec<ParamValue>,
) -> Result<(), Reported> {
    if !thd.security_ctx.active_roles.is_empty()
        && let Some(acl) = ::auth::acl_read()
    {
        // What was granted to a role since counts from now on.
        ::auth::checkout_access_maps(&acl, &mut thd.security_ctx);
    }
    if thd.security_ctx.password_expired && !changes_password(&parsed.statement) {
        return Err(thd.my_error(ER_MUST_CHANGE_PASSWORD, &[]));
    }
    // `CREATE` of a stored program keeps the text with its comments, too.
    let cpp: Arc<[u8]> = parsed.cpp.text(text).into();
    if let Statement::CreateRoutine(_) | Statement::CreateTrigger(_) | Statement::Event(_) = &parsed.statement {
        return create_program(thd, text, cpp, parsed.statement, keep_conditions);
    }
    let command = Command {
        thd,
        protocol,
        text: cpp,
        param_list: parsed.param_list,
        params,
        only_prepare: None,
    };
    execute_command(command, parsed.statement, keep_conditions)
}

fn create_program(
    thd: &mut Thd,
    raw: &[u8],
    text: Arc<[u8]>,
    statement: Statement,
    keep_conditions: bool,
) -> Result<(), Reported> {
    if begin_statement(thd, &statement, keep_conditions)?.is_none() {
        return Ok(());
    }
    let plan = statement_log::plan(thd, &statement);
    let result = match statement {
        Statement::CreateRoutine(create) => sp::create_routine(thd, raw, text, *create),
        Statement::CreateTrigger(create) => sql_trigger::create_trigger(thd, raw, text, *create),
        Statement::Event(event) => events::create_or_alter_event(thd, raw, text, *event),
        _ => unreachable!("the caller looked"),
    };
    let result = result.and_then(|()| statement_log::write(thd, plan));
    let result = transaction::statement_ends(thd, result);
    thd.cleanup_after_query();
    transaction::after_statement(thd, true, result)
}

/// The start of `mysql_execute_command`. Tells whether the statement commits what it meets; `None` when it is not to run, since its transaction has been
/// here already.
fn begin_statement(thd: &mut Thd, statement: &Statement, keep_conditions: bool) -> Result<Option<bool>, Reported> {
    thd.da().reset_status();
    // `DA_KEEP_DIAGNOSTICS`: these show the conditions of the statement before.
    let shows_conditions = match statement {
        Statement::Show(show) => matches!(
            **show,
            PtShow::Warnings { .. } | PtShow::Errors { .. } | PtShow::CountWarnings | PtShow::CountErrors
        ),
        Statement::Signal(signal) => signal.is_resignal,
        Statement::GetDiagnostics(_) => true,
        _ => false,
    };
    if !keep_conditions && !shows_conditions {
        thd.da().reset_conditions();
    }
    let sql_command = sql_command(statement);
    if let Some(place) = sql_command.and_then(Sqlcom::com_index) {
        thd.shared.status.com[place].add(1);
    }
    thd.sql_command = sql_command.unwrap_or_default();
    if let Sqlcom::AlterTable
    | Sqlcom::CreateIndex
    | Sqlcom::DropIndex
    | Sqlcom::Analyze
    | Sqlcom::Check
    | Sqlcom::Optimize
    | Sqlcom::Repair = thd.sql_command
    {
        thd.enable_slow_log &= session::GLOBAL.log_slow_admin_statements.get();
    }
    transaction::check_transactional_ddl(thd, statement)?;
    is_ddl_gtid_compatible(thd, statement)?;
    let causes_implicit_commit = thd.in_sub_stmt == 0 && transaction::stmt_causes_implicit_commit(statement);
    if thd.system_thread == ThreadType::SlaveSql && !passes_filters(thd, statement)? {
        return Ok(None);
    }
    if !thd.gtid_next.is_automatic() && !gtid_allows(thd, statement, causes_implicit_commit)? {
        thd.my_ok(0, 0, b"");
        if transaction::ends_gtid(thd, causes_implicit_commit) {
            binlog::session_log::gtid_end_transaction(thd)?;
        }
        return Ok(None);
    }
    if causes_implicit_commit {
        transaction::trans_check_state(thd)?;
        transaction::trans_commit_implicit(thd)?;
        MdlContext::release_transactional_locks(thd);
    }
    if thd.tx_read_only && transaction::is_disallowed_in_ro_trans(statement) {
        return Err(thd.my_error(ER_CANT_EXECUTE_IN_READ_ONLY_TRANSACTION, &[]));
    }
    if !thd.is_classic_protocol && !thd.sql_command.allows_protocol_plugin() {
        return Err(thd.my_error(ER_PLUGGABLE_PROTOCOL_COMMAND_NOT_SUPPORTED, &[]));
    }
    transaction::begin_of_create_table(thd, statement)?;
    Ok(Some(causes_implicit_commit))
}

/// `gtid_pre_statement_checks`, of a session that has said what its next transaction is. `false`: the statement is passed over.
fn gtid_allows(thd: &mut Thd, statement: &Statement, causes_implicit_commit: bool) -> Result<bool, Reported> {
    let begins = matches!(statement, Statement::Begin { .. });
    let assigned = matches!(thd.gtid_next, GtidSpecification::Assigned(_));
    if (begins || causes_implicit_commit) && assigned && thd.in_active_multi_stmt_transaction() {
        return Err(thd.my_error(ER_CANT_DO_IMPLICIT_COMMIT_IN_TRX_WHEN_GTID_NEXT_IS_SET, &[]));
    }
    // `is_stmt_innocent`. shortcut: a query that locks rows or calls a function is taken for one that changes nothing.
    let innocent = matches!(
        statement,
        Statement::Commit { .. }
            | Statement::Rollback { .. }
            | Statement::Set(_)
            | Statement::SetRole { .. }
            | Statement::Select(_)
            | Statement::Do(_)
            | Statement::Show(_)
            | Statement::Empty
            | Statement::ChangeDb { .. }
    );
    if begins || innocent || thd.in_sub_stmt != 0 {
        return Ok(true);
    }
    if gtid_pre_statement_checks(thd)? == GtidStatementStatus::Skip {
        return Ok(false);
    }
    gtid_reacquire_ownership_if_anonymous(thd)?;
    Ok(true)
}

/// `EXPLAIN ... FOR DATABASE x`: the names of the statement are those of another database.
fn explain_in_schema(
    command: Command,
    schema: Option<&[u8]>,
    explain: impl FnOnce(Command) -> Result<(), Reported>,
) -> Result<(), Reported> {
    let Some(schema) = schema else {
        return explain(command);
    };
    let thd = command.thd;
    let saved = thd.db().map(|db| db.to_vec());
    sql_db::mysql_change_db(thd, schema, false)?;
    let result = explain(Command {
        thd: &mut *thd,
        ..command
    });
    let back = sql_db::mysql_change_db(thd, &saved.unwrap_or_default(), true);
    result.and(back)
}

/// `mysql_execute_command` of a statement of the client or of a stored program.
pub(crate) fn execute_command(command: Command, statement: Statement, keep_conditions: bool) -> Result<(), Reported> {
    let thd = command.thd;
    let outer_command = thd.sql_command;
    let Some(causes_implicit_commit) = begin_statement(thd, &statement, keep_conditions)? else {
        return Ok(());
    };
    sql_handler::before_statement(thd, &statement);
    let plan = statement_log::plan(thd, &statement);
    let command = Command {
        thd: &mut *thd,
        ..command
    };
    let result = match statement {
        Statement::Empty => {
            command.thd.my_ok(0, 0, b"");
            Ok(())
        }
        statement @ (Statement::Select(_)
        | Statement::Do(_)
        | Statement::Insert(_)
        | Statement::Update(_)
        | Statement::Delete(_)) => match command_of(statement) {
            Ok((sqlcom, make_cmd)) => sql_select::execute(command, sqlcom, make_cmd),
            Err(_) => unreachable!("they work on rows"),
        },
        Statement::Prepare {
            prepared_stmt_name,
            code,
        } => sql_prepare::sql_prepare(command, &prepared_stmt_name, code),
        Statement::Execute {
            prepared_stmt_name,
            params,
        } => sql_prepare::sql_execute(command, &prepared_stmt_name, &params),
        Statement::DeallocatePrepare { prepared_stmt_name } => {
            sql_prepare::sql_deallocate(command, &prepared_stmt_name)
        }
        Statement::Explain(explain) => explain_statement(command, *explain),
        Statement::ChecksumTable { tables, flags } => sql_table::checksum_table(command, &tables, flags),
        Statement::Set(set) => set_var::execute(command, *set),
        Statement::Show(show) => sql_show::execute(command, *show),
        Statement::Begin { start_transaction_opt } => {
            transaction::trans_begin(command.thd, start_transaction_opt).map(|()| command.thd.my_ok(0, 0, b""))
        }
        Statement::Commit { tx_chain, tx_release } => {
            transaction::commit_or_rollback(command.thd, false, tx_chain, tx_release)
        }
        Statement::Rollback { tx_chain, tx_release } => {
            transaction::commit_or_rollback(command.thd, true, tx_chain, tx_release)
        }
        Statement::Xa(xa) => crate::xa::execute(command, xa),
        Statement::Savepoint(name) => savepoint(command.thd, &name, transaction::trans_savepoint),
        Statement::RollbackToSavepoint(name) => savepoint(command.thd, &name, transaction::trans_rollback_to_savepoint),
        Statement::ReleaseSavepoint(name) => savepoint(command.thd, &name, transaction::trans_release_savepoint),
        Statement::LoadTable(tree) => {
            sql_select::execute(command, Sqlcom::Load, Box::new(|r| sql_load::make_cmd(r, *tree)))
        }
        Statement::LockTables(tables) => {
            transaction::commit_before_lock_tables(command.thd).and_then(|()| lock_tables::execute(command, tables))
        }
        Statement::AlterInstance(AlterInstance::ReloadTls {
            channel_name,
            rollback_on_error,
        }) => sql_reload::reload_tls(command.thd, &channel_name, rollback_on_error),
        Statement::InstallComponent { urns, set_elements } => {
            sql_component::install_component(command, &urns, set_elements)
        }
        Statement::UninstallComponent { urns } => sql_component::uninstall_component(command.thd, &urns),
        Statement::InstallPlugin { name, ident } => sql_component::install_plugin(command.thd, &name, &ident),
        Statement::UninstallPlugin { name } => sql_component::uninstall_plugin(command.thd, &name),
        Statement::LockInstance => global_read_lock::lock_instance(command.thd),
        Statement::UnlockInstance => global_read_lock::unlock_instance(command.thd),
        Statement::UnlockTables => {
            let committed = match command.thd.variables.option_bits & OPTION_TABLE_LOCK {
                0 => Ok(()),
                _ => transaction::commit_before_lock_tables(command.thd),
            };
            committed.and_then(|()| lock_tables::unlock(command))
        }
        Statement::AlterTable(stmt) if matches!(&stmt.actions, parser::AlterTableActions::Standalone(a) if sql_admin::is_partition_admin(a)) =>
        {
            let parser::AlterTableActions::Standalone(action) = stmt.actions else {
                unreachable!("just seen")
            };
            sql_admin::execute_on_partitions(command, stmt.table_name, *action)
        }
        ddl if sql_cmd_ddl::sql_command(&ddl).is_some() => {
            let allowed = lock_tables::check_dd_tables(command.thd, &ddl);
            let closed = allowed.and_then(|()| lock_tables::before_ddl(command.thd, &ddl));
            closed.and_then(|closed| {
                let renamed = match &ddl {
                    Statement::RenameTable(pairs) => pairs.clone(),
                    _ => Vec::new(),
                };
                let params = Params {
                    list: command.param_list,
                    values: command.params,
                };
                let done = sql_cmd_ddl::execute(command.thd, &command.text, ddl, params);
                lock_tables::reopen(command.thd, closed, &renamed);
                done
            })
        }
        admin if sql_admin::sql_command(&admin).is_some() => sql_admin::execute(command, admin),
        accounts if crate::auth::sql_command(&accounts).is_some() => crate::auth::execute(command, accounts),
        Statement::CreateSrs(stmt) => crate::sql_cmd_srs::create(command.thd, &stmt),
        Statement::DropSrs { if_exists, srid } => crate::sql_cmd_srs::drop(command.thd, srid, if_exists),
        admin if sql_reload::is_reload(&admin) => sql_reload::execute(command, admin),
        Statement::Call {
            proc_name,
            opt_expr_list,
        } => sp::call(command, &proc_name, opt_expr_list),
        Statement::AlterRoutine(alter) => sp::alter_routine(command.thd, &alter),
        Statement::DropRoutine {
            type_,
            drop_if_exists,
            name,
        } => sp::drop_routine(command.thd, type_, drop_if_exists, &name),
        Statement::DropTrigger { drop_if_exists, name } => {
            sql_trigger::drop_trigger(command.thd, drop_if_exists, &name)
        }
        Statement::DropEvent { drop_if_exists, name } => events::drop_event(command.thd, drop_if_exists, &name),
        Statement::Event(event) => {
            let text = command.text;
            events::create_or_alter_event(command.thd, &text.clone(), text, *event)
        }
        Statement::Handler(handler) => sql_handler::execute(command, *handler),
        replication @ (Statement::ChangeReplicationSource { .. }
        | Statement::ChangeReplicationFilter { .. }
        | Statement::StartReplica(_)
        | Statement::StopReplica { .. }) => {
            crate::rpl_replica::replication(command.thd).and_then(|r| r.execute(command, replication))
        }
        Statement::BinlogBase64Event { binlog_stmt_arg } => {
            crate::rpl_replica::replication(command.thd).and_then(|r| r.binlog_statement(command.thd, &binlog_stmt_arg))
        }
        Statement::Signal(signal) => sql_signal::execute(command, *signal),
        Statement::GetDiagnostics(get) => sql_get_diagnostics::execute(command, *get),
        Statement::Todo(what) => Err(command.thd.my_error(ER_NOT_SUPPORTED_YET, &[what.into()])),
        Statement::Partial(_) => unreachable!("only a part of a stored object is parsed so"),
        other => precheck::check_unported(command.thd, &other).and_then(|()| match other {
            Statement::CreateUdf(udf) if find_udf(&udf.name).is_some() => sp::udf_exists(command.thd, &udf),
            _ => Err(command.thd.my_error(ER_NOT_SUPPORTED_YET, &["this statement".into()])),
        }),
    };
    let result = result.and_then(|()| statement_log::write(thd, plan));
    let result = transaction::statement_ends(thd, result);
    thd.cleanup_after_query();
    if thd.in_sub_stmt != 0 {
        // The statement around it goes on.
        thd.sql_command = outer_command;
    }
    transaction::after_statement(thd, causes_implicit_commit, result)
}

fn savepoint(thd: &mut Thd, name: &[u8], run: fn(&mut Thd, &str) -> Result<(), Reported>) -> Result<(), Reported> {
    run(thd, &String::from_utf8_lossy(name))?;
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// The statements on rows: their command, and what takes their tree apart. Another statement comes back.
pub fn command_of(statement: Statement) -> Result<(Sqlcom, MakeCmd), Box<Statement>> {
    Ok(match statement {
        Statement::Select(tree) => (Sqlcom::Select, Box::new(|r| sql_select::make_cmd(r, *tree))),
        Statement::Do(tree) => (Sqlcom::Do, Box::new(|r| sql_select::make_cmd(r, *tree))),
        Statement::Insert(tree) => (
            sql_insert::sql_command(&tree),
            Box::new(|r| sql_insert::make_cmd(r, *tree)),
        ),
        Statement::Update(tree) => (
            sql_update::sql_command(&tree),
            Box::new(|r| sql_update::make_cmd(r, *tree)),
        ),
        Statement::Delete(tree) => (
            sql_delete::sql_command(&tree),
            Box::new(|r| sql_delete::make_cmd(r, *tree)),
        ),
        other => return Err(Box::new(other)),
    })
}

/// `lex->sql_command`; `None`: the parser does not say yet.
fn sql_command(statement: &Statement) -> Option<Sqlcom> {
    Some(match statement {
        Statement::Empty => Sqlcom::EmptyQuery,
        Statement::Select(_) => Sqlcom::Select,
        Statement::Do(_) => Sqlcom::Do,
        Statement::Handler(handler) => sql_handler::sql_command(handler),
        Statement::Insert(insert) => sql_insert::sql_command(insert),
        Statement::Update(update) => sql_update::sql_command(update),
        Statement::Delete(delete) => sql_delete::sql_command(delete),
        Statement::Prepare { .. } => Sqlcom::Prepare,
        Statement::Execute { .. } => Sqlcom::Execute,
        Statement::DeallocatePrepare { .. } => Sqlcom::DeallocatePrepare,
        Statement::LoadTable(_) => Sqlcom::Load,
        Statement::LockTables(_) => Sqlcom::LockTables,
        Statement::UnlockTables => Sqlcom::UnlockTables,
        Statement::InstallComponent { .. } => Sqlcom::InstallComponent,
        Statement::UninstallComponent { .. } => Sqlcom::UninstallComponent,
        Statement::InstallPlugin { .. } => Sqlcom::InstallPlugin,
        Statement::UninstallPlugin { .. } => Sqlcom::UninstallPlugin,
        Statement::LockInstance => Sqlcom::LockInstance,
        Statement::AlterInstance(_) => Sqlcom::AlterInstance,
        Statement::UnlockInstance => Sqlcom::UnlockInstance,
        Statement::Set(set) if matches!(set.list, parser::PtStartOptionValueList::Password(_)) => Sqlcom::SetPassword,
        Statement::Set(_) => Sqlcom::SetOption,
        Statement::Show(show) => sql_show::sql_command(show),
        Statement::Kill { .. } => Sqlcom::Kill,
        Statement::Shutdown => Sqlcom::Shutdown,
        Statement::Flush { .. } => Sqlcom::Flush,
        Statement::ResetPersist { .. } | Statement::Reset { .. } => Sqlcom::Reset,
        Statement::PurgeTo { .. } => Sqlcom::Purge,
        Statement::PurgeBefore(_) => Sqlcom::PurgeBefore,
        Statement::ChecksumTable { .. } => Sqlcom::Checksum,
        Statement::Call { .. } => Sqlcom::Call,
        Statement::CreateRoutine(create) => match create.type_ {
            EnumSpType::Function => Sqlcom::CreateSpfunction,
            _ => Sqlcom::CreateProcedure,
        },
        Statement::AlterRoutine(alter) => match alter.type_ {
            EnumSpType::Function => Sqlcom::AlterFunction,
            _ => Sqlcom::AlterProcedure,
        },
        Statement::DropRoutine { type_, .. } => match type_ {
            EnumSpType::Function => Sqlcom::DropFunction,
            _ => Sqlcom::DropProcedure,
        },
        Statement::CreateTrigger(_) => Sqlcom::CreateTrigger,
        Statement::DropTrigger { .. } => Sqlcom::DropTrigger,
        Statement::Event(event) if event.is_alter => Sqlcom::AlterEvent,
        Statement::Event(_) => Sqlcom::CreateEvent,
        Statement::DropEvent { .. } => Sqlcom::DropEvent,
        Statement::Signal(signal) if signal.is_resignal => Sqlcom::Resignal,
        Statement::Signal(_) => Sqlcom::Signal,
        Statement::GetDiagnostics(_) => Sqlcom::GetDiagnostics,
        Statement::Begin { .. } => Sqlcom::Begin,
        Statement::Commit { .. } => Sqlcom::Commit,
        Statement::Rollback { .. } => Sqlcom::Rollback,
        Statement::Savepoint(_) => Sqlcom::Savepoint,
        Statement::RollbackToSavepoint(_) => Sqlcom::RollbackToSavepoint,
        Statement::ReleaseSavepoint(_) => Sqlcom::ReleaseSavepoint,
        Statement::Xa(xa) => match xa {
            XaCommand::Start { .. } => Sqlcom::XaStart,
            XaCommand::End { .. } => Sqlcom::XaEnd,
            XaCommand::Prepare(_) => Sqlcom::XaPrepare,
            XaCommand::Commit { .. } => Sqlcom::XaCommit,
            XaCommand::Rollback(_) => Sqlcom::XaRollback,
            XaCommand::Recover { .. } => Sqlcom::XaRecover,
        },
        other => {
            return sql_cmd_ddl::sql_command(other)
                .or_else(|| crate::auth::sql_command(other))
                .or_else(|| sql_admin::sql_command(other));
        }
    })
}
