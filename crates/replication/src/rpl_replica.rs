// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_replica.cc (the statements), sql/rpl_rli.cc (rli_init_info, init_until_option, purge_relay_logs), sql/rpl_filter.cc
// (Sql_cmd_change_repl_filter).

//! CHANGE REPLICATION SOURCE TO, CHANGE REPLICATION FILTER, START, STOP and RESET REPLICA, SHOW REPLICA STATUS.

use crate::rpl_filter::ConfiguredBy;
use crate::rpl_mi::{self, MasterInfo};
use crate::rpl_msr::{self, Channel, GLOBAL_FILTER, LastError, Running};
use crate::rpl_rli::{self, AssignGtids, PkCheck, RelayLogInfo, Until};
use crate::rpl_source::{register_replica, show_replicas, unregister_replica};
use crate::{rpl_applier, rpl_binlog_sender, rpl_receiver, text};
use auth::{check_any_global, check_global_access};
use binlog::gtid_mode;
use binlog::rpl_gtid_state::gtid_state;
use binlog_event::BIN_LOG_HEADER_SIZE;
use binlog_event::gtid::GtidSet;
use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, SYSTEM_LEVEL, WARNING_LEVEL, log_err};
use errors::*;
use parser::*;
use protocol::{Protocol, SEND_EOF, SEND_NUM_ROWS};
use session::auth_acls::{REPL_CLIENT_ACL, SUPER_ACL};
use session::stages::*;
use session::{EnumServerCommand, GLOBAL, Reported, Severity, Thd, ThreadType, my_micro_time};
use sql::Command;
use sql::rpl_sys_table_access::{InfoValue, delete_info, read_info};
use sql::sql_show::{binlog_events, replication::show_slave_status_metadata};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use strings::my_charset_bin;

pub(crate) struct Statements;

const IO: u32 = REPLICA_IO;
const SQL: u32 = REPLICA_SQL;

fn string(name: &LexString) -> String {
    String::from_utf8_lossy(name).into_owned()
}

fn check_admin(thd: &mut Thd) -> Result<(), Reported> {
    check_any_global(thd, SUPER_ACL, &["REPLICATION_SLAVE_ADMIN"])
}

fn no_channel(thd: &mut Thd, name: &str) -> Reported {
    thd.my_error(ER_REPLICA_CHANNEL_DOES_NOT_EXIST, &[name.into()])
}

/// `is_slave_configured`
fn check_configured(thd: &mut Thd) -> Result<(), Reported> {
    match GLOBAL.server_id.get() {
        0 => Err(thd.my_error(ER_REPLICA_CONFIGURATION, &[])),
        _ => Ok(()),
    }
}

/// `init_thread_mask`: which threads run
fn threads_of(channel: &Channel) -> u32 {
    let of = |running, bit| if running == Running::No { 0 } else { bit };
    of(channel.io.running(), IO) | of(channel.sql.running(), SQL)
}

/// `Relay_log_info::rli_init_info`: the relay log goes on in a new file, and what the old ones have is known.
fn init_rli(channel: &Channel, purge: bool) -> Result<(), ()> {
    let mut rli = channel.rli.lock();
    if rli.inited {
        return Ok(());
    }
    if rli.init_failed {
        return Err(());
    }
    let mut retrieved = GtidSet::default();
    let old = channel.relay_log.old_logs().map_err(|_| ())?;
    if !purge && !old.is_empty() {
        retrieved = retrieved_gtids(&old);
    }
    if channel.relay_log.open(&retrieved).is_err() {
        log_err!(ERROR_LEVEL, ER_RPL_CANNOT_OPEN_RELAY_LOG);
        return Err(());
    }
    rli.retrieved = retrieved;
    let known = channel.relay_log.logs();
    if !known.contains(&rli.relay_log_name) {
        if !rli.relay_log_name.is_empty() && !purge {
            rli.init_failed = true;
            log_err!(
                ERROR_LEVEL,
                ER_RPL_MTA_RECOVERY_CANT_OPEN_RELAY_LOG,
                &rli.relay_log_name,
                &rli.relay_log_pos.to_string()
            );
            let index = channel.relay_log.index_name();
            let text = format!(
                "Could not find target log file mentioned in applier metadata in the index file '{index}' during relay log initialization"
            );
            log_err!(ERROR_LEVEL, ER_RPL_AM_INIT_INFO_MSG, &text);
            return Err(());
        }
        rli.relay_log_name = known.first().cloned().unwrap_or_default();
        rli.relay_log_pos = BIN_LOG_HEADER_SIZE;
    }
    rli.inited = true;
    channel.flush_rli(&rli).map_err(|_| ())
}

/// `init_gtid_sets` of a relay log: the transactions that stand in it whole
fn retrieved_gtids(logs: &[String]) -> GtidSet {
    use binlog_event::log_event::Body;
    let mut all = GtidSet::default();
    for name in logs.iter().rev() {
        let Ok(mut reader) = binlog::binlog_reader::BinlogFileReader::open(name, false) else {
            continue;
        };
        let (mut found, mut begun, mut gtid) = (false, false, None);
        while let Ok(Some((_, event))) = reader.next_event() {
            let ends = match event.body {
                Body::PreviousGtids(set) => {
                    all.add_gtid_set(&set);
                    found = true;
                    false
                }
                Body::Gtid(event) => {
                    gtid = event.gtid;
                    begun = false;
                    false
                }
                Body::Query(e) if e.query == b"BEGIN" || e.query.starts_with(b"XA START") => {
                    begun = true;
                    false
                }
                Body::Query(e) => !begun || e.query == b"COMMIT" || e.query == b"ROLLBACK",
                Body::Xid(_) | Body::XaPrepare(_) | Body::TransactionPayload(_) => true,
                _ => false,
            };
            if let (true, Some(gtid)) = (ends, gtid.take_if(|_| ends)) {
                all.add_gtid(&gtid.tsid, gtid.gno);
            }
        }
        if found {
            break;
        }
    }
    all
}

/// `load_mi_and_rli_from_repositories`: a channel that RESET REPLICA has emptied, or one that is new, gets its rows.
fn load(thd: &mut Thd, channel: &Channel, purge: bool) -> Result<(), Reported> {
    {
        let mut mi = channel.mi.lock();
        if !mi.inited {
            mi.inited = true;
            mi.reset = false;
            channel
                .flush_mi(&mi)
                .map_err(|_| thd.my_error(ER_CONNECTION_METADATA, &[]))?;
        }
    }
    init_rli(channel, purge).map_err(|()| thd.my_error(ER_CONNECTION_METADATA, &[]))
}

/// `purge_relay_logs`
fn purge_relay_logs(thd: &mut Thd, channel: &Channel, delete_only: bool) -> Result<(), Reported> {
    let failed = |thd: &mut Thd| thd.my_error(ER_RELAY_LOG_FAIL, &["Failed during log reset".into()]);
    let mut rli = channel.rli.lock();
    rli.master_log_name.clear();
    rli.master_log_pos = 0;
    rli.is_master_pos_invalid = false;
    rli.skip_counter = 0;
    rli.retrieved.clear();
    channel.relay_log.reset(delete_only).map_err(|_| failed(thd))?;
    rli.relay_log_name = channel.relay_log.current().map_or(String::new(), |(name, _)| name);
    rli.relay_log_pos = BIN_LOG_HEADER_SIZE;
    rli.init_failed = false;
    *channel.received.lock() = Default::default();
    Ok(())
}

/// `have_change_replication_source_receive_option`, `…_execute_option`, `…_applier_and_receive_option`
fn kinds_of_options(o: &LexSourceInfo) -> (bool, bool, bool) {
    let receive = o.host.is_some()
        || o.user.is_some()
        || o.password.is_some()
        || o.log_file_name.is_some()
        || o.pos.is_some()
        || o.bind_addr.is_some()
        || o.network_namespace.is_some()
        || o.port.is_some()
        || o.connect_retry.is_some()
        || o.ssl.is_some()
        || o.ssl_verify_server_cert.is_some()
        || o.heartbeat_period.is_some()
        || o.retry_count.is_some()
        || o.ssl_key.is_some()
        || o.ssl_cert.is_some()
        || o.ssl_ca.is_some()
        || o.ssl_capath.is_some()
        || o.tls_version.is_some()
        || o.tls_ciphersuites.is_some()
        || o.ssl_cipher.is_some()
        || o.ssl_crl.is_some()
        || o.ssl_crlpath.is_some()
        || o.repl_ignore_server_ids.is_some()
        || o.public_key_path.is_some()
        || o.get_public_key.is_some()
        || o.zstd_compression_level.is_some()
        || o.compression_algorithm.is_some()
        || o.require_row_format.is_some();
    let execute = o.relay_log_name.is_some()
        || o.relay_log_pos.is_some()
        || o.sql_delay.is_some()
        || o.privilege_checks_user.is_some()
        || o.require_row_format.is_some()
        || o.require_table_primary_key_check.is_some();
    let both = o.assign_gtids_to_anonymous_transactions.is_some()
        || o.auto_position.is_some()
        || o.source_connection_auto_failover.is_some()
        || o.gtid_only.is_some();
    (receive, execute, both)
}

/// `validate_gtid_option_restrictions`, `evaluate_inter_option_dependencies`
fn check_options(thd: &mut Thd, channel: &Channel, o: &LexSourceInfo) -> Result<(), Reported> {
    let name = [channel.name.as_str().into()];
    let mode = gtid_mode::get();
    let on = |option: Option<bool>| option == Some(true);
    let assigns = |a: &Option<AnonymousToGtid>| a.as_ref().is_some_and(|a| *a != AnonymousToGtid::Off);
    if mode != gtid_mode::ON {
        let code = if mode == gtid_mode::OFF && on(o.auto_position) {
            ER_AUTO_POSITION_REQUIRES_GTID_MODE_NOT_OFF
        } else if assigns(&o.assign_gtids_to_anonymous_transactions) {
            ER_ASSIGN_GTIDS_TO_ANONYMOUS_TRANSACTIONS_REQUIRES_GTID_MODE_ON
        } else if on(o.gtid_only) {
            ER_CHANGE_REPLICATION_SOURCE_NO_OPTIONS_FOR_GTID_ONLY
        } else if on(o.source_connection_auto_failover) {
            ER_RPL_ASYNC_RECONNECT_GTID_MODE_OFF
        } else {
            0
        };
        if code != 0 {
            return Err(thd.my_error(code, &name));
        }
    }
    let (mi, rli) = (channel.mi.lock(), channel.rli.lock());
    let auto_position = o.auto_position.unwrap_or(mi.auto_position);
    let row_format = o.require_row_format.unwrap_or(rli.require_row_format);
    let failover = o
        .source_connection_auto_failover
        .unwrap_or(mi.source_connection_auto_failover);
    let gtid_only = o.gtid_only.unwrap_or(mi.gtid_only);
    let assigning = match &o.assign_gtids_to_anonymous_transactions {
        None => rli.assign_gtids != AssignGtids::Off,
        given => assigns(given),
    };
    let has_place =
        o.log_file_name.is_some() || o.pos.is_some() || o.relay_log_name.is_some() || o.relay_log_pos.is_some();
    let no_auto_position = mi.auto_position && o.auto_position == Some(false);
    let no_row_format = rli.require_row_format && o.require_row_format == Some(false);
    drop((mi, rli));
    let code = if has_place && auto_position {
        ER_BAD_REPLICA_AUTO_POSITION
    } else if assigning && auto_position {
        ER_CANT_COMBINE_ANONYMOUS_TO_GTID_AND_AUTOPOSITION
    } else if on(o.gtid_only) && !(auto_position && row_format) {
        ER_CHANGE_REPLICATION_SOURCE_NO_OPTIONS_FOR_GTID_ONLY
    } else if on(o.source_connection_auto_failover) && !auto_position {
        ER_RPL_ASYNC_RECONNECT_AUTO_POSITION_OFF
    } else if o.host.as_ref().is_some_and(|h| h.is_empty()) {
        return Err(thd.my_error(ER_WRONG_ARGUMENTS, &["SOURCE_HOST".into()]));
    } else if no_auto_position && failover {
        ER_DISABLE_AUTO_POSITION_REQUIRES_ASYNC_RECONNECT_OFF
    } else if no_auto_position && gtid_only {
        ER_CHANGE_REP_SOURCE_CANT_DISABLE_AUTO_POSITION_WITH_GTID_ONLY
    } else if no_row_format && gtid_only {
        ER_CHANGE_REP_SOURCE_CANT_DISABLE_REQ_ROW_FORMAT_WITH_GTID_ONLY
    } else if o.repl_ignore_server_ids.as_ref().is_some_and(|ids| !ids.is_empty()) && mode == gtid_mode::ON {
        let what = "CHANGE REPLICATION SOURCE TO ... IGNORE_SERVER_IDS='...' when @@GLOBAL.GTID_MODE = ON";
        return Err(thd.my_error(
            ER_REPLICA_CHANNEL_OPERATION_NOT_ALLOWED,
            &[what.into(), channel.name.as_str().into()],
        ));
    } else {
        return Ok(());
    };
    Err(thd.my_error(code, &name))
}

/// `validate_compression_attributes`
fn check_compression(thd: &mut Thd, channel: &str, o: &LexSourceInfo) -> Result<(), Reported> {
    if let Some(list) = &o.compression_algorithm {
        let list = string(list);
        let names: Vec<_> = list.split(',').map(str::trim).collect();
        let known = |n: &&str| ["zlib", "zstd", "uncompressed"].contains(&n.to_ascii_lowercase().as_str());
        if names.len() > 3 {
            return Err(thd.my_error(ER_WRONG_COMPRESSION_ALGORITHM_CLIENT, &[(&list).into()]));
        }
        if !names.iter().all(known) {
            let args = [(&list).into(), channel.into()];
            return Err(thd.my_error(ER_CHANGE_SOURCE_WRONG_COMPRESSION_ALGORITHM_CLIENT, &args));
        }
    }
    match o.zstd_compression_level {
        Some(level) if !(1..=22).contains(&level) => Err(thd.my_error(
            ER_CHANGE_SOURCE_WRONG_COMPRESSION_LEVEL_CLIENT,
            &[level.into(), channel.into()],
        )),
        _ => Ok(()),
    }
}

/// `change_receive_options`
fn change_receive_options(thd: &mut Thd, mi: &mut MasterInfo, o: &LexSourceInfo) -> Result<(), Reported> {
    let other_host = o.host.as_ref().is_some_and(|h| string(h) != mi.host);
    if other_host || o.port.is_some_and(|p| p != mi.port) {
        mi.master_uuid.clear();
        mi.master_id = 0;
    }
    if (o.host.is_some() || o.port.is_some()) && o.log_file_name.is_none() && o.pos.is_none() {
        mi.init_master_log_pos();
    }
    if let Some(name) = &o.log_file_name {
        mi.log_name = string(name);
    }
    if let Some(pos) = o.pos {
        mi.log_pos = pos;
    } else if o.log_file_name.is_some() {
        thd.push_warning(Severity::Warning, ER_WARN_ONLY_SOURCE_LOG_FILE_NO_POS, &[]);
    }
    if o.user.is_some() || o.password.is_some() {
        thd.push_warning(Severity::Note, ER_INSECURE_PLAIN_TEXT, &[]);
        thd.push_warning(Severity::Note, ER_INSECURE_CHANGE_SOURCE, &[]);
    }
    for (to, from) in [
        (&mut mi.host, &o.host),
        (&mut mi.user, &o.user),
        (&mut mi.password, &o.password),
        (&mut mi.bind_addr, &o.bind_addr),
        (&mut mi.network_namespace, &o.network_namespace),
        (&mut mi.public_key_path, &o.public_key_path),
        (&mut mi.ssl_ca, &o.ssl_ca),
        (&mut mi.ssl_capath, &o.ssl_capath),
        (&mut mi.tls_version, &o.tls_version),
        (&mut mi.ssl_cert, &o.ssl_cert),
        (&mut mi.ssl_cipher, &o.ssl_cipher),
        (&mut mi.ssl_key, &o.ssl_key),
        (&mut mi.ssl_crl, &o.ssl_crl),
        (&mut mi.ssl_crlpath, &o.ssl_crlpath),
        (&mut mi.compression_algorithm, &o.compression_algorithm),
    ] {
        if let Some(from) = from {
            *to = string(from);
        }
    }
    macro_rules! take {
        ($($to:ident = $from:ident),*) => { $(if let Some(value) = o.$from { mi.$to = value; })* };
    }
    take!(
        port = port,
        connect_retry = connect_retry,
        retry_count = retry_count,
        ssl = ssl,
        ssl_verify_server_cert = ssl_verify_server_cert,
        get_public_key = get_public_key,
        zstd_compression_level = zstd_compression_level
    );
    if let Some(suites) = &o.tls_ciphersuites {
        mi.tls_ciphersuites = suites.as_ref().map(string);
    }
    if let Some(period) = o.heartbeat_period {
        mi.heartbeat_period = period;
    } else if o.host.is_some() || o.port.is_some() {
        mi.heartbeat_period = MasterInfo::default_heartbeat_period();
        mi.received_heartbeats = 0;
        mi.last_heartbeat = 0;
    }
    if let Some(ids) = &o.repl_ignore_server_ids {
        let mut ids = ids.clone();
        let own = GLOBAL.server_id.get();
        if ids.contains(&own) && session::mysqld_options::OPT.replicate_same_server_id.get() {
            return Err(thd.my_error(ER_REPLICA_IGNORE_SERVER_IDS, &[own.into()]));
        }
        ids.sort_unstable();
        ids.dedup();
        mi.ignore_server_ids = ids;
    }
    Ok(())
}

/// `change_execute_options`, and what belongs to both threads
fn change_execute_options(
    thd: &mut Thd,
    channel: &Channel,
    rli: &mut RelayLogInfo,
    o: &LexSourceInfo,
) -> Result<(), Reported> {
    if let Some(user) = &o.privilege_checks_user {
        rli.privilege_checks_user = match user {
            None => None,
            Some((user, host)) => {
                let (user, host) = (string(user), string(host));
                let id = session::security_ctx::AuthId::new(user.as_str(), host.as_str());
                let known = auth::acl_read().is_some_and(|acl| acl.find_user(&id).is_some());
                if !known {
                    let args = [channel.name.as_str().into(), (&user).into(), (&host).into()];
                    return Err(thd.my_error(ER_CLIENT_PRIVILEGE_CHECKS_USER_DOES_NOT_EXIST, &args));
                }
                Some((user, host))
            }
        };
    }
    if let Some(require) = o.require_row_format {
        rli.require_row_format = require;
    }
    if let Some(check) = o.require_table_primary_key_check {
        rli.require_table_primary_key_check = match check {
            PrimaryKeyCheck::Stream => PkCheck::Stream,
            PrimaryKeyCheck::On => PkCheck::On,
            PrimaryKeyCheck::Off => PkCheck::Off,
            PrimaryKeyCheck::Generate => PkCheck::Generate,
        };
    }
    if let Some(name) = &o.relay_log_name {
        rli.relay_log_name = channel.relay_log.log_name_of(&string(name));
        rli.is_master_pos_invalid = true;
    }
    if let Some(pos) = o.relay_log_pos {
        rli.relay_log_pos = pos;
        rli.is_master_pos_invalid = true;
    }
    if let Some(delay) = o.sql_delay {
        rli.sql_delay = delay as u32;
    }
    Ok(())
}

/// `change_master`
fn change_source(thd: &mut Thd, channel: &Channel, o: &LexSourceInfo) -> Result<(), Reported> {
    let _one = channel.statement.lock();
    let running = threads_of(channel);
    let (receive, execute, both) = kinds_of_options(o);
    let must_stop = if both && running != 0 || receive && execute && running == IO | SQL {
        Some(ER_REPLICA_CHANNEL_MUST_STOP)
    } else if receive && running & IO != 0 {
        Some(ER_REPLICA_CHANNEL_IO_THREAD_MUST_STOP)
    } else if execute && running & SQL != 0 {
        Some(ER_REPLICA_CHANNEL_SQL_THREAD_MUST_STOP)
    } else {
        None
    };
    if let Some(code) = must_stop {
        return Err(thd.my_error(code, &[channel.name.as_str().into()]));
    }
    check_options(thd, channel, o)?;
    check_compression(thd, &channel.name, o)?;
    let purge = running == 0 && o.relay_log_name.is_none() && o.relay_log_pos.is_none();
    thd.enter_stage(stage_changing_source);
    load(thd, channel, purge)?;
    let mut mi = channel.mi.lock();
    let saved = mi.clone();
    {
        let mut rli = channel.rli.lock();
        if let Some(auto_position) = o.auto_position {
            mi.auto_position = auto_position;
        }
        if let Some(failover) = o.source_connection_auto_failover {
            mi.source_connection_auto_failover = failover;
        }
        if let Some(gtid_only) = o.gtid_only {
            mi.gtid_only = gtid_only;
        }
        if let Some(assign) = &o.assign_gtids_to_anonymous_transactions {
            if *assign != AnonymousToGtid::Off {
                let code = ER_USING_ASSIGN_GTIDS_TO_ANONYMOUS_TRANSACTIONS_AS_LOCAL_OR_UUID;
                thd.push_warning(Severity::Note, code, &[]);
            }
            rli.assign_gtids = match assign {
                AnonymousToGtid::Off => AssignGtids::Off,
                AnonymousToGtid::Local => AssignGtids::Local(text(GLOBAL.server_uuid.get())),
                AnonymousToGtid::Uuid(uuid) => AssignGtids::Uuid(string(uuid).to_lowercase()),
            };
        }
        change_execute_options(thd, channel, &mut rli, o)?;
        if receive {
            change_receive_options(thd, &mut mi, o)?;
        }
        if purge && o.host.is_none() && o.port.is_none() && o.log_file_name.is_none() && o.pos.is_none() {
            // What was received and not applied comes once more.
            mi.log_pos = rli.master_log_pos.max(BIN_LOG_HEADER_SIZE);
            mi.log_name.clone_from(&rli.master_log_name);
        }
    }
    if receive {
        log_err!(
            SYSTEM_LEVEL,
            ER_REPLICA_CHANGE_SOURCE_TO_EXECUTED,
            &format!(" FOR CHANNEL '{}'", channel.name),
            &saved.host,
            saved.port,
            &saved.log_name,
            saved.log_pos,
            &saved.bind_addr,
            &mi.host,
            mi.port,
            &mi.log_name,
            mi.log_pos,
            &mi.bind_addr
        );
    }
    if running & IO == 0 && channel.flush_mi(&mi).is_err() {
        let why = "Failed to flush connection metadata repository";
        return Err(thd.my_error(ER_RELAY_LOG_INIT, &[why.into()]));
    }
    if running & SQL != 0 {
        return Ok(());
    }
    if purge {
        thd.enter_stage(stage_purging_old_relay_logs);
        purge_relay_logs(thd, channel, false)?;
        let mut rli = channel.rli.lock();
        rli.master_log_name.clone_from(&mi.log_name);
        rli.master_log_pos = mi.log_pos;
    }
    let mut rli = channel.rli.lock();
    if !purge && !channel.relay_log.logs().contains(&rli.relay_log_name) {
        let why = format!(
            "Could not find target log file mentioned in applier metadata in the index file '{}' during relay log initialization",
            channel.relay_log.index_name()
        );
        return Err(thd.my_error(ER_RELAY_LOG_INIT, &[(&why).into()]));
    }
    if rli.master_log_name.is_empty() {
        rli.master_log_pos = 0;
    }
    rli.abort_pos_wait += 1;
    *channel.sql.error.lock() = LastError::default();
    *channel.worker.lock() = Default::default();
    let flushed = channel.flush_rli(&rli);
    channel.data_cond.notify_all();
    flushed.map_err(|_| thd.my_error(ER_RELAY_LOG_INIT, &["Failed to flush relay info file.".into()]))
}

/// `change_master_cmd`
fn change_master_cmd(thd: &mut Thd, o: &LexSourceInfo, name: Option<&LexString>) -> Result<(), Reported> {
    check_admin(thd)?;
    check_configured(thd)?;
    let given = name.map(string);
    if given.is_none() && rpl_msr::all().len() > 1 {
        return Err(thd.my_error(ER_REPLICA_MULTIPLE_CHANNELS_CMD, &[]));
    }
    let name = given.unwrap_or_default();
    let channel = match rpl_msr::get(&name) {
        Some(channel) => channel,
        None => {
            // `check_table_name`
            if name.chars().count() > 64 || name.ends_with(' ') {
                return Err(thd.my_error(ER_REPLICA_CHANNEL_NAME_INVALID_OR_TOO_LONG, &[]));
            }
            rpl_msr::add(&name).ok_or_else(|| thd.my_error(ER_REPLICA_MAX_CHANNELS_EXCEEDED, &[]))?
        }
    };
    let configure_filters = !channel.is_configured();
    change_source(thd, &channel, o)?;
    if configure_filters {
        channel.rli.lock().filter.copy_global(&GLOBAL_FILTER.lock());
    }
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// `change_rpl_filter`
fn change_filter(thd: &mut Thd, filters: &[ReplicationFilter], name: Option<&LexString>) -> Result<(), Reported> {
    check_admin(thd)?;
    let channels = match name {
        None => rpl_msr::all().into_iter().filter(|c| c.is_configured()).collect(),
        Some(name) => {
            let channel = rpl_msr::get(&string(name)).filter(|c| c.is_configured());
            vec![channel.ok_or_else(|| thd.my_error(ER_REPLICA_CONFIGURATION, &[]))?]
        }
    };
    for channel in &channels {
        if channel.sql.running() != Running::No {
            let args = [channel.name.as_str().into()];
            return Err(thd.my_error(ER_REPLICA_CHANNEL_SQL_THREAD_MUST_STOP, &args));
        }
    }
    let by = match name {
        None => ConfiguredBy::ChangeReplicationFilter,
        Some(_) => ConfiguredBy::ChangeReplicationFilterForChannel,
    };
    channels
        .iter()
        .for_each(|channel| channel.rli.lock().filter.change(filters, by));
    if name.is_none() {
        GLOBAL_FILTER.lock().change(filters, by);
    }
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// `init_until_option`
fn until_of(thd: &mut Thd, channel: &Channel, until: Option<&LexSourceInfo>) -> Result<Until, Reported> {
    let Some(o) = until else { return Ok(Until::None) };
    if let Some(gtid) = &o.gtid {
        let set = GtidSet::parse(&gtid.gtid)
            .map_err(|_| thd.my_error(ER_BAD_REPLICA_UNTIL_COND, &[]))?
            .set;
        return Ok(match gtid.after {
            true => Until::AfterGtids(set),
            false => Until::BeforeGtids(set),
        });
    }
    if o.until_after_gaps {
        return Ok(Until::AfterMtsGaps);
    }
    let bad = |thd: &mut Thd| thd.my_error(ER_BAD_REPLICA_UNTIL_COND, &[]);
    let name = |name: &Option<LexString>| name.as_ref().map(string).unwrap_or_default();
    let until = match o.pos {
        Some(pos) => Until::SourcePos(name(&o.log_file_name), pos),
        None => Until::RelayPos(
            channel.relay_log.log_name_of(&name(&o.relay_log_name)),
            o.relay_log_pos.unwrap_or(BIN_LOG_HEADER_SIZE),
        ),
    };
    let number = |n: &str| n.rsplit_once('.').is_some_and(|(_, n)| n.parse::<u64>().is_ok());
    if matches!(until, Until::SourcePos(..)) && !number(until.log().0) {
        return Err(bad(thd));
    }
    Ok(until)
}

/// `check_replica_configuration_errors`
fn check_can_start(thd: &mut Thd, channel: &Channel, threads: u32) -> Result<(), Reported> {
    let for_channel = channel.for_channel_str();
    let (mi, rli) = (channel.mi.lock(), channel.rli.lock());
    let mode = gtid_mode::get();
    let code = if mode == gtid_mode::ON {
        if mi.ignore_server_ids.is_empty() {
            return Ok(());
        }
        let args = [
            channel.name.as_str().into(),
            "IGNORE_SERVER_IDS are configured along with GTID MODE = ON".into(),
        ];
        return Err(thd.my_error(ER_START_REPLICA_CHANNEL_INVALID_CONFIGURATION, &args));
    } else if mi.auto_position && threads & IO != 0 && mode == gtid_mode::OFF {
        ER_CANT_USE_AUTO_POSITION_WITH_GTID_MODE_OFF
    } else if mi.source_connection_auto_failover {
        ER_RPL_ASYNC_RECONNECT_GTID_MODE_OFF
    } else if mi.gtid_only {
        ER_CANT_USE_GTID_ONLY_WITH_GTID_MODE_NOT_ON
    } else if rli.assign_gtids != AssignGtids::Off {
        ER_CANT_USE_ANONYMOUS_TO_GTID_WITH_GTID_MODE_NOT_ON
    } else {
        return Ok(());
    };
    Err(thd.my_error(code, &[(&for_channel).into()]))
}

/// `start_slave_threads`
fn start_threads(channel: &Arc<Channel>, threads: u32) -> std::io::Result<()> {
    let start = |bit: u32| {
        let own = channel.clone();
        let (runner, name, type_) = match bit {
            IO => (
                &channel.io,
                ("rpl_rca_io", "thread/sql/replica_io"),
                ThreadType::SlaveIo,
            ),
            _ => (
                &channel.sql,
                ("rpl_rca_sql", "thread/sql/replica_sql"),
                ThreadType::SlaveSql,
            ),
        };
        let id = runner.lock().id;
        crate::spawn(name, type_, move |thd| {
            if bit == IO {
                own.io.started(thd.shared.clone(), Running::Connecting);
                rpl_receiver::handle_slave_io(thd, &own);
                own.io.ended();
            } else {
                own.sql.started(thd.shared.clone(), Running::Yes);
                rpl_applier::handle_slave_sql(thd, &own);
                own.sql.ended();
                own.data_cond.notify_all();
            }
        })?;
        runner.wait_started(id);
        Ok(())
    };
    [IO, SQL]
        .into_iter()
        .filter(|bit| threads & bit != 0)
        .try_for_each(start)
}

/// `start_slave`, of one channel
fn start_channel(thd: &mut Thd, channel: &Arc<Channel>, start: &StartReplica) -> Result<(), Reported> {
    let _one = channel.statement.lock();
    if start.connection.user.is_some() || start.connection.password.is_some() {
        thd.push_warning(Severity::Note, ER_INSECURE_PLAIN_TEXT, &[]);
    }
    let wanted = if start.thread_options == 0 {
        IO | SQL
    } else {
        start.thread_options
    };
    let threads = !threads_of(channel) & wanted;
    if threads == 0 {
        let args = [channel.name.as_str().into()];
        thd.push_warning(Severity::Note, ER_REPLICA_CHANNEL_WAS_RUNNING, &args);
        return Ok(());
    }
    load(thd, channel, false)?;
    if channel.mi.lock().host.is_empty() && threads & IO != 0 {
        return Err(thd.my_error(ER_BAD_REPLICA, &[]));
    }
    if threads & IO != 0 {
        let mut mi = channel.mi.lock();
        mi.start_user = start.connection.user.as_ref().map(string);
        mi.start_password = start.connection.password.as_ref().map(string);
    }
    if threads & SQL != 0 {
        let until = until_of(thd, channel, start.until.as_deref())?;
        let mut rli = channel.rli.lock();
        if rli.assign_gtids != AssignGtids::Off || gtid_mode::get() != gtid_mode::ON {
            rli.skip_counter = GLOBAL.sql_replica_skip_counter.get().into();
        }
        GLOBAL.sql_replica_skip_counter.set(0);
        rli.until = until;
        rli.number_of_workers = RelayLogInfo::workers_wanted() as u32;
        *channel.worker.lock() = Default::default();
    } else if start.until.is_some() {
        thd.push_warning(Severity::Note, ER_UNTIL_COND_IGNORED, &[]);
    }
    let started = check_can_start(thd, channel, threads).and_then(|()| {
        if GLOBAL.server_id.get() == 0 {
            return Err(thd.my_error(ER_BAD_REPLICA, &[]));
        }
        start_threads(channel, threads).map_err(|_| thd.my_error(ER_REPLICA_THREAD, &[]))
    });
    if started.is_err() {
        channel.mi.lock().reset_start_info();
    }
    started
}

/// The channels that a statement without a name is about
fn channels_of(thd: &mut Thd, name: Option<&[u8]>) -> Result<Vec<Arc<Channel>>, Reported> {
    match name {
        Some(name) => {
            let name = String::from_utf8_lossy(name).into_owned();
            let channel = rpl_msr::get(&name);
            Ok(vec![channel.ok_or_else(|| no_channel(thd, &name))?])
        }
        None => {
            let all = rpl_msr::all();
            Ok(if all.len() == 1 {
                all
            } else {
                all.into_iter().filter(|c| c.is_configured()).collect()
            })
        }
    }
}

/// `start_slave_cmd`
fn start_replica(thd: &mut Thd, start: &StartReplica) -> Result<(), Reported> {
    check_admin(thd)?;
    check_configured(thd)?;
    let several = rpl_msr::all().len() > 1 && start.opt_channel_name.is_none();
    if several && start.until.is_some() {
        return Err(thd.my_error(ER_REPLICA_MULTIPLE_CHANNELS_CMD, &[]));
    }
    if several && GLOBAL.sql_replica_skip_counter.get() > 0 && start.thread_options & IO == 0 {
        return Err(thd.my_error(ER_REPLICA_CHANNEL_SQL_SKIP_COUNTER, &[]));
    }
    let mut result = Ok(());
    for channel in channels_of(thd, start.opt_channel_name.as_deref())? {
        if let Err(r) = start_channel(thd, &channel, start) {
            if several {
                let code = ER_RPL_REPLICA_CANT_START_REPLICA_FOR_CHANNEL;
                log_err!(ERROR_LEVEL, code, &channel.name);
            }
            result = Err(r);
        }
    }
    result?;
    thd.my_ok(0, 0, b"");
    Ok(())
}

/// `stop_slave_cmd`, `stop_slave`
fn stop_replica(thd: &mut Thd, threads: u32, name: Option<&LexString>) -> Result<(), Reported> {
    check_admin(thd)?;
    check_configured(thd)?;
    let mut result = Ok(());
    for channel in channels_of(thd, name.map(|n| &n[..]))? {
        let _one = channel.statement.lock();
        thd.enter_stage(stage_killing_replica);
        let wanted = if threads == 0 { IO | SQL } else { threads };
        let running = threads_of(&channel) & wanted;
        if running == 0 {
            let args = [channel.name.as_str().into()];
            thd.push_warning(Severity::Note, ER_REPLICA_CHANNEL_WAS_NOT_RUNNING, &args);
            continue;
        }
        let timeout = Duration::from_secs(GLOBAL.rpl_stop_replica_timeout.get());
        for (bit, runner, code) in [
            (SQL, &channel.sql, ER_STOP_REPLICA_SQL_THREAD_TIMEOUT),
            (IO, &channel.io, ER_STOP_REPLICA_IO_THREAD_TIMEOUT),
        ] {
            if running & bit != 0 && !runner.stop(timeout) {
                thd.push_warning(Severity::Note, code, &[]);
                result = Err(thd.my_error(code, &[]));
                break;
            }
        }
    }
    result?;
    thd.my_ok(0, 0, b"");
    Ok(())
}

fn is_of(channel: &str, place: usize) -> impl Fn(&[InfoValue]) -> bool {
    let name = channel.to_lowercase();
    move |row: &[InfoValue]| row[place].text().is_some_and(|n| n.to_lowercase() == name)
}

/// `reset_slave`, of one channel
fn reset_channel(thd: &mut Thd, channel: &Channel, all: bool) -> Result<(), Reported> {
    let _one = channel.statement.lock();
    if threads_of(channel) != 0 {
        return Err(thd.my_error(ER_REPLICA_CHANNEL_MUST_STOP, &[channel.name.as_str().into()]));
    }
    let delete_only = all && !channel.name.is_empty();
    let was_used = channel.rli.lock().inited || channel.mi.lock().inited;
    if was_used {
        purge_relay_logs(thd, channel, delete_only)?;
    }
    for runner in [&channel.io, &channel.sql] {
        *runner.error.lock() = LastError::default();
    }
    *channel.worker.lock() = Default::default();
    let unknown = |thd: &mut Thd| thd.my_error(ER_UNKNOWN_ERROR, &[]);
    let mut mi = channel.mi.lock();
    let mut rli = channel.rli.lock();
    let gone = delete_info(rpl_mi::TABLE, is_of(&channel.name, rpl_mi::CHANNEL));
    gone.map_err(|_| unknown(thd))?;
    rli.sql_delay = 0;
    if all {
        let gone = delete_info(rpl_rli::TABLE, is_of(&channel.name, rpl_rli::CHANNEL));
        gone.map_err(|_| unknown(thd))?;
        channel.relay_log.close();
        drop((mi, rli));
        rpl_msr::delete(&channel.name);
        return Ok(());
    }
    mi.init_master_log_pos();
    mi.master_uuid.clear();
    if mi.inited || mi.reset {
        (mi.inited, mi.reset) = (true, false);
        channel.flush_mi(&mi).map_err(|_| unknown(thd))?;
    }
    let kept = if rli.keeps_settings() {
        // `clear_info`
        let mut row = rli.row(&channel.name);
        row[1..rpl_rli::CHANNEL].fill(InfoValue::Null);
        sql::rpl_sys_table_access::write_info(rpl_rli::TABLE, &row)
    } else {
        delete_info(rpl_rli::TABLE, is_of(&channel.name, rpl_rli::CHANNEL))
    };
    kept.map_err(|_| unknown(thd))
}

/// `%y%m%d %H:%M:%S`, in the time of the server; nothing for no error
fn timestamp(thd: &mut Thd, micros: u64) -> String {
    if micros == 0 {
        return String::new();
    }
    let t = thd.time_zone().gmt_sec_to_TIME((micros / 1_000_000) as i64);
    format!(
        "{:02}{:02}{:02} {:02}:{:02}:{:02}",
        t.year % 100,
        t.month,
        t.day,
        t.hour,
        t.minute,
        t.second
    )
}

/// The state of a thread, as the list of processes has it
fn state_of(runner: &rpl_msr::Runner) -> &'static str {
    let run = runner.lock();
    run.thd.as_ref().and_then(|thd| thd.stage().name()).unwrap_or_default()
}

/// `show_slave_status_send_data`
fn send_status(thd: &mut Thd, protocol: &mut Protocol, channel: &Channel, gtids: [&str; 2]) -> Result<(), Reported> {
    let (io_state, sql_state) = (state_of(&channel.io), state_of(&channel.sql));
    let (io, sql) = (channel.io.running(), channel.sql.running());
    let (io_error, sql_error) = (channel.io.error.lock().clone(), channel.sql.error.lock().clone());
    let times = [timestamp(thd, io_error.time), timestamp(thd, sql_error.time)];
    let space = channel.relay_log.space();
    let mi = channel.mi.lock().clone();
    let rli = channel.rli.lock();
    let yes = |b: bool| if b { "Yes" } else { "No" };
    protocol.start_row();
    let p = &mut *protocol;
    fn put(p: &mut Protocol, text: impl AsRef<[u8]>) {
        p.store_string(text.as_ref(), my_charset_bin);
    }
    let long = |p: &mut Protocol, n: i64| p.store_long(n, 0);
    let longlong = |p: &mut Protocol, n: u64| p.store_longlong(n as i64, true, 0);
    put(p, io_state);
    put(p, &mi.host);
    put(p, mi.get_user());
    long(p, mi.port.into());
    long(p, mi.connect_retry.into());
    put(p, &mi.log_name);
    longlong(p, mi.log_pos);
    put(p, rli.relay_log_name.rsplit('/').next().unwrap_or_default());
    longlong(p, rli.relay_log_pos);
    put(p, &rli.master_log_name);
    put(
        p,
        match io {
            Running::Yes => "Yes",
            Running::Connecting => "Connecting",
            Running::No => "No",
        },
    );
    put(p, yes(sql != Running::No));
    let f = &rli.filter;
    for list in [
        &f.do_db,
        &f.ignore_db,
        &f.do_table,
        &f.ignore_table,
        &f.wild_do_table,
        &f.wild_ignore_table,
    ] {
        put(p, list.join(&b','));
    }
    long(p, sql_error.number.into());
    put(p, &sql_error.message);
    long(p, rli.skip_counter as i64);
    longlong(p, rli.master_log_pos);
    longlong(p, space);
    put(p, rli.until.name());
    put(p, rli.until.log().0);
    longlong(p, rli.until.log().1);
    put(p, yes(mi.ssl));
    for text in [&mi.ssl_ca, &mi.ssl_capath, &mi.ssl_cert, &mi.ssl_cipher, &mi.ssl_key] {
        put(p, text);
    }
    if sql == Running::No {
        p.store_null();
    } else if mi.log_pos == rli.master_log_pos && mi.log_name == rli.master_log_name {
        match io {
            Running::Yes => longlong(p, 0),
            _ => p.store_null(),
        }
    } else {
        let now = (my_micro_time() / 1_000_000) as i64;
        let behind = match rli.last_master_timestamp {
            0 => 0,
            time => (now - time - mi.clock_diff_with_master).max(0),
        };
        longlong(p, behind as u64);
    }
    put(p, yes(mi.ssl_verify_server_cert));
    long(p, io_error.number.into());
    put(p, &io_error.message);
    long(p, sql_error.number.into());
    put(p, &sql_error.message);
    let ids = mi.ignore_server_ids.iter().map(u64::to_string);
    put(p, ids.collect::<Vec<_>>().join(", "));
    long(p, mi.master_id.into());
    put(p, &mi.master_uuid);
    put(p, "mysql.slave_master_info");
    long(p, rli.sql_delay.into());
    let now = my_micro_time() / 1_000_000;
    if Some(sql_state) == stage_sql_thd_waiting_until_delay.name() {
        long(p, rli.sql_delay_end.saturating_sub(now) as i64);
    } else {
        p.store_null();
    }
    put(p, sql_state);
    longlong(p, mi.retry_count);
    put(p, &mi.bind_addr);
    put(p, &times[0]);
    put(p, &times[1]);
    put(p, &mi.ssl_crl);
    put(p, &mi.ssl_crlpath);
    put(p, gtids[0]);
    put(p, gtids[1]);
    long(p, mi.auto_position.into());
    put(p, f.rewrite_text());
    put(p, &channel.name);
    put(p, &mi.tls_version);
    put(p, &mi.public_key_path);
    long(p, mi.get_public_key.into());
    put(p, &mi.network_namespace);
    drop(rli);
    protocol.end_row(thd)
}

/// `show_slave_status_cmd`
fn show_replica_status(command: Command, name: Option<&LexString>) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    check_global_access(thd, SUPER_ACL | REPL_CLIENT_ACL)?;
    let channels = match name {
        None => rpl_msr::all(),
        Some(name) => channels_of(thd, Some(name))?,
    };
    let executed = gtid_state().executed_gtids.to_string();
    let retrieved: Vec<_> = channels.iter().map(|c| c.rli.lock().retrieved.to_string()).collect();
    let longest = retrieved.iter().map(String::len).max().unwrap_or(0);
    let columns = show_slave_status_metadata([longest as u32, executed.len() as u32]);
    protocol.send_result_metadata(thd, columns, SEND_NUM_ROWS | SEND_EOF)?;
    for (channel, retrieved) in channels.iter().zip(&retrieved) {
        if channel.is_configured() {
            send_status(thd, protocol, channel, [retrieved, &executed])?;
        }
    }
    thd.my_eof();
    Ok(())
}

impl sql::rpl_replica::Replication for Statements {
    fn execute(&self, command: Command, statement: Statement) -> Result<(), Reported> {
        let thd = command.thd;
        match statement {
            Statement::ChangeReplicationSource {
                options,
                opt_channel_name,
            } => change_master_cmd(thd, &options, opt_channel_name.as_ref()),
            Statement::ChangeReplicationFilter {
                filters,
                opt_channel_name,
            } => change_filter(thd, &filters, opt_channel_name.as_ref()),
            Statement::StartReplica(start) => start_replica(thd, &start),
            Statement::StopReplica {
                thread_options,
                opt_channel_name,
            } => stop_replica(thd, thread_options, opt_channel_name.as_ref()),
            _ => unreachable!("`sql` sends only the ones above"),
        }
    }

    fn binlog_statement(&self, thd: &mut Thd, argument: &[u8]) -> Result<(), Reported> {
        crate::sql_binlog::binlog_statement(thd, argument)
    }

    /// `reset_slave_cmd`
    fn reset_replica(&self, thd: &mut Thd, name: Option<&[u8]>, all: bool) -> Result<(), Reported> {
        check_configured(thd)?;
        let channels = match name {
            Some(name) => channels_of(thd, Some(name))?,
            None => rpl_msr::all(),
        };
        channels.iter().try_for_each(|channel| reset_channel(thd, channel, all))
    }

    fn flush_relay_logs(&self, thd: &mut Thd, name: Option<&[u8]>) -> Result<(), Reported> {
        for channel in channels_of(thd, name)? {
            let retrieved = channel.rli.lock().retrieved.clone();
            let log = &channel.relay_log;
            if let Some(mut open) = log.lock()
                && log.rotate(&mut open, None, &retrieved).is_err()
            {
                return Err(thd.my_error(ER_UNKNOWN_ERROR, &[]));
            }
        }
        Ok(())
    }

    fn show(&self, command: Command, show: PtShow) -> Result<(), Reported> {
        match show {
            PtShow::ReplicaStatus { opt_channel_name } => show_replica_status(command, opt_channel_name.as_ref()),
            PtShow::Replicas => show_replicas(command),
            PtShow::RelaylogEvents {
                opt_log_file_name,
                pos,
                opt_limit_clause,
                opt_channel_name,
            } => {
                if opt_channel_name.is_none() && rpl_msr::all().len() > 1 {
                    return Err(command.thd.my_error(ER_REPLICA_MULTIPLE_CHANNELS_CMD, &[]));
                }
                let name = opt_channel_name.as_ref().map_or(&b""[..], |n| &n[..]);
                let channel = channels_of(command.thd, Some(name))?.remove(0);
                let name_of = |name: &str| channel.relay_log.log_name_of(name);
                let log = channel.relay_log.is_open().then(|| binlog_events::ShownLog {
                    logs: channel.relay_log.logs(),
                    end: channel.relay_log.end.get(),
                    name_of: &name_of,
                    statement: "SHOW RELAYLOG EVENTS",
                });
                binlog_events::show_events(command, log, opt_log_file_name.as_deref(), pos, opt_limit_clause)
            }
            _ => unreachable!("`sql` sends only the ones above"),
        }
    }

    fn other(&self, thd: &mut Thd, protocol: &mut Protocol, command: EnumServerCommand, packet: &[u8]) -> bool {
        let done = match command {
            EnumServerCommand::RegisterSlave => {
                if register_replica(thd, packet).is_ok() {
                    thd.my_ok(0, 0, b"");
                }
                return false;
            }
            EnumServerCommand::BinlogDump => rpl_binlog_sender::com_binlog_dump(thd, protocol, packet),
            EnumServerCommand::BinlogDumpGtid => rpl_binlog_sender::com_binlog_dump_gtid(thd, protocol, packet),
            _ => Err(thd.my_error(ER_UNKNOWN_COM_ERROR, &[])),
        };
        unregister_replica(thd);
        // One that may not ask for the log keeps its connection.
        done.is_ok()
    }
}

/// `init_replica`: the channels that the tables know come back, and without `--skip-replica-start` they start.
pub fn init_replica() {
    let _ = sql::rpl_replica::REPLICATION.set(&Statements);
    session::sys_vars_hooks::register_check(
        "check_pseudo_replica_mode",
        crate::sql_binlog::check_pseudo_replica_mode,
    );
    crate::performance_schema::init();
    crate::rpl_async_conn_failover::init();
    let _ = item::item_gtid_func::WAIT_FOR_POS.set(|thd, (log, pos), timeout, name| {
        let name = name.map_or(String::new(), |n| String::from_utf8_lossy(n).into_owned());
        let channel = rpl_msr::get(&name)?;
        crate::rpl_wait::wait_for_pos(thd, &channel, &String::from_utf8_lossy(log), pos, timeout)
    });
    let mut known = BTreeMap::new();
    for row in read_info(rpl_mi::TABLE).unwrap_or_default() {
        if let Some((name, mi)) = MasterInfo::from_row(&row) {
            known.insert(name, mi);
        }
    }
    // Most servers are no replica: their start does not pay for the second table.
    if known.is_empty() {
        return;
    }
    let applied = read_info(rpl_rli::TABLE).unwrap_or_default();
    for (name, mi) in known {
        let Some(channel) = rpl_msr::get(&name).or_else(|| rpl_msr::add(&name)) else {
            continue;
        };
        *channel.mi.lock() = mi;
        let row = applied.iter().find(|row| is_of(&name, rpl_rli::CHANNEL)(row));
        let recovers = GLOBAL.relay_log_recovery.get();
        if let Some(row) = row {
            let mut rli = channel.rli.lock();
            rli.read_row(row);
            if recovers {
                // `recover_relay_log`: what was received and not applied is asked for again.
                let mut mi = channel.mi.lock();
                mi.log_name.clone_from(&rli.master_log_name);
                mi.log_pos = rli.master_log_pos.max(BIN_LOG_HEADER_SIZE);
                let _ = channel.flush_mi(&mi);
                rli.relay_log_name.clear();
            }
        }
        if init_rli(&channel, recovers).is_err() {
            let code = ER_RPL_REPLICA_FAILED_TO_CREATE_OR_RECOVER_INFO_REPOSITORIES;
            log_err!(ERROR_LEVEL, code);
            log_err!(INFORMATION_LEVEL, ER_REPLICA_NOT_STARTED_ON_SOME_CHANNELS);
            continue;
        }
        let (mi, rli) = (channel.mi.lock(), channel.rli.lock());
        if gtid_mode::get() == gtid_mode::OFF && mi.auto_position {
            let code = ER_RPL_REPLICA_AUTO_POSITION_IS_1_AND_GTID_MODE_IS_OFF;
            log_err!(WARNING_LEVEL, code, &name, &name);
        }
        drop((mi, rli));
        if !GLOBAL.skip_replica_start.get() && channel.is_configured() && start_threads(&channel, IO | SQL).is_err() {
            log_err!(ERROR_LEVEL, ER_RPL_REPLICA_CANT_START_REPLICA_FOR_CHANNEL, &name);
        }
    }
}

/// `end_slave`: the server stops.
pub fn end_slave() {
    for channel in rpl_msr::all() {
        let timeout = Duration::from_secs(60);
        channel.sql.stop(timeout);
        channel.io.stop(timeout);
        channel.relay_log.close();
    }
}
