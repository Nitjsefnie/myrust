// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/xa.cc, sql/xa/sql_xa_start.cc, sql_xa_end.cc, sql_xa_prepare.cc, sql_xa_commit.cc, sql_xa_rollback.cc,
// sql_xa_recover.cc, sql_xa_second_phase.cc.

//! XA: a transaction of which somebody else says whether it commits. Once it is prepared it belongs to no session
//! (`xa_detach_on_prepare`), and survives the end of the server.
//!
//! shortcut: the locks on the names of its tables go with the session, where MySQL keeps them for a prepared transaction
//! (`MDL_context_backup_manager`): DDL may come before the second phase.

use crate::lock_tables::is_under_lock_tables;
use crate::mdl::MdlContext;
use crate::sql_parse::Command;
use crate::transaction::{commit_or_rollback_of_xa, trans_begin};
use binlog::session_log;
use errors::*;
use handler::{FieldType, TransactionCtx, XaXid, ha_detach_xa, ha_prepare_xa, ha_recover_xa, ha_second_phase_xa};
use parser::{XaCommand, XaOption, Xid};
use protocol::SendField;
use protocol::{SEND_EOF, SEND_NUM_ROWS};
use session::{Reported, Slot, Thd};
use strings::{my_charset_bin, my_charset_utf8mb4_0900_ai_ci};

/// `XID_STATE::xa_states`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum XaState {
    #[default]
    NotR,
    Active,
    Idle,
    RollbackOnly,
}

/// `XID_STATE`
#[derive(Default)]
struct XidState {
    state: XaState,
    xid: XaXid,
    /// Why an engine has rolled it back
    rm_error: u32,
}

impl Slot for XidState {}

impl XaState {
    fn name(self) -> &'static str {
        match self {
            XaState::NotR => "NON-EXISTING",
            XaState::Active => "ACTIVE",
            XaState::Idle => "IDLE",
            XaState::RollbackOnly => "ROLLBACK ONLY",
        }
    }
}

fn wrong_state(thd: &mut Thd) -> Reported {
    let name = thd.slot::<XidState>().state.name();
    thd.my_error(ER_XAER_RMFAIL, &[name.into()])
}

/// `check_in_xa`: BEGIN, COMMIT and what commits by itself has no place in such a transaction.
pub fn check_in_xa(thd: &mut Thd) -> Result<(), Reported> {
    if thd.slot::<XidState>().state == XaState::NotR {
        return Ok(());
    }
    Err(wrong_state(thd))
}

pub fn in_xa(thd: &mut Thd) -> bool {
    thd.slot::<XidState>().state != XaState::NotR
}

/// `check_xa_idle_or_prepared`: between XA END and the next step no table is used.
pub fn check_xa_idle(thd: &mut Thd) -> Result<(), Reported> {
    if thd.slot::<XidState>().state == XaState::Idle {
        return Err(wrong_state(thd));
    }
    check_rolled_back(thd)
}

/// `XID_STATE::set_error`: an engine has rolled the transaction back.
pub fn note_rollback(thd: &mut Thd) {
    let code = thd.da().error().map_or(0, |e| e.mysql_errno);
    let x = thd.slot::<XidState>();
    if x.state != XaState::NotR {
        (x.state, x.rm_error) = (XaState::RollbackOnly, code);
    }
}

/// `xa_trans_rolled_back`
fn check_rolled_back(thd: &mut Thd) -> Result<(), Reported> {
    let x = thd.slot::<XidState>();
    if x.state != XaState::RollbackOnly {
        return Ok(());
    }
    let code = match x.rm_error {
        ER_LOCK_WAIT_TIMEOUT => ER_XA_RBTIMEOUT,
        ER_LOCK_DEADLOCK => ER_XA_RBDEADLOCK,
        _ => ER_XA_RBROLLBACK,
    };
    Err(thd.my_error(code, &[]))
}

fn xid_of(xid: &Xid) -> XaXid {
    XaXid {
        format_id: xid.format_id as i32,
        gtrid: xid.gtrid.as_bytes().to_vec(),
        bqual: xid.bqual.as_bytes().to_vec(),
    }
}

/// As the log names it
fn log_xid(xid: &XaXid) -> binlog_event::control_events::Xid {
    binlog_event::control_events::Xid {
        format_id: xid.format_id,
        gtrid: xid.gtrid.clone(),
        bqual: xid.bqual.clone(),
    }
}

/// `reset_xa_connection`
fn leave(thd: &mut Thd) {
    session_log::set_xa(thd, None);
    *thd.slot() = XidState::default();
}

pub fn execute(command: Command, xa: XaCommand) -> Result<(), Reported> {
    let thd = command.thd;
    match xa {
        XaCommand::Start { xid, option } => start(thd, xid_of(&xid), option)?,
        XaCommand::End { xid, option } => end(thd, &xid_of(&xid), option)?,
        XaCommand::Prepare(xid) => prepare(thd, &xid_of(&xid))?,
        XaCommand::Commit { xid, option } => second_phase(thd, &xid_of(&xid), true, option == XaOption::OnePhase)?,
        XaCommand::Rollback(xid) => second_phase(thd, &xid_of(&xid), false, false)?,
        XaCommand::Recover { print_xid_as_hex } => return recover(thd, command.protocol, print_xid_as_hex),
    }
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// `trans_xa_start`
fn start(thd: &mut Thd, xid: XaXid, option: XaOption) -> Result<(), Reported> {
    let x = thd.slot::<XidState>();
    if x.state == XaState::Idle && option == XaOption::Resume {
        if x.xid != xid {
            return Err(thd.my_error(ER_XAER_NOTA, &[]));
        }
        x.state = XaState::Active;
        return Ok(());
    }
    if option != XaOption::None {
        return Err(thd.my_error(ER_XAER_INVAL, &[]));
    }
    check_in_xa(thd)?;
    if is_under_lock_tables(thd) || thd.in_active_multi_stmt_transaction() {
        return Err(thd.my_error(ER_XAER_OUTSIDE, &[]));
    }
    trans_begin(thd, 0)?;
    if !claim(&xid) || prepared().contains(&xid) {
        let _ = commit_or_rollback_of_xa(thd, false);
        return Err(thd.my_error(ER_XAER_DUPID, &[]));
    }
    session_log::set_xa(thd, Some(log_xid(&xid)));
    *thd.slot() = XidState {
        state: XaState::Active,
        xid,
        rm_error: 0,
    };
    Ok(())
}

/// The names of the transactions that sessions have: `Transaction_cache`
static NAMES: parking_lot::Mutex<Vec<XaXid>> = parking_lot::Mutex::new(Vec::new());

/// Prepared ones that have changed nothing: no engine knows them.
static EMPTY: parking_lot::Mutex<Vec<XaXid>> = parking_lot::Mutex::new(Vec::new());

fn prepared() -> Vec<XaXid> {
    let mut all = ha_recover_xa();
    all.extend(EMPTY.lock().iter().cloned());
    all
}

fn claim(xid: &XaXid) -> bool {
    let mut names = NAMES.lock();
    let is_new = !names.contains(xid);
    if is_new {
        names.push(xid.clone());
    }
    is_new
}

fn give_up(xid: &XaXid) {
    NAMES.lock().retain(|n| n != xid);
}

/// `trans_xa_end`
fn end(thd: &mut Thd, xid: &XaXid, option: XaOption) -> Result<(), Reported> {
    if option != XaOption::None {
        return Err(thd.my_error(ER_XAER_INVAL, &[]));
    }
    let x = thd.slot::<XidState>();
    if !matches!(x.state, XaState::Active | XaState::RollbackOnly) {
        return Err(wrong_state(thd));
    }
    if x.xid != *xid {
        return Err(thd.my_error(ER_XAER_NOTA, &[]));
    }
    check_rolled_back(thd)?;
    thd.slot::<XidState>().state = XaState::Idle;
    Ok(())
}

/// `trans_xa_prepare`
fn prepare(thd: &mut Thd, xid: &XaXid) -> Result<(), Reported> {
    let x = thd.slot::<XidState>();
    if x.state != XaState::Idle {
        return Err(wrong_state(thd));
    }
    if x.xid != *xid {
        return Err(thd.my_error(ER_XAER_NOTA, &[]));
    }
    let prepared = ha_prepare_xa(thd, xid);
    let prepared = prepared.and_then(|()| {
        session_log::commit_xa(thd, log_xid(xid), false, |_| Ok(()))?;
        session_log::gtid_end_transaction(thd)
    });
    if prepared.is_ok() {
        ha_detach_xa(thd, xid);
        if !ha_recover_xa().contains(xid) {
            EMPTY.lock().push(xid.clone());
        }
    }
    leave(thd);
    give_up(xid);
    // What is left of the transaction in this session is nothing, or what could not be prepared.
    let ended = commit_or_rollback_of_xa(thd, false);
    MdlContext::release_transactional_locks(thd);
    if prepared.is_err() || ended.is_err() {
        return Err(thd.my_error(ER_XA_RBROLLBACK, &[]));
    }
    Ok(())
}

/// `trans_xa_commit`, `trans_xa_rollback`: of the session's own transaction, or of a prepared one
fn second_phase(thd: &mut Thd, xid: &XaXid, commits: bool, one_phase: bool) -> Result<(), Reported> {
    let x = thd.slot::<XidState>();
    let state = x.state;
    if state == XaState::NotR || x.xid != *xid {
        if state != XaState::NotR || thd.in_active_multi_stmt_transaction() {
            check_in_xa(thd)?;
            return Err(thd.my_error(ER_XAER_OUTSIDE, &[]));
        }
        if one_phase && prepared().contains(xid) {
            return Err(thd.my_error(ER_XAER_INVAL, &[]));
        }
        if EMPTY.lock().extract_if(.., |x| x == xid).count() > 0 {
            return Ok(());
        }
        if !prepared().contains(xid) {
            return Err(thd.my_error(ER_XAER_NOTA, &[]));
        }
        let query = format!("XA {} {}", if commits { "COMMIT" } else { "ROLLBACK" }, log_xid(xid));
        let done = session_log::second_phase_xa(thd, &query, |thd| match ha_second_phase_xa(xid, commits) {
            Some(Ok(())) => Ok(()),
            Some(Err(_)) => Err(thd.my_error(ER_XAER_RMERR, &[])),
            None => Err(thd.my_error(ER_XAER_NOTA, &[])),
        });
        binlog::rpl_gtid_state::update_on_end(thd, done.is_ok());
        return done;
    }
    match (state, commits, one_phase) {
        (XaState::RollbackOnly, ..) => {
            // XA ROLLBACK has what it wants.
            let why = if commits { check_rolled_back(thd) } else { Ok(()) };
            finish(thd, xid, false).and(why)
        }
        (XaState::Idle, true, true) => {
            session_log::commit_xa(thd, log_xid(xid), true, |_| Ok(()))?;
            finish(thd, xid, true)
        }
        (XaState::Idle, false, _) => finish(thd, xid, false),
        _ => Err(wrong_state(thd)),
    }
}

fn finish(thd: &mut Thd, xid: &XaXid, commits: bool) -> Result<(), Reported> {
    leave(thd);
    give_up(xid);
    let done = commit_or_rollback_of_xa(thd, commits);
    MdlContext::release_transactional_locks(thd);
    thd.trans_reset_one_shot_chistics();
    if done.is_err() {
        return Err(thd.my_error(ER_XAER_RMERR, &[]));
    }
    Ok(())
}

/// The session ends.
pub fn close(thd: &mut Thd) {
    let x = std::mem::take(thd.slot::<XidState>());
    if x.state != XaState::NotR {
        give_up(&x.xid);
    }
    thd.slot::<TransactionCtx>().cleanup();
}

/// `trans_xa_recover`
fn recover(thd: &mut Thd, protocol: &mut protocol::Protocol, as_hex: bool) -> Result<(), Reported> {
    if !thd.security_ctx.has_global_grant("XA_RECOVER_ADMIN") {
        let reported = thd.my_error(ER_XAER_RMERR, &[]);
        let _ = thd.my_error(ER_SPECIFIC_ACCESS_DENIED_ERROR, &["XA_RECOVER_ADMIN".into()]);
        return Err(reported);
    }
    let empty = SendField {
        db_name: b"",
        table_name: b"",
        org_table_name: b"",
        col_name: b"",
        org_col_name: b"",
        length: 0,
        flags: 0,
        decimals: 0,
        field_type: FieldType::VarString,
    };
    let number = |name| {
        let field = SendField {
            col_name: name,
            length: 21,
            flags: 129,
            field_type: FieldType::Longlong,
            ..empty
        };
        (field, my_charset_bin)
    };
    let data = SendField {
        col_name: b"data",
        length: 1032,
        flags: 1,
        decimals: 31,
        ..empty
    };
    let columns = [
        number(&b"formatID"[..]),
        number(&b"gtrid_length"[..]),
        number(&b"bqual_length"[..]),
        (data, my_charset_utf8mb4_0900_ai_ci),
    ];
    protocol.send_result_metadata(thd, columns.into_iter(), SEND_NUM_ROWS | SEND_EOF)?;
    for xid in prepared() {
        let data = [&xid.gtrid[..], &xid.bqual[..]].concat();
        let text = if as_hex {
            let hex: String = data.iter().map(|b| format!("{b:02X}")).collect();
            format!("0x{hex}").into_bytes()
        } else {
            data
        };
        protocol.start_row();
        protocol.store_longlong(xid.format_id.into(), false, 0);
        protocol.store_longlong(xid.gtrid.len() as i64, false, 0);
        protocol.store_longlong(xid.bqual.len() as i64, false, 0);
        protocol.store_string(&text, my_charset_bin);
        protocol.end_row(thd)?;
    }
    thd.my_eof();
    Ok(())
}
