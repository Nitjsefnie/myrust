// Copyright (c) 2005, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_binlog.cc, sql/rpl_rli.cc (set_rli_description_event).

//! `BINLOG '...'`: events of rows as `mysqlbinlog` prints them, applied by the session that sends them.

use crate::log_event_rows::TableMaps;
use crate::rpl_applier::{Applier, Failed};
use crate::rpl_filter::RplFilter;
use crate::rpl_msr::Channel;
use auth::check_any_global;
use binlog_event::control_events::FormatDescriptionEvent;
use binlog_event::gtid::GtidSpecification;
use binlog_event::log_event::{Body, LogEvent};
use binlog_event::*;
use errors::*;
use mysys::base64::base64_decode;
use session::auth_acls::SUPER_ACL;
use session::set_var::SetVar;
use session::sys_vars_hooks::{self, Checked};
use session::{ReplaysLog, Reported, Severity, Slot, Thd};
use std::sync::Arc;

/// `rli_fake`: what the statements before have told
#[derive(Default)]
struct FakeRli {
    description: Option<FormatDescriptionEvent>,
    channel: Option<Arc<Channel>>,
    maps: TableMaps,
}

impl Slot for FakeRli {}

/// `check_pseudo_replica_mode`: with the mode ends what the statements before have told.
pub fn check_pseudo_replica_mode(thd: &mut Thd, set: &mut SetVar) -> Checked {
    if !thd.slot::<ReplaysLog>().0 {
        return sys_vars_hooks::check_pseudo_replica_mode(thd, set);
    }
    sys_vars_hooks::check_session_admin_or_replication_applier(thd, set)?;
    sys_vars_hooks::check_outside_trx(thd, set)?;
    let text = match (thd.variables.pseudo_replica_mode, set.save.as_u64() != 0) {
        (_, false) => {
            *thd.slot() = FakeRli::default();
            *thd.slot() = ReplaysLog(false);
            return Ok(());
        }
        (true, true) => "'pseudo_replica_mode' change was ineffective.",
        (false, true) => "'pseudo_replica_mode' is already ON.",
    };
    thd.push_warning_text(Severity::Warning, ER_WRONG_VALUE_FOR_VAR, text.into());
    Ok(())
}

/// `MY_BASE64_DECODE_ALLOW_MULTIPLE_CHUNKS`: each ends with its padding.
fn decode(text: &[u8]) -> Option<Vec<u8>> {
    let (mut all, mut rest) = (Vec::new(), text);
    while !rest.trim_ascii().is_empty() {
        let padded = rest.iter().position(|c| *c == b'=');
        let end = padded.map_or(rest.len(), |at| {
            let more = rest[at..].iter().position(|c| *c != b'=');
            more.map_or(rest.len(), |n| at + n)
        });
        let (chunk, after) = rest.split_at(end);
        all.extend(base64_decode(chunk)?);
        rest = after;
    }
    Some(all)
}

/// `check_event_type`
fn check_event_type(thd: &mut Thd, type_code: LogEventType, has_description: bool) -> Result<(), Reported> {
    use LogEventType::*;
    let code = match type_code {
        FORMAT_DESCRIPTION_EVENT => return Ok(()),
        ROWS_QUERY_LOG_EVENT
        | TABLE_MAP_EVENT
        | WRITE_ROWS_EVENT
        | UPDATE_ROWS_EVENT
        | DELETE_ROWS_EVENT
        | PARTIAL_UPDATE_ROWS_EVENT => {
            if has_description {
                return Ok(());
            }
            ER_NO_FORMAT_DESCRIPTION_EVENT_BEFORE_BINLOG_STATEMENT
        }
        _ => ER_ONLY_FD_AND_RBR_EVENTS_ALLOWED_IN_BINLOG_STATEMENT,
    };
    Err(thd.my_error(code, &[type_code.name().into()]))
}

/// `set_rli_description_event`: whether a GTID comes is not known yet.
fn set_description(thd: &mut Thd, rli: &mut FakeRli, description: FormatDescriptionEvent) -> Result<(), Reported> {
    if matches!(
        thd.gtid_next,
        GtidSpecification::Automatic(_) | GtidSpecification::Undefined(_)
    ) {
        if thd.in_active_multi_stmt_transaction() {
            return Err(thd.my_error(ER_VARIABLE_NOT_SETTABLE_IN_TRANSACTION, &["gtid_next".into()]));
        }
        thd.gtid_next = GtidSpecification::NotYetDetermined;
    }
    rli.description = Some(description);
    Ok(())
}

/// The next event of the bytes
fn read_event(
    thd: &mut Thd,
    bytes: &mut &[u8],
    description: Option<&FormatDescriptionEvent>,
) -> Result<LogEvent, Reported> {
    let syntax_error = |thd: &mut Thd| thd.my_error(ER_SYNTAX_ERROR, &[]);
    let length = bytes.get(EVENT_LEN_OFFSET..EVENT_LEN_OFFSET + 4);
    let length = length.map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize);
    if length < LOG_EVENT_HEADER_LEN || length > bytes.len() {
        return Err(syntax_error(thd));
    }
    let (event, rest) = bytes.split_at(length);
    *bytes = rest;
    let type_code = LogEventType::from_byte(event[EVENT_TYPE_OFFSET]);
    check_event_type(thd, type_code, description.is_some())?;
    let none = FormatDescriptionEvent::new("", ChecksumAlg::Off, 0);
    LogEvent::read(event, description.unwrap_or(&none)).map_err(|_| syntax_error(thd))
}

/// `mysql_client_binlog_statement`
pub fn binlog_statement(thd: &mut Thd, argument: &[u8]) -> Result<(), Reported> {
    check_any_global(thd, SUPER_ACL, &["BINLOG_ADMIN", "REPLICATION_APPLIER"])?;
    if argument.is_empty() {
        return Err(thd.my_error(ER_SYNTAX_ERROR, &[]));
    }
    let Some(bytes) = decode(argument) else {
        return Err(thd.my_error(ER_BASE64_DECODE_ERROR, &[]));
    };
    *thd.slot() = ReplaysLog(true);
    let mut rli = thd.take_slot::<FakeRli>();
    let options = thd.variables.option_bits;
    let server_id = thd.server_id;
    let done = apply(thd, &mut rli, &bytes);
    thd.server_id = server_id;
    thd.variables.option_bits = options;
    thd.put_slot(rli);
    done?;
    thd.my_ok(0, 0, b"");
    Ok(())
}

fn apply(thd: &mut Thd, rli: &mut FakeRli, mut bytes: &[u8]) -> Result<(), Reported> {
    let channel = rli.channel.get_or_insert_with(|| {
        let channel = Channel::new("");
        channel.rli.lock().filter = RplFilter::default();
        Arc::new(channel)
    });
    let channel = channel.clone();
    let mut applier = Applier::of_statement(thd, &channel, std::mem::take(&mut rli.maps));
    let mut done = Ok(());
    while !bytes.is_empty() && done.is_ok() {
        done = read_event(applier.thd, &mut bytes, rli.description.as_ref()).and_then(|event| match event.body {
            Body::FormatDescription(description) => set_description(applier.thd, rli, description),
            _ => match applier.apply_row_event(&event) {
                Ok(()) => Ok(()),
                Err(failed) => Err(report(applier.thd, failed)),
            },
        });
    }
    applier.rows.close(applier.thd, done.is_ok());
    rli.maps = std::mem::take(&mut applier.maps);
    done
}

/// The error of the row stands already, or what the applier says of it is told.
fn report(thd: &mut Thd, failed: Failed) -> Reported {
    match (thd.check_error(), failed) {
        (Err(reported), _) => reported,
        (Ok(()), Failed::Error { number, text }) => thd.my_message(number, text),
        (Ok(()), Failed::Stopped) => thd.my_error(ER_QUERY_INTERRUPTED, &[]),
    }
}
