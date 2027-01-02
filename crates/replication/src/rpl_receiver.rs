// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_replica.cc (handle_slave_io, connect_to_master, get_master_version_and_clock, queue_event, …),
// sql/rpl_trx_boundary_parser.cc.

//! The thread of a channel that receives: it asks the source for its log and keeps in the relay log what comes.

use crate::rpl_msr::{Channel, Running};
use crate::rpl_rli::AssignGtids;
use binlog::gtid_mode;
use binlog::rpl_gtid_state::gtid_state;
use binlog_event::control_events::{FormatDescriptionEvent, RotateEvent};
use binlog_event::gtid::Gtid;
use binlog_event::log_event::{Body, LogEvent};
use binlog_event::*;
use client::{CR_NET_PACKET_TOO_LARGE, ClientError, Mysql, Options, Ssl, SslParameters};
use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, SYSTEM_LEVEL, WARNING_LEVEL, log_err};
use errors::*;
use session::stages::*;
use session::sys_vars_hooks::text_of;
use session::{EnumServerCommand, GLOBAL, Thd, my_micro_time};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Why the receiver stops, or only loses its connection
enum Stop {
    /// It is asked to, or has told why.
    End,
    /// The connection is lost: `MYSQL_SLAVE_RUN_NOT_CONNECT`. The stages of waiting and of connecting again, and what failed
    Reconnect([Stage; 2], Option<ClientError>),
}

type Received<T = ()> = Result<T, Stop>;

const AFTER_REGISTRATION: [Stage; 2] = [
    stage_replica_waiting_to_reconnect_after_failed_registration_on_source,
    stage_replica_reconnecting_after_failed_registration_on_source,
];
const AFTER_DUMP: [Stage; 2] = [
    stage_replica_waiting_to_reconnect_after_failed_binlog_dump_request,
    stage_replica_reconnecting_after_failed_binlog_dump_request,
];
const AFTER_READ: [Stage; 2] = [
    stage_replica_waiting_to_reconnect_after_failed_event_read,
    stage_replica_reconnecting_after_failed_event_read,
];

/// `is_network_error`
fn is_network_error(errno: u32) -> bool {
    const CR: [u32; 6] = [2002, 2003, 2006, 2012, 2013, 2055];
    CR.contains(&errno)
        || [
            ER_CON_COUNT_ERROR,
            ER_SERVER_SHUTDOWN,
            ER_NET_READ_INTERRUPTED,
            ER_NET_WRITE_INTERRUPTED,
        ]
        .contains(&errno)
}

/// `Transaction_boundary_parser`: whether the log stands within a transaction
#[derive(Default)]
struct Boundary {
    inside: bool,
    /// Between BEGIN and COMMIT
    in_group: bool,
    gtid: Option<Gtid>,
}

/// What an event says of the end of a transaction. `None`: it is no part of one.
fn ends_transaction(body: &Body, in_group: &mut bool) -> Option<bool> {
    Some(match body {
        Body::Query(e) if e.query == b"BEGIN" || e.query.starts_with(b"XA START") => {
            *in_group = true;
            false
        }
        Body::Query(e) if e.query == b"COMMIT" || e.query == b"ROLLBACK" => true,
        Body::Query(_) => !*in_group,
        Body::Xid(_) | Body::XaPrepare(_) | Body::TransactionPayload(_) => true,
        Body::Rotate(_) | Body::FormatDescription(_) | Body::PreviousGtids(_) | Body::Stop | Body::Heartbeat(_) => {
            return None;
        }
        _ => false,
    })
}

struct Receiver<'a> {
    thd: &'a mut Thd,
    channel: &'a Arc<Channel>,
    /// `mi_description_event`: how the source writes its events, as an event and as it came
    fde: FormatDescriptionEvent,
    fde_bytes: Option<Vec<u8>>,
    /// `checksum_alg_before_fd`
    alg_before_fd: ChecksumAlg,
    boundary: Boundary,
    /// `ign_master_log_name_end`: events were passed over, of which the relay log knows nothing.
    ignored: bool,
    last_flush: Instant,
}

/// `handle_slave_io`
pub fn handle_slave_io(thd: &mut Thd, channel: &Arc<Channel>) {
    let mut receiver = Receiver {
        thd,
        channel,
        fde: FormatDescriptionEvent::new("", ChecksumAlg::Undef, 0),
        fde_bytes: None,
        alg_before_fd: ChecksumAlg::Undef,
        boundary: Boundary::default(),
        ignored: false,
        last_flush: Instant::now(),
    };
    receiver.run();
    if receiver.ignored {
        let _ = receiver.write_rotate_to_master_pos();
    }
    let mut mi = channel.mi.lock();
    let (name, pos) = (io_rpl_log_name(&mi.log_name), mi.log_pos);
    log_err!(
        INFORMATION_LEVEL,
        ER_RPL_REPLICA_IO_THREAD_EXITING,
        &channel.for_channel_str(),
        &name,
        &pos.to_string()
    );
    mi.reset_start_info();
    let _ = channel.flush_mi(&mi);
}

/// `get_io_rpl_log_name`
pub fn io_rpl_log_name(name: &str) -> String {
    if name.is_empty() { "FIRST".into() } else { name.into() }
}

fn first_value(rows: &[client::Row]) -> Option<String> {
    let value = rows.first()?.first()?.as_ref()?;
    Some(String::from_utf8_lossy(value).into_owned())
}

impl Receiver<'_> {
    fn killed(&self) -> bool {
        self.channel.io.is_killed(&self.thd.shared)
    }

    /// `slave_sleep`; `true` when the thread is to end.
    fn sleep(&mut self, seconds: u64) -> bool {
        crate::sleep(self.thd, &self.channel.io, Duration::from_secs(seconds))
    }

    fn fatal(&self, text: &str) -> Stop {
        self.report(ER_REPLICA_FATAL_ERROR, &error!(ER_REPLICA_FATAL_ERROR, text));
        Stop::End
    }

    fn report(&self, number: u32, message: &[u8]) {
        self.channel.report_error(true, number, message);
    }

    fn run(&mut self) {
        self.thd.enter_stage(stage_connecting_to_source);
        let Some(mut mysql) = self.connect(false) else { return };
        let mut retries = 0;
        loop {
            let stop = match self.serve(&mut mysql, &mut retries) {
                Err(Stop::Reconnect(stages, error)) if !self.killed() => (stages, error),
                _ => return,
            };
            let (stages, error) = stop;
            drop(mysql);
            // `try_to_reconnect`
            self.channel.io.set_running(Running::Connecting);
            self.thd.enter_stage(stages[0]);
            retries += 1;
            let (most, wait) = {
                let mi = self.channel.mi.lock();
                (mi.retry_count, mi.connect_retry)
            };
            if retries > 1 && (most != 0 && retries > most || self.sleep(wait.into())) {
                return;
            }
            if self.killed() {
                return;
            }
            self.thd.enter_stage(stages[1]);
            if let Some(e) = error.filter(|e| e.errno != ER_NET_READ_INTERRUPTED) {
                let text = String::from_utf8_lossy(&e.text).into_owned();
                let log = io_rpl_log_name(&self.channel.mi.lock().log_name);
                log_err!(
                    INFORMATION_LEVEL,
                    ER_REPLICA_RECONNECT_FAILED,
                    &log,
                    &text,
                    &self.channel.for_channel_str()
                );
            }
            let Some(again) = self.connect(true) else { return };
            mysql = again;
        }
    }

    /// `connect_to_master`: tries as often as the channel wants it. `None`: the thread is to end.
    fn connect(&mut self, reconnect: bool) -> Option<Mysql> {
        let mi = self.channel.mi.lock().clone();
        let text = |t: Option<session::Str>| t.map_or(Vec::new(), |t| t.to_vec());
        let algorithms = match GLOBAL.replica_compressed_protocol.get() {
            true => vec!["zlib".into()],
            false => mi
                .compression_algorithm
                .split(',')
                .map(|a| a.trim().to_owned())
                .collect(),
        };
        let options = Options {
            host: mi.host.clone(),
            port: mi.port as u16,
            user: mi.get_user().as_bytes().to_vec(),
            password: mi.get_password().as_bytes().to_vec(),
            connect_timeout: GLOBAL.replica_net_timeout.get().into(),
            read_timeout: GLOBAL.replica_net_timeout.get().into(),
            max_allowed_packet: GLOBAL.replica_max_allowed_packet.get() as usize,
            public_key: (!mi.public_key_path.is_empty())
                .then(|| std::fs::read(&mi.public_key_path).ok())
                .flatten(),
            get_public_key: mi.get_public_key,
            ssl: mi.ssl.then(|| {
                let given = |text: &String| Some(text.clone()).filter(|text| !text.is_empty());
                Ssl {
                    parameters: SslParameters {
                        ca: given(&mi.ssl_ca),
                        capath: given(&mi.ssl_capath),
                        cert: given(&mi.ssl_cert),
                        key: given(&mi.ssl_key),
                        crl: given(&mi.ssl_crl),
                        crlpath: given(&mi.ssl_crlpath),
                        version: given(&mi.tls_version),
                        cipher: given(&mi.ssl_cipher),
                        ciphersuites: mi.tls_ciphersuites.clone(),
                        ..SslParameters::default()
                    },
                    verify_identity: mi.ssl_verify_server_cert,
                }
            }),
            charset: self.thd.variables.collation_server.0.into(),
            compression_algorithms: algorithms,
            zstd_compression_level: mi.zstd_compression_level,
            attributes: vec![
                ("_client_name", b"libmysql".to_vec()),
                ("_client_version", text(GLOBAL.version.get())),
                ("_pid", std::process::id().to_string().into_bytes()),
                ("program_name", b"mysqld".to_vec()),
                ("_client_role", b"binary_log_listener".to_vec()),
                (
                    "_client_replication_channel_name",
                    self.channel.name.as_bytes().to_vec(),
                ),
            ],
        };
        if mi.start_user.is_none() && !reconnect {
            log_err!(WARNING_LEVEL, ER_RPL_REPLICA_INSECURE_CHANGE_SOURCE);
        }
        if mi.get_user().is_empty() {
            self.fatal("Invalid (empty) username when attempting to connect to the source server. Connection attempt terminated.");
            return None;
        }
        let for_channel = self.channel.for_channel_str();
        let mut tries = 0;
        while !self.killed() {
            match Mysql::connect(&options, &self.thd.shared) {
                Ok(mysql) => {
                    *self.channel.io.error.lock() = Default::default();
                    if reconnect {
                        let at = (io_rpl_log_name(&mi.log_name), mi.log_pos.to_string());
                        log_err!(
                            SYSTEM_LEVEL,
                            ER_RPL_REPLICA_CONNECTED_TO_SOURCE_REPLICATION_RESUMED,
                            &for_channel,
                            mi.get_user(),
                            &mi.host,
                            mi.port,
                            &at.0,
                            &at.1
                        );
                    }
                    return Some(mysql);
                }
                Err(e) if !self.killed() => {
                    tries += 1;
                    let text = format!(
                        "Error {} to source '{}@{}:{}'. This was attempt {tries}/{}, with a delay of {} seconds between attempts. Message: {}",
                        if reconnect { "reconnecting" } else { "connecting" },
                        mi.get_user(),
                        mi.host,
                        mi.port,
                        mi.retry_count,
                        mi.connect_retry,
                        String::from_utf8_lossy(&e.text)
                    );
                    self.report(e.errno, text.as_bytes());
                    if tries == mi.retry_count || self.sleep(mi.connect_retry.into()) {
                        return None;
                    }
                }
                Err(_) => {}
            }
        }
        log_err!(INFORMATION_LEVEL, ER_RPL_REPLICA_IO_THREAD_KILLED, &for_channel);
        None
    }

    /// A question at the start. `what` is how MySQL names it when it fails.
    fn ask(&mut self, mysql: &mut Mysql, query: &str, what: &str) -> Received<Vec<client::Row>> {
        match mysql.query(query.as_bytes()) {
            Ok(rows) => Ok(rows),
            Err(_) if self.killed() => Err(Stop::End),
            Err(e) if is_network_error(e.errno) => {
                let text = format!("{what} failed with error: {}", String::from_utf8_lossy(&e.text));
                self.channel.report_warning(true, e.errno, &text);
                Err(Stop::Reconnect(AFTER_REGISTRATION, None))
            }
            Err(e) => {
                let text = format!(
                    "The replica I/O thread stops because a fatal error is encountered when it tries to send query to source(query: {query}). \
                     Error: {}",
                    String::from_utf8_lossy(&e.text)
                );
                self.report(ER_REPLICA_FATAL_ERROR, text.as_bytes());
                Err(Stop::End)
            }
        }
    }

    /// `get_master_version_and_clock`, `get_master_uuid`, `io_thread_init_commands`
    fn get_to_know(&mut self, mysql: &mut Mysql) -> Received {
        let version = mysql.server_version.clone();
        if !version.starts_with(|c: char| c.is_ascii_digit()) || version.starts_with(['3', '4']) {
            return Err(self.fatal("Source reported unrecognized MySQL version"));
        }
        self.fde = FormatDescriptionEvent::new("", ChecksumAlg::Undef, 0);
        self.fde_bytes = None;
        let now = || my_micro_time() / 1_000_000;
        let clock = self.ask(mysql, "SELECT UNIX_TIMESTAMP()", "Get source clock")?;
        let clock = first_value(&clock).and_then(|c| c.parse::<i64>().ok());
        self.channel.mi.lock().clock_diff_with_master = clock.map_or(0, |c| now() as i64 - c);
        let id = self.ask(mysql, "SELECT @@GLOBAL.SERVER_ID", "Get source SERVER_ID")?;
        let id = first_value(&id).and_then(|i| i.parse::<u32>().ok()).unwrap_or(0);
        self.channel.mi.lock().master_id = id;
        let same_allowed = self.channel.rli.lock().replicate_same_server_id;
        if u64::from(id) == GLOBAL.server_id.get() && !same_allowed {
            return Err(self.fatal(
                "The replica I/O thread stops because source and replica have equal MySQL server ids; these ids must be different for \
                 replication to work (or the --replicate-same-server-id option must be used on replica but this does not always make sense; \
                 please check the manual before using it).",
            ));
        }
        let period = self.channel.mi.lock().heartbeat_period;
        if period != 0.0 {
            let nanos = (f64::from(period) * 1e9) as u64;
            let query = format!("SET @master_heartbeat_period = {nanos}, @source_heartbeat_period = {nanos}");
            self.ask(mysql, &query, "SET @source_heartbeat_period to source")?;
        }
        let query = "SET @master_binlog_checksum = @@global.binlog_checksum, @source_binlog_checksum = @@global.binlog_checksum";
        self.ask(mysql, query, "Notifying source by SET @source_binlog_checksum")?;
        let alg = self.ask(mysql, "SELECT @source_binlog_checksum", "Get source BINLOG_CHECKSUM")?;
        self.alg_before_fd = match first_value(&alg).as_deref() {
            Some("CRC32") => ChecksumAlg::Crc32,
            _ => ChecksumAlg::Off,
        };
        let mode = self.ask(mysql, "SELECT @@GLOBAL.GTID_MODE", "Get source GTID_MODE")?;
        let (theirs, own) = (first_value(&mode).unwrap_or_default(), gtid_mode::get());
        let on = (gtid_mode::OFF..=gtid_mode::ON).find(|m| gtid_mode::name(*m) == theirs);
        let Some(mode) = on else {
            let text =
                format!("The replica IO thread stops because the source has an unknown @@GLOBAL.GTID_MODE '{theirs}'.");
            self.report(ER_REPLICA_FATAL_ERROR, text.as_bytes());
            return Err(Stop::End);
        };
        let assigns = self.channel.rli.lock().assign_gtids != AssignGtids::Off;
        if own == gtid_mode::OFF && mode >= gtid_mode::ON_PERMISSIVE
            || own == gtid_mode::ON && mode <= gtid_mode::OFF_PERMISSIVE && !assigns
        {
            let text = format!(
                "The replication receiver thread cannot start because the source has GTID_MODE = {theirs} and this server has GTID_MODE = {}.",
                gtid_mode::name(own)
            );
            self.report(ER_REPLICA_FATAL_ERROR, text.as_bytes());
            return Err(Stop::End);
        }
        if self.channel.mi.lock().auto_position && mode != gtid_mode::ON {
            let text = format!(
                "The replication receiver thread cannot start in AUTO_POSITION mode: the source has GTID_MODE = {theirs} instead of ON."
            );
            self.report(ER_REPLICA_FATAL_ERROR, text.as_bytes());
            return Err(Stop::End);
        }
        let uuid = self.ask(mysql, "SELECT @@GLOBAL.SERVER_UUID", "Get source SERVER_UUID")?;
        let uuid = first_value(&uuid).unwrap_or_default();
        let own = text_of(GLOBAL.server_uuid.get());
        if uuid == own && !same_allowed {
            return Err(self.fatal(
                "The replica I/O thread stops because source and replica have equal MySQL server UUIDs; these UUIDs must be different for \
                 replication to work.",
            ));
        }
        {
            let mut mi = self.channel.mi.lock();
            let changed = !mi.master_uuid.is_empty() && mi.master_uuid != uuid;
            let same_place = mi
                .uuid_from
                .as_ref()
                .is_some_and(|(h, p)| *h == mi.host && *p == mi.port);
            if changed && same_place {
                log_err!(
                    WARNING_LEVEL,
                    ER_RPL_REPLICA_SOURCE_UUID_HAS_CHANGED_HOST_PORT_UNCHANGED,
                    &mi.host,
                    mi.port,
                    &mi.master_uuid,
                    &uuid
                );
            }
            mi.uuid_from = Some((mi.host.clone(), mi.port));
            mi.master_uuid = uuid;
        }
        let query = format!("SET @slave_uuid = '{own}', @replica_uuid = '{own}'");
        self.ask(mysql, &query, "The initialization command")?;
        Ok(())
    }

    /// `register_slave_on_master`
    fn register(&mut self, mysql: &mut Mysql) -> Received {
        let mut body = (GLOBAL.server_id.get() as u32).to_le_bytes().to_vec();
        for text in [&GLOBAL.report_host, &GLOBAL.report_user, &GLOBAL.report_password] {
            protocol::mysql_com::net_store_data(&mut body, &text.get().map_or(Vec::new(), |t| t.to_vec()));
        }
        body.extend((GLOBAL.report_port.get() as u16).to_le_bytes());
        body.extend([0; 8]);
        match mysql.simple_command(EnumServerCommand::RegisterSlave, &body) {
            Ok(()) => Ok(()),
            Err(_) if self.killed() => Err(Stop::End),
            Err(e) => {
                let text = format!("{} (Errno: {})", String::from_utf8_lossy(&e.text), e.errno);
                let message = error!(ER_REPLICA_SOURCE_COM_FAILURE, "COM_REGISTER_REPLICA", &text);
                self.report(ER_REPLICA_SOURCE_COM_FAILURE, &message);
                Err(Stop::Reconnect(AFTER_REGISTRATION, None))
            }
        }
    }

    /// `request_dump`
    fn request_dump(&mut self, mysql: &mut Mysql) -> Received {
        const USE_HEARTBEAT_EVENT_V2: u16 = 2;
        const MYSQL_RPL_GTID: u16 = 1 << 2;
        let server_id = (GLOBAL.server_id.get() as u32).to_le_bytes();
        let (auto_position, name, pos) = {
            let mi = self.channel.mi.lock();
            (mi.auto_position, mi.log_name.clone(), mi.log_pos)
        };
        let mut body = Vec::new();
        let command = if auto_position {
            let mut set = self.channel.rli.lock().retrieved.clone();
            set.add_gtid_set(&gtid_state().executed_gtids);
            let mut encoded = Vec::new();
            set.encode(&mut encoded, false);
            body.extend((USE_HEARTBEAT_EVENT_V2 | MYSQL_RPL_GTID).to_le_bytes());
            body.extend(server_id);
            body.extend(0u32.to_le_bytes());
            body.extend(BIN_LOG_HEADER_SIZE.to_le_bytes());
            body.extend((encoded.len() as u32).to_le_bytes());
            body.extend(encoded);
            EnumServerCommand::BinlogDumpGtid
        } else {
            body.extend((pos as u32).to_le_bytes());
            body.extend(USE_HEARTBEAT_EVENT_V2.to_le_bytes());
            body.extend(server_id);
            body.extend(name.as_bytes());
            EnumServerCommand::BinlogDump
        };
        let sent = mysql.send_command(command, &body);
        sent.map_err(|e| Stop::Reconnect(AFTER_DUMP, Some(e)))
    }

    /// One connection, from the first question to the last event
    fn serve(&mut self, mysql: &mut Mysql, retries: &mut u64) -> Received {
        if self.channel.mi.lock().auto_position {
            self.boundary = Boundary::default();
        }
        self.channel.io.set_running(Running::Yes);
        self.thd.enter_stage(stage_checking_source_version);
        self.get_to_know(mysql)?;
        self.tell_connected();
        self.thd.enter_stage(stage_registering_replica_on_source);
        self.register(mysql)?;
        self.thd.enter_stage(stage_requesting_binlog_dump);
        self.request_dump(mysql)?;
        while !self.killed() {
            self.thd.enter_stage(stage_waiting_for_source_to_send_event);
            let packet = match mysql.binlog_fetch() {
                Ok(Some(packet)) => packet,
                _ if self.killed() => return Err(Stop::End),
                Ok(None) => {
                    let uuid = text_of(GLOBAL.server_uuid.get());
                    log_err!(
                        SYSTEM_LEVEL,
                        ER_RPL_REPLICA_DUMP_THREAD_KILLED_BY_SOURCE,
                        &self.channel.for_channel_str(),
                        &uuid,
                        ""
                    );
                    return Err(Stop::Reconnect(AFTER_READ, None));
                }
                Err(e) => return Err(self.read_failed(e)),
            };
            *retries = 0;
            self.thd.enter_stage(stage_queueing_source_event_to_the_relay_log);
            self.wait_for_relay_log_space()?;
            self.queue_event(&packet[1..])?;
            mysql.recycle(packet);
        }
        Err(Stop::End)
    }

    fn tell_connected(&self) {
        let mi = self.channel.mi.lock();
        let for_channel = self.channel.for_channel_str();
        if mi.auto_position {
            log_err!(
                SYSTEM_LEVEL,
                ER_RPL_REPLICA_CONNECTED_TO_SOURCE_RPL_STARTED_GTID_BASED,
                &for_channel,
                mi.get_user(),
                &mi.host,
                mi.port,
                &mi.master_uuid,
                mi.master_id
            );
        } else {
            let at = (io_rpl_log_name(&mi.log_name), mi.log_pos.to_string());
            log_err!(
                SYSTEM_LEVEL,
                ER_RPL_REPLICA_CONNECTED_TO_SOURCE_RPL_STARTED_FILE_BASED,
                &for_channel,
                mi.get_user(),
                &mi.host,
                mi.port,
                &mi.master_uuid,
                mi.master_id,
                &at.0,
                &at.1
            );
        }
    }

    fn read_failed(&mut self, e: ClientError) -> Stop {
        let text = String::from_utf8_lossy(&e.text).into_owned();
        let (number, message) = match e.errno {
            CR_NET_PACKET_TOO_LARGE => {
                let most = GLOBAL.replica_max_allowed_packet.get();
                log_err!(ERROR_LEVEL, ER_RPL_LOG_ENTRY_EXCEEDS_REPLICA_MAX_ALLOWED_PACKET, most);
                let text = "Got a packet bigger than 'replica_max_allowed_packet' bytes";
                (ER_SERVER_NET_PACKET_TOO_LARGE, text.as_bytes().to_vec())
            }
            ER_SOURCE_FATAL_ERROR_READING_BINLOG => (
                ER_SERVER_SOURCE_FATAL_ERROR_READING_BINLOG,
                error!(ER_SOURCE_FATAL_ERROR_READING_BINLOG, e.errno, &text),
            ),
            _ => {
                let for_channel = self.channel.for_channel_str();
                log_err!(
                    ERROR_LEVEL,
                    ER_RPL_REPLICA_ERROR_READING_FROM_SERVER,
                    &for_channel,
                    &text,
                    e.errno
                );
                return Stop::Reconnect(AFTER_READ, Some(e));
            }
        };
        self.report(number, &message);
        Stop::End
    }

    /// `wait_for_relay_log_space`
    fn wait_for_relay_log_space(&mut self) -> Received {
        let limit = GLOBAL.relay_log_space_limit.get();
        if limit == 0 || self.boundary.inside || self.channel.relay_log.space() <= limit {
            return Ok(());
        }
        let stage = self.thd.enter_stage(stage_waiting_for_relay_log_space);
        self.rotate()?;
        while self.channel.relay_log.space() > limit && self.channel.relay_log.logs().len() > 1 {
            if crate::sleep(self.thd, &self.channel.io, Duration::from_millis(50)) {
                return Err(Stop::End);
            }
        }
        self.thd.enter_stage(stage);
        Ok(())
    }

    fn write_failed(&self) -> Stop {
        let message = error!(ER_REPLICA_RELAY_LOG_WRITE_FAILURE, "could not queue event from source");
        self.report(ER_REPLICA_RELAY_LOG_WRITE_FAILURE, &message);
        Stop::End
    }

    fn rotate(&mut self) -> Received {
        let retrieved = self.channel.rli.lock().retrieved.clone();
        let log = &self.channel.relay_log;
        let Some(mut open) = log.lock() else {
            return Err(self.write_failed());
        };
        let rotated = log.rotate(&mut open, self.fde_bytes.as_deref(), &retrieved);
        drop(open);
        rotated.map_err(|_| self.write_failed())
    }

    /// `write_rotate_to_master_pos_into_relay_log`: the relay log learns where the source is, though nothing of it has come in.
    fn write_rotate_to_master_pos(&mut self) -> Received {
        let (name, pos) = {
            let mi = self.channel.mi.lock();
            (mi.log_name.clone(), mi.log_pos)
        };
        let rotate = Body::Rotate(RotateEvent {
            pos,
            new_log_ident: name.into_bytes(),
        });
        self.ignored = false;
        let log = &self.channel.relay_log;
        let Some(mut open) = log.lock() else { return Ok(()) };
        open.write_made(LogEventType::ROTATE_EVENT, 0, &rotate);
        let done = open.flush(&log.end);
        drop(open);
        done.map_err(|_| self.write_failed())
    }

    /// `queue_event`
    fn queue_event(&mut self, event: &[u8]) -> Received {
        if event.len() < LOG_EVENT_HEADER_LEN || event_len(event) != event.len() {
            let what = event
                .get(EVENT_TYPE_OFFSET)
                .map_or(LogEventType::UNKNOWN_EVENT, |b| LogEventType::from_byte(*b));
            let length = if event.len() < LOG_EVENT_HEADER_LEN {
                0
            } else {
                event_len(event)
            };
            let text = format!(
                "Rejected malformed {} event from source: received packet length {} does not match event header length {length}. Verify the \
                 source and binary log stream integrity.",
                what.name(),
                event.len()
            );
            self.report(ER_REPLICA_CREATE_EVENT_FAILURE, text.as_bytes());
            return Err(Stop::End);
        }
        let type_code = LogEventType::from_byte(event[EVENT_TYPE_OFFSET]);
        let mut alg = match self.alg_before_fd {
            ChecksumAlg::Undef => self.fde.checksum_alg,
            alg => alg,
        };
        if type_code == LogEventType::FORMAT_DESCRIPTION_EVENT {
            alg = ChecksumAlg::Crc32;
        }
        if !event_checksum_test(event, alg) {
            self.report(
                ER_NETWORK_READ_EVENT_CHECKSUM_FAILURE,
                &error!(ER_NETWORK_READ_EVENT_CHECKSUM_FAILURE),
            );
            return Err(self.write_failed());
        }
        use LogEventType::*;
        let needs_body = matches!(
            type_code,
            QUERY_EVENT
                | XID_EVENT
                | XA_PREPARE_LOG_EVENT
                | TRANSACTION_PAYLOAD_EVENT
                | GTID_LOG_EVENT
                | GTID_TAGGED_LOG_EVENT
                | ANONYMOUS_GTID_LOG_EVENT
                | ROTATE_EVENT
                | FORMAT_DESCRIPTION_EVENT
                | HEARTBEAT_LOG_EVENT
                | HEARTBEAT_LOG_EVENT_V2
        );
        let mut described = self.fde.clone();
        described.checksum_alg = alg;
        let parsed = match needs_body {
            true => LogEvent::read(event, &described).map_err(|_| self.write_failed())?.body,
            false => Body::Other,
        };
        let log_pos = u32::from_le_bytes(event[LOG_POS_OFFSET..][..4].try_into().expect("four bytes"));
        let mut inc_pos = event.len() as u64;
        match &parsed {
            Body::Rotate(rotate) => {
                // `process_io_rotate`
                self.rotate()?;
                let mut mi = self.channel.mi.lock();
                mi.log_name = String::from_utf8_lossy(&rotate.new_log_ident).into_owned();
                mi.log_pos = rotate.pos;
                inc_pos = 0;
            }
            Body::FormatDescription(fde) => {
                self.alg_before_fd = ChecksumAlg::Undef;
                self.fde = fde.clone();
                if self.fde.checksum_alg == ChecksumAlg::Undef {
                    self.fde.checksum_alg = ChecksumAlg::Off;
                }
                self.fde_bytes = Some(as_artificial(event));
                if log_pos == 0 {
                    inc_pos = 0;
                }
            }
            Body::Heartbeat(beat) => {
                let pos = beat.log_pos.filter(|p| *p != 0).unwrap_or(log_pos.into());
                return self.heartbeat(&beat.log_ident, pos);
            }
            Body::Gtid(gtid) => self.check_gtid(gtid.gtid.is_some())?,
            _ => {}
        }
        match type_code {
            // The relay log goes on though the source has stopped.
            STOP_EVENT => return Ok(()),
            PREVIOUS_GTIDS_LOG_EVENT => {
                self.channel.mi.lock().log_pos += event.len() as u64;
                return self.write_rotate_to_master_pos();
            }
            _ => {}
        }
        self.keep_event(event, type_code, &parsed, (alg, inc_pos))
    }

    fn check_gtid(&mut self, has_gtid: bool) -> Received {
        let mode = gtid_mode::get();
        let mi = self.channel.mi.lock();
        let assigns = self.channel.rli.lock().assign_gtids != AssignGtids::Off;
        let code = match has_gtid {
            true if mode == gtid_mode::OFF => ER_CANT_REPLICATE_GTID_WITH_GTID_MODE_OFF,
            false if mi.auto_position => ER_CANT_REPLICATE_ANONYMOUS_WITH_AUTO_POSITION,
            false if mode == gtid_mode::ON && !assigns => ER_CANT_REPLICATE_ANONYMOUS_WITH_GTID_MODE_ON,
            _ => return Ok(()),
        };
        let message = error!(code, &mi.log_name, mi.log_pos);
        drop(mi);
        self.report(code, &message);
        Err(self.write_failed())
    }

    /// `heartbeat_queue_event`
    fn heartbeat(&mut self, name: &[u8], pos: u64) -> Received {
        let name = String::from_utf8_lossy(name).into_owned();
        let mut mi = self.channel.mi.lock();
        mi.received_heartbeats += 1;
        mi.last_heartbeat = my_micro_time();
        let wrong = if mi.log_name != name {
            format!(
                "Replication heartbeat event contained the filename '{name}' which is different from '{}' that was specified in earlier Rotate \
                 events.",
                mi.log_name
            )
        } else if mi.log_pos > pos {
            format!(
                "Replication heartbeat event contained the position {pos} which is smaller than the position {} that was computed from earlier \
                 events received in the stream. The filename is '{name}'.",
                mi.log_pos
            )
        } else {
            if !mi.auto_position || mi.log_pos >= pos || name.is_empty() {
                return Ok(());
            }
            mi.log_pos = pos;
            drop(mi);
            return self.write_rotate_to_master_pos();
        };
        drop(mi);
        self.report(
            ER_REPLICA_HEARTBEAT_FAILURE,
            &error!(ER_REPLICA_HEARTBEAT_FAILURE, &wrong),
        );
        Err(self.write_failed())
    }

    /// The end of `queue_event`: the event goes into the relay log, unless it is this server's own, and the place in the source's log moves on.
    fn keep_event(
        &mut self,
        event: &[u8],
        type_code: LogEventType,
        parsed: &Body,
        (alg, inc_pos): (ChecksumAlg, u64),
    ) -> Received {
        let id = u32::from_le_bytes(event[SERVER_ID_OFFSET..][..4].try_into().expect("four bytes"));
        let is_own = u64::from(id) == GLOBAL.server_id.get() && !self.channel.rli.lock().replicate_same_server_id;
        let about_log = matches!(
            type_code,
            LogEventType::FORMAT_DESCRIPTION_EVENT | LogEventType::ROTATE_EVENT | LogEventType::STOP_EVENT
        );
        let mut mi = self.channel.mi.lock();
        let is_ignored = mi.ignore_server_ids.contains(&id.into()) && (id != mi.master_id || !about_log);
        if is_own || is_ignored {
            if !is_own || !about_log {
                mi.log_pos += inc_pos;
                self.ignored = true;
            }
            return Ok(());
        }
        drop(mi);
        if let Body::Gtid(gtid) = parsed {
            self.boundary = Boundary {
                inside: true,
                in_group: false,
                gtid: gtid.gtid.clone(),
            };
            self.channel.received.lock().start(gtid, false);
        }
        let ended = ends_transaction(parsed, &mut self.boundary.in_group).unwrap_or(false);
        let log = &self.channel.relay_log;
        let Some(mut open) = log.lock() else {
            return Err(self.write_failed());
        };
        if type_code == LogEventType::FORMAT_DESCRIPTION_EVENT {
            open.alg = self.fde.checksum_alg;
        }
        match (type_code, parsed) {
            // One that is sent at the start has the checksum of the source, which the relay log may not have.
            (LogEventType::ROTATE_EVENT, Body::Rotate(_)) if alg != open.alg => {
                open.write_made(LogEventType::ROTATE_EVENT, LOG_EVENT_ARTIFICIAL_F, parsed);
            }
            _ => open.write_raw(event),
        }
        let written = open.flush(&log.end);
        let most = match GLOBAL.max_relay_log_size.get() {
            0 => GLOBAL.max_binlog_size.get(),
            most => most,
        };
        let large = open.pos() > most;
        drop(open);
        written.map_err(|_| self.write_failed())?;
        let mut mi = self.channel.mi.lock();
        mi.log_pos += inc_pos;
        if ended {
            self.boundary.inside = false;
            self.boundary.in_group = false;
            self.channel.received.lock().finish();
            if let Some(gtid) = self.boundary.gtid.take() {
                self.channel.rli.lock().retrieved.add_gtid(&gtid.tsid, gtid.gno);
            }
        }
        // `sync_source_info` counts events; here the row is written at most once in a second, and when the thread ends.
        if self.last_flush.elapsed() > Duration::from_secs(1) && !mi.gtid_only {
            self.last_flush = Instant::now();
            let _ = self.channel.flush_mi(&mi);
        }
        drop(mi);
        if large && !self.boundary.inside {
            self.rotate()?;
        }
        Ok(())
    }
}

/// The description of the format as it stands at the head of a relay log: made by nobody at no time
fn as_artificial(event: &[u8]) -> Vec<u8> {
    let mut event = event.to_vec();
    event[FLAGS_OFFSET] |= LOG_EVENT_ARTIFICIAL_F as u8;
    event[LOG_POS_OFFSET..LOG_POS_OFFSET + 4].fill(0);
    let created = LOG_EVENT_HEADER_LEN + 2 + 50;
    event[created..created + 4].fill(0);
    set_checksum(&mut event);
    event
}
