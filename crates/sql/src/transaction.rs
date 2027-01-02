// Copyright (c) 2008, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/transaction.cc, sql/handler.cc (ha_commit_trans, ha_rollback_trans), sql/sql_parse.cc
// (stmt_causes_implicit_commit, the end of mysql_execute_command).

//! Where transactions begin and end: BEGIN, COMMIT, ROLLBACK and savepoints, the end of each statement, and what DDL does to the
//! transaction it meets. What the engines do is `handler::transaction`.

use crate::decide_logging_format::KnownEngine;
use crate::lock::check_readonly;
use crate::lock_tables::unlock_locked_tables;
use crate::mdl::{MdlContext, MdlDuration, MdlRequest, MdlType, Namespace};
use crate::sql_base::tdc_remove_table;
use crate::table::TableName;
use crate::xa::{check_in_xa, note_rollback};
use binlog::{rpl_gtid_state, session_log};
use binlog_event::gtid::OwnedGtid;
use dd::DictionaryClient;
use errors::*;
use handler::*;
use parser::{Statement, TableType};
use session::query_options::{OPTION_BEGIN, OPTION_TABLE_LOCK};
use session::sys_vars_hooks::register_update;
use session::{
    CREATED_TEMP_TABLE, DROPPED_TEMP_TABLE, KilledState, Reported, SERVER_STATUS_IN_TRANS,
    SERVER_STATUS_IN_TRANS_READONLY, Severity, Slot, Sqlcom, Thd,
};

/// `MYSQL_START_TRANS_OPT_…`
const WITH_CONS_SNAPSHOT: u32 = 1;
const READ_ONLY: u32 = 2;
const READ_WRITE: u32 = 4;

/// Brings `SET autocommit = 1` what it does to a transaction. Once, at the start.
pub fn init() {
    register_update("pre_autocommit", |thd, _, _| {
        trans_commit_stmt(thd)?;
        trans_commit(thd)
    });
    crate::statement_log::init();
}

/// `m_unsafe_rollback_flags` of the transaction: a table without transactions was changed in it, and with the bits above that temporary tables were made
/// or dropped.
#[derive(Default)]
struct UnsafeRollback(u8);

const MODIFIED_NON_TRANS_TABLE: u8 = 4;

impl Slot for UnsafeRollback {}

/// `Transactional_ddl_context`: the table that CREATE TABLE ... START TRANSACTION has made in the transaction
#[derive(Default)]
struct TransactionalDdl(Option<TableName>);

impl Slot for TransactionalDdl {}

/// The table is made, and stays when the transaction does.
pub(crate) fn begin_transactional_ddl(thd: &mut Thd, table: TableName) {
    *thd.slot() = TransactionalDdl(Some(table));
}

/// Until such a transaction ends it takes only the rows of its table.
pub(crate) fn check_transactional_ddl(thd: &mut Thd, statement: &Statement) -> Result<(), Reported> {
    let allowed = matches!(
        statement,
        Statement::Commit { .. } | Statement::Rollback { .. } | Statement::BinlogBase64Event { .. } | Statement::Empty
    );
    if allowed || thd.slot::<TransactionalDdl>().0.is_none() {
        return Ok(());
    }
    let refused = thd.my_error(ER_STATEMENT_NOT_ALLOWED_AFTER_START_TRANSACTION, &[]);
    let _ = session_log::gtid_end_transaction(thd);
    Err(refused)
}

/// CREATE TABLE ... START TRANSACTION begins the transaction, unless the events that it stands among have done so.
pub(crate) fn begin_of_create_table(thd: &mut Thd, statement: &Statement) -> Result<(), Reported> {
    let begins = matches!(statement, Statement::CreateTable(create) if create.is_transactional());
    if !begins || thd.is_slave_thread() || thd.is_binlog_applier() {
        return Ok(());
    }
    trans_begin(thd, READ_WRITE)
}

/// `trans_check_state`
pub(crate) fn trans_check_state(thd: &mut Thd) -> Result<(), Reported> {
    if thd.in_sub_stmt != 0 {
        return Err(thd.my_error(ER_COMMIT_NOT_ALLOWED_IN_SF_OR_TRG, &[]));
    }
    check_in_xa(thd)
}

/// The end of an XA transaction, or of what is left of one: as COMMIT or ROLLBACK end others
pub(crate) fn commit_or_rollback_of_xa(thd: &mut Thd, commits: bool) -> Result<(), Reported> {
    if commits {
        return trans_commit(thd);
    }
    trans_rollback_implicit(thd)
}

fn leave_transaction(thd: &mut Thd) {
    thd.variables.option_bits &= !OPTION_BEGIN;
    *thd.slot() = UnsafeRollback(0);
}

/// `ha_commit_trans`: the statement, or with `all` the transaction, stays. If it cannot, it is gone.
fn ha_commit_trans(thd: &mut Thd, all: bool) -> Result<(), Reported> {
    if thd.in_sub_stmt != 0 {
        return if all { trans_check_state(thd) } else { Ok(()) };
    }
    let trx = thd.slot::<TransactionCtx>();
    let is_real_trans = all || !trx.is_active(true);
    let mut result = Ok(());
    let mut lock = None;
    let changed = trx.rw_ha_count(all);
    let logs = session_log::logs(thd);
    // What only the log has to write changes no table that others see.
    if changed > usize::from(logs) && is_real_trans && !thd.ignore_global_read_lock {
        // `FLUSH TABLES WITH READ LOCK` keeps commits off.
        let ix = MdlType::IntentionExclusive;
        let request = MdlRequest::new(Namespace::Commit, "", "", ix, MdlDuration::Explicit);
        result = MdlContext::acquire_lock(thd, &request);
        if result.is_ok() {
            lock = Some(request.key);
            result = check_readonly(thd);
        }
    }
    let gtid_ends_here = is_real_trans && !rpl_gtid_state::ends_in_log(thd);
    if gtid_ends_here && result.is_ok() {
        result = rpl_gtid_state::save_owned_gtid(thd);
    }
    let result = result.and_then(|()| match logs {
        true => {
            // The log and an engine: the number tells after a crash whether the transaction is in the log.
            let in_engines = thd.slot::<TransactionCtx>().rw_ha_count(all) > 1 || DictionaryClient::is_prepared(thd);
            let xid = (is_real_trans && in_engines).then_some(thd.query_id);
            if xid.is_some() {
                ha_prepare_low(thd, all)?;
            }
            session_log::commit(thd, all, xid, |thd| {
                ha_commit_low(thd, all)?;
                if is_real_trans {
                    DictionaryClient::end_prepared(thd, true)?;
                }
                Ok(())
            })
        }
        false => ha_commit_low(thd, all),
    });
    if result.is_err() {
        let _ = ha_rollback_trans(thd, all);
    }
    if let Some(key) = lock {
        MdlContext::release_explicit_lock(thd, &key);
    }
    if is_real_trans {
        thd.slot::<TransactionCtx>().cleanup();
        *thd.slot() = KnownEngine::default();
    }
    if gtid_ends_here {
        rpl_gtid_state::update_on_end(thd, result.is_ok());
        thd.end_transaction_psi(result.is_ok());
    }
    result
}

/// `ha_rollback_trans`
fn ha_rollback_trans(thd: &mut Thd, all: bool) -> Result<(), Reported> {
    if thd.in_sub_stmt != 0 {
        return if all { trans_check_state(thd) } else { Ok(()) };
    }
    let is_real_trans = all || !thd.slot::<TransactionCtx>().is_active(true);
    let result = ha_rollback_low(thd, all).and(session_log::rollback(thd, all));
    let trx = thd.slot::<TransactionCtx>();
    if is_real_trans {
        trx.cleanup();
    }
    if all {
        trx.rollback_request = false;
    }
    if is_real_trans {
        *thd.slot() = KnownEngine::default();
        rpl_gtid_state::update_on_end(thd, false);
        thd.end_transaction_psi(false);
    }
    if is_real_trans && thd.shared.killed() != KilledState::KillConnection {
        push_unsafe_rollback_warnings(thd);
    }
    result
}

fn push_unsafe_rollback_warnings(thd: &mut Thd) {
    let flags = thd.slot::<UnsafeRollback>().0;
    for (flag, code) in [
        (MODIFIED_NON_TRANS_TABLE, ER_WARNING_NOT_COMPLETE_ROLLBACK),
        (
            CREATED_TEMP_TABLE,
            ER_WARNING_NOT_COMPLETE_ROLLBACK_WITH_CREATED_TEMP_TABLE,
        ),
        (
            DROPPED_TEMP_TABLE,
            ER_WARNING_NOT_COMPLETE_ROLLBACK_WITH_DROPPED_TEMP_TABLE,
        ),
    ] {
        if flags & flag != 0 {
            thd.push_warning(Severity::Warning, code, &[]);
        }
    }
}

/// `mysql_bin_log.commit` within a statement: what it has written so far beside the transaction is one of its own.
pub(crate) fn commit_log(thd: &mut Thd) -> Result<(), Reported> {
    let is_anonymous = thd.owned_gtid == OwnedGtid::Anonymous;
    session_log::commit_statement_cache(thd)?;
    if is_anonymous {
        // The rest of the statement is without a GTID, too.
        thd.owned_gtid = OwnedGtid::Anonymous;
    }
    Ok(())
}

/// `trans_begin`: what is open is committed.
pub fn trans_begin(thd: &mut Thd, flags: u32) -> Result<(), Reported> {
    trans_check_state(thd)?;
    unlock_locked_tables(thd);
    let mut result = Ok(());
    if thd.in_multi_stmt_transaction_mode() || thd.variables.option_bits & OPTION_TABLE_LOCK != 0 {
        thd.variables.option_bits &= !OPTION_TABLE_LOCK;
        thd.server_status &= !(SERVER_STATUS_IN_TRANS | SERVER_STATUS_IN_TRANS_READONLY);
        result = ha_commit_trans(thd, true);
    }
    leave_transaction(thd);
    result?;
    MdlContext::release_transactional_locks(thd);
    if flags & READ_ONLY != 0 {
        thd.tx_read_only = true;
    } else if flags & READ_WRITE != 0 {
        check_readonly(thd)?;
        thd.tx_read_only = false;
    }
    thd.variables.option_bits |= OPTION_BEGIN;
    thd.server_status |= SERVER_STATUS_IN_TRANS;
    if thd.tx_read_only {
        thd.server_status |= SERVER_STATUS_IN_TRANS_READONLY;
    }
    thd.start_transaction_psi();
    if flags & WITH_CONS_SNAPSHOT != 0 {
        ha_start_consistent_snapshot(thd);
    }
    Ok(())
}

/// The last change of the dictionary in a statement. What the log gets and what the dictionary has are one after a crash, too.
pub(crate) fn commit_dictionary(thd: &mut Thd) -> Result<(), Reported> {
    match session_log::logs(thd) && thd.in_sub_stmt == 0 {
        true => DictionaryClient::prepare_modified_objects(thd),
        false => DictionaryClient::commit_modified_objects(thd),
    }
}

/// The transaction stays, with what CREATE TABLE ... START TRANSACTION has left in the dictionary.
fn commit_all(thd: &mut Thd) -> Result<(), Reported> {
    if DictionaryClient::has_modified_objects(thd) {
        commit_dictionary(thd)?;
    }
    ha_commit_trans(thd, true)
}

/// The dictionary's changes share the fate of the transaction.
fn end_modified_objects(thd: &mut Thd, result: Result<(), Reported>) -> Result<(), Reported> {
    if result.is_err() {
        DictionaryClient::rollback_modified_objects(thd);
        return result;
    }
    DictionaryClient::commit_modified_objects(thd)
}

/// `trans_commit`
pub fn trans_commit(thd: &mut Thd) -> Result<(), Reported> {
    trans_check_state(thd)?;
    *thd.slot() = TransactionalDdl(None);
    thd.server_status &= !(SERVER_STATUS_IN_TRANS | SERVER_STATUS_IN_TRANS_READONLY);
    let result = commit_all(thd);
    thd.server_status &= !SERVER_STATUS_IN_TRANS;
    leave_transaction(thd);
    end_modified_objects(thd, result)
}

/// `trans_commit_implicit`
pub fn trans_commit_implicit(thd: &mut Thd) -> Result<(), Reported> {
    let mut result = Ok(());
    if thd.in_multi_stmt_transaction_mode() || thd.variables.option_bits & OPTION_TABLE_LOCK != 0 {
        thd.variables.option_bits &= !OPTION_TABLE_LOCK;
        thd.server_status &= !(SERVER_STATUS_IN_TRANS | SERVER_STATUS_IN_TRANS_READONLY);
        result = commit_all(thd);
    } else {
        // What a statement without a transaction has written to, when nothing was logged.
        *thd.slot() = KnownEngine::default();
    }
    leave_transaction(thd);
    thd.trans_reset_one_shot_chistics();
    end_modified_objects(thd, result)
}

/// What LOCK TABLES begins with, and UNLOCK TABLES if there are locked ones
pub fn commit_before_lock_tables(thd: &mut Thd) -> Result<(), Reported> {
    trans_commit_implicit(thd)?;
    MdlContext::release_transactional_locks(thd);
    Ok(())
}

/// `trans_rollback`
pub fn trans_rollback(thd: &mut Thd) -> Result<(), Reported> {
    trans_check_state(thd)?;
    trans_rollback_implicit(thd)
}

/// `trans_rollback_implicit`: an engine has asked for it, or the session ends.
pub fn trans_rollback_implicit(thd: &mut Thd) -> Result<(), Reported> {
    if let Some(table) = thd.slot::<TransactionalDdl>().0.take() {
        tdc_remove_table(&table.db, &table.table_name);
    }
    thd.server_status &= !(SERVER_STATUS_IN_TRANS | SERVER_STATUS_IN_TRANS_READONLY);
    let result = ha_rollback_trans(thd, true);
    leave_transaction(thd);
    DictionaryClient::rollback_modified_objects(thd);
    result
}

fn merge_unsafe_rollback_flags(thd: &mut Thd) {
    let changed = u8::from(thd.cannot_safely_rollback_stmt) * MODIFIED_NON_TRANS_TABLE;
    let temporary = thd.temp_tables_stmt;
    thd.slot::<UnsafeRollback>().0 |= changed | temporary;
}

/// A statement outside a transaction leaves none of its flags to the next one.
fn forget_unsafe_rollback_flags(thd: &mut Thd) {
    if !thd.in_multi_stmt_transaction_mode() {
        *thd.slot() = UnsafeRollback(0);
    }
}

/// `trans_commit_stmt`
pub fn trans_commit_stmt(thd: &mut Thd) -> Result<(), Reported> {
    let result = commit_stmt(thd);
    forget_unsafe_rollback_flags(thd);
    result
}

fn commit_stmt(thd: &mut Thd) -> Result<(), Reported> {
    merge_unsafe_rollback_flags(thd);
    if !thd.slot::<TransactionCtx>().is_active(false) {
        return Ok(());
    }
    let result = ha_commit_trans(thd, false);
    if !thd.in_active_multi_stmt_transaction() {
        thd.trans_reset_one_shot_chistics();
    }
    result
}

/// `trans_rollback_stmt`
pub fn trans_rollback_stmt(thd: &mut Thd) {
    rollback_stmt(thd);
    forget_unsafe_rollback_flags(thd);
}

fn rollback_stmt(thd: &mut Thd) {
    merge_unsafe_rollback_flags(thd);
    let active = thd.slot::<TransactionCtx>().is_active(false);
    if active {
        let _ = ha_rollback_trans(thd, false);
    }
    if thd.owned_gtid != OwnedGtid::None && !thd.in_active_multi_stmt_transaction() {
        // What a table without transactions keeps of the statement is what the GTID stands for.
        let keeps = thd.cannot_safely_rollback_stmt && rpl_gtid_state::save_owned_gtid(thd).is_ok();
        rpl_gtid_state::update_on_end(thd, keeps);
    }
    if !active {
        return;
    }
    if !thd.in_active_multi_stmt_transaction() {
        thd.trans_reset_one_shot_chistics();
    }
}

/// `trans_savepoint`
pub fn trans_savepoint(thd: &mut Thd, name: &str) -> Result<(), Reported> {
    if !(thd.in_multi_stmt_transaction_mode() || thd.in_sub_stmt != 0) {
        return Ok(());
    }
    let mdl = MdlContext::mdl_savepoint(thd);
    ha_savepoint(thd, name, mdl)?;
    if let Some(locker) = &mut thd.transaction_psi {
        locker.inc_savepoints();
    }
    Ok(())
}

fn need_savepoint(thd: &mut Thd, name: &str) -> Result<(), Reported> {
    if thd.slot::<TransactionCtx>().has_savepoint(name) {
        return Ok(());
    }
    Err(thd.my_error(ER_SP_DOES_NOT_EXIST, &["SAVEPOINT".into(), name.into()]))
}

/// `trans_rollback_to_savepoint`
pub fn trans_rollback_to_savepoint(thd: &mut Thd, name: &str) -> Result<(), Reported> {
    need_savepoint(thd, name)?;
    ha_rollback_to_savepoint(thd, name)?;
    if let Some(locker) = &mut thd.transaction_psi {
        locker.inc_rollback_to_savepoint();
    }
    push_unsafe_rollback_warnings(thd);
    if ha_rollback_to_savepoint_can_release_mdl(thd)
        && let Some(mdl) = thd.slot::<TransactionCtx>().mdl_savepoint(name)
    {
        MdlContext::rollback_to_savepoint(thd, mdl);
    }
    Ok(())
}

/// `trans_release_savepoint`
pub fn trans_release_savepoint(thd: &mut Thd, name: &str) -> Result<(), Reported> {
    need_savepoint(thd, name)?;
    ha_release_savepoint(thd, name)?;
    if let Some(locker) = &mut thd.transaction_psi {
        locker.inc_release_savepoint();
    }
    Ok(())
}

/// COMMIT, and with `rollback` ROLLBACK: `AND CHAIN` begins the next one, `RELEASE` ends the session.
pub fn commit_or_rollback(
    thd: &mut Thd,
    rollback: bool,
    tx_chain: Option<bool>,
    tx_release: Option<bool>,
) -> Result<(), Reported> {
    let completion = thd.variables.completion_type;
    if rollback {
        trans_rollback(thd)
    } else {
        trans_commit(thd)
    }?;
    MdlContext::release_transactional_locks(thd);
    if tx_chain.unwrap_or(completion == 1) {
        trans_begin(thd, 0)?;
    } else {
        thd.trans_reset_one_shot_chistics();
    }
    if tx_release.unwrap_or(completion == 2) {
        thd.shared.set_killed(KilledState::KillConnection);
    }
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// `stmt_causes_implicit_commit`, of the statements that there are: it commits what is open before it begins, and itself.
pub fn stmt_causes_implicit_commit(statement: &Statement) -> bool {
    match statement {
        Statement::CreateTable(stmt) => stmt.table_type != TableType::Temporary && !stmt.is_transactional(),
        Statement::DropTable { drop_temporary, .. } => !drop_temporary,
        Statement::Flush { .. } | Statement::Reset { .. } | Statement::CheckTable { .. } => true,
        ddl => is_disallowed_in_ro_trans(ddl),
    }
}

/// `CF_DISALLOW_IN_RO_TRANS`
pub fn is_disallowed_in_ro_trans(statement: &Statement) -> bool {
    match statement {
        Statement::ChangeDb { .. } => false,
        Statement::CreateRoutine(_)
        | Statement::Event(_)
        | Statement::DropEvent { .. }
        | Statement::AlterRoutine(_)
        | Statement::DropRoutine { .. }
        | Statement::CreateTrigger(_)
        | Statement::DropTrigger { .. }
        | Statement::InstallPlugin { .. }
        | Statement::UninstallPlugin { .. }
        | Statement::InstallComponent { .. }
        | Statement::UninstallComponent { .. } => true,
        Statement::SetRole { .. } => false,
        Statement::AnalyzeTable { .. } | Statement::OptimizeTable { .. } | Statement::RepairTable { .. } => true,
        ddl => crate::sql_cmd_ddl::sql_command(ddl)
            .or_else(|| crate::auth::sql_command(ddl))
            .is_some(),
    }
}

/// The statement is over, before its tables are closed: what it did stays if it has no error. It may get one here.
pub fn statement_ends<T>(thd: &mut Thd, result: Result<T, Reported>) -> Result<T, Reported> {
    if thd.in_sub_stmt != 0 {
        return result;
    }
    let logged = session_log::statement_ends(thd);
    let checked = result.and_then(|value| {
        logged?;
        // The server may be stopping its sessions already.
        if thd.sql_command != Sqlcom::Shutdown && !thd.da().is_set() {
            thd.check_killed()?;
        }
        thd.check_error()?;
        Ok(value)
    });
    match checked {
        Ok(value) => trans_commit_stmt(thd).map(|()| value),
        Err(reported) => {
            trans_rollback_stmt(thd);
            Err(reported)
        }
    }
}

/// `binlog_gtid_end_transaction`: whether the GTID of the session ends with the statement
pub(crate) fn ends_gtid(thd: &Thd, causes_implicit_commit: bool) -> bool {
    match thd.sql_command {
        Sqlcom::Commit | Sqlcom::XaPrepare | Sqlcom::XaCommit | Sqlcom::XaRollback => true,
        Sqlcom::CreateTable | Sqlcom::DropTable if !thd.in_multi_stmt_transaction_mode() => true,
        _ => causes_implicit_commit,
    }
}

/// The rest of the end of `mysql_execute_command`, when no table is open any more.
pub fn after_statement(
    thd: &mut Thd,
    causes_implicit_commit: bool,
    mut result: Result<(), Reported>,
) -> Result<(), Reported> {
    if thd.in_sub_stmt != 0 {
        return result;
    }
    // The next statement of the same text is not killed with this one. A program ends.
    if matches!(thd.shared.killed(), KilledState::KillQuery | KilledState::KillTimeout) && thd.sp_runtime_ctx.is_none()
    {
        if result.is_ok() && !thd.da().is_set() {
            result = thd.check_killed();
        }
        thd.shared.set_killed(KilledState::NotKilled);
    }
    session_log::forget_accessed_dbs(thd);
    if thd.slot::<TransactionCtx>().rollback_request {
        note_rollback(thd);
        let _ = trans_rollback_implicit(thd);
        MdlContext::release_transactional_locks(thd);
    } else if causes_implicit_commit {
        result = result.and(trans_commit_implicit(thd));
        MdlContext::release_transactional_locks(thd);
    } else if !thd.in_multi_stmt_transaction_mode() {
        MdlContext::release_transactional_locks(thd);
    } else if thd.sql_command != Sqlcom::CreateTable || thd.slot::<TransactionalDdl>().0.is_none() {
        MdlContext::release_statement_locks(thd);
    }
    if result.is_ok() && !thd.gtid_next.is_automatic() && ends_gtid(thd, causes_implicit_commit) {
        result = session_log::gtid_end_transaction(thd);
    }
    result
}
