// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_binlog_sender.cc, sql/rpl_source.cc (com_binlog_dump, com_binlog_dump_gtid, kill_zombie_dump_threads), sql/binlog.cc
// (find_first_log_not_in_gtid_set, report_missing_gtids).

//! What a source does for a replica: it sends the events of its logs, from a place or from the GTIDs that the replica has not.

use auth::check_global_access;
use binlog::binlog::{END_POS, is_open, log_name_of, logs};
use binlog::binlog_reader::{BinlogFileReader, ReadError};
use binlog::gtid_mode;
use binlog::rpl_gtid_state::gtid_state;
use binlog_event::control_events::{GtidEvent, HeartbeatEvent, RotateEvent};
use binlog_event::gtid::GtidSet;
use binlog_event::*;
use error_log::{INFORMATION_LEVEL, WARNING_LEVEL, log_err};
use errors::*;
use item::CachedValue;
use item::item_func_var::UserVars;
use parking_lot::Mutex;
use protocol::{NetError, Protocol};
use session::auth_acls::REPL_SLAVE_ACL;
use session::stages;
use session::{GLOBAL, KilledState, MYSQL_ERRMSG_SIZE, Reported, Thd, ThdShared};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

const BINLOG_DUMP_NON_BLOCK: u16 = 1;
const USE_HEARTBEAT_EVENT_V2: u16 = 2;
/// `ST_CREATED_OFFSET`, behind the header of the event
const CREATED_OFFSET: usize = LOG_EVENT_HEADER_LEN + 2 + 50;

/// `get_user_var_from_alternatives`: what the replica has said of itself, under the new or the old name
pub(crate) fn user_var(thd: &mut Thd, names: [&str; 2]) -> Option<Vec<u8>> {
    let vars = thd.slot::<UserVars>();
    let var = names.iter().find_map(|name| vars.get(name.as_bytes()))?;
    match &var.value {
        CachedValue::Int(n) => Some(n.to_string().into_bytes()),
        CachedValue::String(text) if !text.is_empty() => Some(text.as_bytes().to_vec()),
        _ => None,
    }
}

/// A session that sends the log
struct DumpThread {
    thd: Arc<ThdShared>,
    replica_uuid: Option<Vec<u8>>,
    server_id: u32,
    /// `duplicate_slave_id`
    replaced: Arc<AtomicBool>,
}

static DUMP_THREADS: Mutex<Vec<DumpThread>> = Mutex::new(Vec::new());

/// `kill_zombie_dump_threads`: the replica has come again, so its last session has lost it.
fn kill_zombie_dump_threads(own: DumpThread) {
    let mut threads = DUMP_THREADS.lock();
    let is_zombie = |t: &&DumpThread| match &own.replica_uuid {
        Some(uuid) => t.replica_uuid.as_ref() == Some(uuid),
        None => own.server_id != 0 && t.server_id == own.server_id && t.replica_uuid.is_none(),
    };
    if let Some(zombie) = threads.iter().find(is_zombie) {
        let (what, value) = match &own.replica_uuid {
            Some(uuid) => ("UUID", String::from_utf8_lossy(uuid).into_owned()),
            None => ("server_id", own.server_id.to_string()),
        };
        let id = zombie.thd.thread_id;
        log_err!(
            INFORMATION_LEVEL,
            ER_RPL_KILL_OLD_DUMP_THREAD_ENCOUNTERED,
            what,
            &value,
            what,
            id
        );
        zombie.replaced.store(true, Relaxed);
        zombie.thd.awake(KilledState::KillQuery);
    }
    threads.push(own);
}

/// Why nothing more is sent: `set_fatal_error`, `set_unknown_error`
struct Failed {
    errno: u32,
    text: Vec<u8>,
}

fn fatal(text: impl Into<Vec<u8>>) -> Failed {
    Failed {
        errno: ER_SOURCE_FATAL_ERROR_READING_BINLOG,
        text: text.into(),
    }
}

impl From<NetError> for Failed {
    fn from(_: NetError) -> Failed {
        Failed {
            errno: ER_UNKNOWN_ERROR,
            text: b"Failed on my_net_write()".to_vec(),
        }
    }
}

type Sent<T = ()> = Result<T, Failed>;

/// `log_read_error_msg`
fn read_failed(e: ReadError) -> Failed {
    fatal(match e {
        ReadError::BogusEvent => "bogus data in log event".into(),
        ReadError::EventTooLarge => {
            "log event entry exceeded max_allowed_packet; Increase max_allowed_packet on source".into()
        }
        ReadError::TruncEvent => "binlog truncated in the middle of event; consider out of disk space on source".into(),
        ReadError::ChecksumFailure => "event read from binlog did not pass crc check".into(),
        e => e.text(),
    })
}

/// `report_missing_gtids`, `report_missing_purged_gtids`
fn missing_gtids(thd: &mut Thd, sent: &GtidSet, missing: &GtidSet, purged: bool) -> Failed {
    let uuid = user_var(thd, ["replica_uuid", "slave_uuid"]).unwrap_or_default();
    let uuid = String::from_utf8_lossy(&uuid).into_owned();
    let hint = match purged {
        true => "",
        false => {
            "If the binary log files have been deleted from disk, check the consistency of 'GTID_PURGED' variable. "
        }
    };
    let info = format!("{hint}The missing transactions are '{missing}'");
    log_err!(WARNING_LEVEL, ER_FOUND_MISSING_GTIDS, &uuid, &info);
    let text = text_in(ER_SOURCE_HAS_PURGED_REQUIRED_GTIDS, thd.message_language);
    let mut info =
        format!("The GTID set sent by the replica is '{sent}', and the missing transactions are '{missing}'");
    if text.len() - 2 + info.len() > MYSQL_ERRMSG_SIZE {
        info = "The GTID sets and the missing purged transactions are too long to print in this message. For more information, please see \
                the source's error log or the manual for GTID_SUBTRACT"
            .into();
    }
    let mut text = format(text, &[(&info).into()]);
    text.truncate(MYSQL_ERRMSG_SIZE - 1);
    fatal(text)
}

/// `find_first_log_not_in_gtid_set`: the last log before which nothing is missing. With it whether the replica has its first transaction.
fn find_first_log(thd: &mut Thd, exclude: &GtidSet) -> Sent<(String, bool)> {
    let unreadable = || {
        fatal(
            "Error reading header of binary log while looking for the oldest binary log that contains any GTID that is not in the given gtid set",
        )
    };
    let mut previous = GtidSet::default();
    for name in logs().iter().rev() {
        let mut reader = BinlogFileReader::open(name, GLOBAL.source_verify_checksum.get()).map_err(|_| unreadable())?;
        let (mut found, mut first) = (None, None);
        while let Ok(Some((_, event))) = reader.next_event() {
            match event.body {
                log_event::Body::PreviousGtids(set) => found = Some(set),
                log_event::Body::Gtid(gtid) => {
                    first = gtid.gtid;
                    break;
                }
                _ => {}
            }
        }
        let Some(set) = found else {
            return Err(fatal(
                "Found old binary log without GTIDs while looking for the oldest binary log that contains any GTID that is not in the given \
                 gtid set",
            ));
        };
        if set.is_subset(exclude) {
            let has_first = first.is_some_and(|g| exclude.contains_gtid(&g.tsid, g.gno));
            return Ok((name.clone(), has_first));
        }
        previous = set;
    }
    let mut missing = exclude.clone();
    missing.remove_gtid_set(&previous);
    Err(missing_gtids(thd, exclude, &missing, false))
}

/// `Binlog_sender`
struct BinlogSender<'a> {
    thd: &'a mut Thd,
    protocol: &'a mut Protocol,
    start_file: String,
    start_pos: u64,
    exclude: Option<GtidSet>,
    flags: u16,
    file: String,
    /// `m_gtid_clear_fd_created_flag`
    clear_created: bool,
    heartbeat: Option<Duration>,
    last_sent: Instant,
    /// `m_slave_checksum_alg`; the checksums of the events are those of the log
    replica_alg: ChecksumAlg,
    alg: ChecksumAlg,
    wait_new_events: bool,
    last_pos: u64,
    /// Where the reader stood when an error came
    read_to: u64,
}

fn base_name(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

impl BinlogSender<'_> {
    fn killed(&self) -> bool {
        self.thd.shared.killed() != KilledState::NotKilled
    }

    fn error_text(&self, code: u32, pos: u64) -> Failed {
        let args = [(&self.file).into(), pos.into()];
        fatal(format(text_in(code, self.thd.message_language), &args))
    }

    fn init(&mut self) -> Sent {
        let period = user_var(self.thd, ["source_heartbeat_period", "master_heartbeat_period"]);
        let period = period.and_then(|p| String::from_utf8_lossy(&p).parse::<u64>().ok());
        self.heartbeat = period.filter(|p| *p > 0).map(Duration::from_nanos);
        if !is_open() {
            return Err(fatal("Binary log is not open"));
        }
        if GLOBAL.server_id.get() == 0 {
            return Err(fatal("Misconfigured source - source server_id is 0"));
        }
        if self.exclude.is_some() && gtid_mode::get() != gtid_mode::ON {
            let mode = gtid_mode::name(gtid_mode::get());
            return Err(fatal(format!(
                "The replication sender thread cannot start in AUTO_POSITION mode: this server has GTID_MODE = {mode} instead of ON."
            )));
        }
        self.check_start_file()?;
        let args = (self.thd.shared.thread_id, self.start_file.as_str(), self.start_pos);
        let server_id = crate::server_id_of(self.thd);
        log_err!(
            INFORMATION_LEVEL,
            ER_RPL_BINLOG_STARTING_DUMP,
            args.0,
            server_id,
            args.1,
            args.2
        );
        let alg = user_var(self.thd, ["source_binlog_checksum", "master_binlog_checksum"]);
        self.replica_alg = match alg.as_deref() {
            Some(name) if name.eq_ignore_ascii_case(b"CRC32") => ChecksumAlg::Crc32,
            Some(name) if name.eq_ignore_ascii_case(b"NONE") => ChecksumAlg::Off,
            _ => ChecksumAlg::Undef,
        };
        self.alg = self.replica_alg;
        self.wait_new_events = server_id != 0 && self.flags & BINLOG_DUMP_NON_BLOCK == 0;
        Ok(())
    }

    /// `check_start_file`
    fn check_start_file(&mut self) -> Sent {
        let names = logs();
        self.file = if !self.start_file.is_empty() {
            log_name_of(&self.start_file)
        } else if let Some(exclude) = self.exclude.clone() {
            let (own, lost) = {
                let state = gtid_state();
                let mut own = state.executed_gtids.clone();
                own.add_gtid_set(&state.owned_gtids());
                let uuid = state.server_tsid().uuid;
                let has_all = exclude
                    .iter()
                    .filter(|(tsid, _)| tsid.uuid == uuid)
                    .all(|(tsid, list)| {
                        let mut set = GtidSet::default();
                        list.iter().for_each(|iv| set.add_interval(tsid, *iv));
                        set.is_subset(&own)
                    });
                (has_all, state.lost_gtids.clone())
            };
            if !own {
                let text = text_in(ER_REPLICA_HAS_MORE_GTIDS_THAN_SOURCE, self.thd.message_language);
                return Err(fatal(text));
            }
            if !lost.is_subset(&exclude) {
                let mut missing = lost;
                missing.remove_gtid_set(&exclude);
                return Err(missing_gtids(self.thd, &exclude, &missing, true));
            }
            let (name, has_first) = find_first_log(self.thd, &exclude)?;
            self.clear_created = has_first;
            name
        } else {
            names.first().cloned().unwrap_or_default()
        };
        if !names.contains(&self.file) {
            return Err(fatal("Could not find first log file name in binary log index file"));
        }
        if self.start_pos < BIN_LOG_HEADER_SIZE {
            return Err(fatal("Client requested source to start replication from position < 4"));
        }
        let len = std::fs::metadata(&self.file)
            .map_err(|e| read_failed(ReadError::Io(e)))?
            .len();
        if self.start_pos > len {
            return Err(fatal(
                "Client requested source to start replication from position > file size",
            ));
        }
        Ok(())
    }

    /// `run`
    fn run(&mut self) -> Sent {
        self.init()?;
        let mut pos = self.start_pos;
        while !self.killed() {
            self.fake_rotate_event(pos)?;
            let mut reader =
                BinlogFileReader::open(&self.file, GLOBAL.source_verify_checksum.get()).map_err(read_failed)?;
            self.thd.enter_stage(stages::stage_sending_binlog_event_to_replica);
            self.send_binlog(&mut reader, pos)?;
            if self.killed() {
                break;
            }
            self.thd
                .enter_stage(stages::stage_finished_reading_one_binlog_switching_to_next_binlog);
            let names = logs();
            let next = names
                .iter()
                .position(|n| *n == self.file)
                .and_then(|i| names.get(i + 1));
            self.file = next.ok_or_else(|| fatal("could not find next log"))?.clone();
            pos = BIN_LOG_HEADER_SIZE;
        }
        Ok(())
    }

    /// `send_binlog`: the rest of a log, and what comes into it until another follows.
    fn send_binlog(&mut self, reader: &mut BinlogFileReader, pos: u64) -> Sent {
        self.send_format_description_event(reader, pos)?;
        if pos > BIN_LOG_HEADER_SIZE && reader.pos != pos {
            reader.seek(pos).map_err(read_failed)?;
        }
        while !self.killed() {
            // `get_binlog_end_pos`
            let at = reader.pos;
            if self.wait_new_events {
                self.wait_for_events(at)?;
            }
            let (active, end) = END_POS.get();
            if active != self.file {
                return self.send_events(reader, None);
            }
            if at >= end {
                self.protocol.net.flush()?;
                if !self.wait_new_events {
                    // All is sent that there was: the replica has asked for no more.
                    self.thd.shared.set_killed(KilledState::KillQuery);
                    self.ended();
                }
                continue;
            }
            self.send_events(reader, Some(end))?;
        }
        Ok(())
    }

    fn ended(&mut self) {
        self.start_pos = u64::MAX;
    }

    /// `wait_new_events`, with heartbeats
    fn wait_for_events(&mut self, pos: u64) -> Sent {
        let (active, end) = END_POS.get();
        if end > pos || active != self.file || self.killed() {
            return Ok(());
        }
        self.protocol.net.flush()?;
        let stage = self
            .thd
            .enter_stage(stages::stage_source_has_sent_all_binlog_to_replica);
        while !END_POS.wait(self.thd, (&self.file, pos), self.heartbeat) {
            self.send_heartbeat_event(pos)?;
        }
        self.thd.enter_stage(stage);
        Ok(())
    }

    /// `send_events`: up to `end`, or to the end of a log that is complete
    fn send_events(&mut self, reader: &mut BinlogFileReader, end: Option<u64>) -> Sent {
        let (mut in_exclude_group, mut excluded_to) = (false, 0);
        let mut packet = Vec::new();
        while end.is_none_or(|end| reader.pos < end) {
            if self.killed() {
                return Ok(());
            }
            self.read_to = reader.pos;
            packet.clear();
            packet.push(0);
            match reader.next_bytes().map_err(read_failed)? {
                Some(event) => packet.extend_from_slice(event),
                None if end.is_none() => break,
                None => return Err(fatal("I/O error reading log event")),
            }
            let type_code = LogEventType::from_byte(packet[1 + EVENT_TYPE_OFFSET]);
            self.check_event_type(type_code, self.read_to)?;
            self.last_pos = reader.pos;
            in_exclude_group = match (type_code, &self.exclude) {
                (_, None) | (LogEventType::ROTATE_EVENT, _) => false,
                (LogEventType::GTID_LOG_EVENT | LogEventType::GTID_TAGGED_LOG_EVENT, Some(exclude)) => {
                    let body = &packet[1 + LOG_EVENT_HEADER_LEN..packet.len() - self.alg.len()];
                    let gtid = GtidEvent::read(&mut Reader(body), type_code).ok().and_then(|e| e.gtid);
                    gtid.is_some_and(|g| exclude.contains_gtid(&g.tsid, g.gno))
                }
                _ => in_exclude_group,
            };
            if in_exclude_group {
                excluded_to = reader.pos;
                if self.heartbeat.is_some_and(|period| self.last_sent.elapsed() >= period) {
                    self.send_heartbeat_event(reader.pos)?;
                    excluded_to = 0;
                }
                continue;
            }
            if excluded_to != 0 {
                self.send_heartbeat_event(excluded_to)?;
                excluded_to = 0;
            }
            self.send(&packet)?;
        }
        if in_exclude_group {
            self.send_heartbeat_event(reader.pos)?;
        }
        Ok(())
    }

    /// `check_event_type`
    fn check_event_type(&mut self, type_code: LogEventType, pos: u64) -> Sent {
        let mode = gtid_mode::get();
        let code = match type_code {
            LogEventType::ANONYMOUS_GTID_LOG_EVENT if self.exclude.is_some() => {
                ER_CANT_REPLICATE_ANONYMOUS_WITH_AUTO_POSITION
            }
            LogEventType::ANONYMOUS_GTID_LOG_EVENT if mode == gtid_mode::ON => {
                ER_CANT_REPLICATE_ANONYMOUS_WITH_GTID_MODE_ON
            }
            LogEventType::GTID_LOG_EVENT | LogEventType::GTID_TAGGED_LOG_EVENT if mode == gtid_mode::OFF => {
                ER_CANT_REPLICATE_GTID_WITH_GTID_MODE_OFF
            }
            _ => return Ok(()),
        };
        Err(self.error_text(code, pos))
    }

    fn send(&mut self, packet: &[u8]) -> Sent {
        self.protocol.net.write(packet)?;
        self.last_sent = Instant::now();
        Ok(())
    }

    /// An event that stands in no log: it has no time and no place.
    fn send_made(&mut self, type_code: LogEventType, flags: u16, pos: u64, body: impl FnOnce(&mut Vec<u8>)) -> Sent {
        let header = Header::new(type_code, 0, GLOBAL.server_id.get() as u32, flags);
        let (mut event, mut packet) = (Vec::new(), vec![0]);
        write_event(&mut event, &header, body);
        append_to_log(&mut packet, &event, 0, self.alg);
        let at = 1 + LOG_POS_OFFSET;
        packet[at..at + 4].copy_from_slice(&(pos as u32).to_le_bytes());
        if self.alg == ChecksumAlg::Crc32 {
            set_checksum(&mut packet[1..]);
        }
        self.send(&packet)
    }

    /// `fake_rotate_event`: the name of the log that the next events are from
    fn fake_rotate_event(&mut self, pos: u64) -> Sent {
        let rotate = RotateEvent {
            pos,
            new_log_ident: base_name(&self.file).as_bytes().to_vec(),
        };
        self.send_made(LogEventType::ROTATE_EVENT, LOG_EVENT_ARTIFICIAL_F, 0, |out| {
            rotate.write_body(out)
        })
    }

    fn send_heartbeat_event(&mut self, pos: u64) -> Sent {
        let event = HeartbeatEvent {
            log_ident: base_name(&self.file).as_bytes().to_vec(),
            log_pos: (self.flags & USE_HEARTBEAT_EVENT_V2 != 0).then_some(pos),
        };
        self.send_made(event.type_code(), 0, pos, |out| event.write_body(out))?;
        Ok(self.protocol.net.flush()?)
    }

    /// `send_format_description_event`
    fn send_format_description_event(&mut self, reader: &mut BinlogFileReader, pos: u64) -> Sent {
        let mut packet = vec![0];
        let event = reader.next_bytes().map_err(read_failed)?.unwrap_or_default();
        packet.extend_from_slice(event);
        let is_fde = event.get(EVENT_TYPE_OFFSET) == Some(&(LogEventType::FORMAT_DESCRIPTION_EVENT as u8));
        if !is_fde || event.len() < CREATED_OFFSET + 4 {
            return Err(fatal("Could not find format_description_event in binlog file"));
        }
        self.alg = reader.fde.checksum_alg;
        if self.replica_alg == ChecksumAlg::Undef && self.alg == ChecksumAlg::Crc32 {
            log_err!(WARNING_LEVEL, ER_RPL_BINLOG_SOURCE_USES_CHECKSUM_AND_REPLICA_CANT);
            return Err(fatal(
                "Replica can not handle replication events with the checksum that source is configured to log",
            ));
        }
        let event = &mut packet[1..];
        event[FLAGS_OFFSET] &= !(LOG_EVENT_BINLOG_IN_USE_F as u8);
        let mut changed = self.exclude.is_some() && self.clear_created;
        if self.exclude.is_none() && pos > BIN_LOG_HEADER_SIZE {
            event[LOG_POS_OFFSET..LOG_POS_OFFSET + 4].fill(0);
            changed = true;
        }
        if changed {
            event[CREATED_OFFSET..CREATED_OFFSET + 4].fill(0);
            if self.alg == ChecksumAlg::Crc32 {
                set_checksum(event);
            }
        }
        self.send(&packet)
    }
}

/// `mysql_binlog_send`
fn mysql_binlog_send(
    thd: &mut Thd,
    protocol: &mut Protocol,
    (start_file, start_pos): (String, u64),
    exclude: Option<GtidSet>,
    flags: u16,
) {
    let replaced = Arc::new(AtomicBool::new(false));
    let own = DumpThread {
        thd: thd.shared.clone(),
        replica_uuid: user_var(thd, ["replica_uuid", "slave_uuid"]),
        server_id: crate::server_id_of(thd),
        replaced: replaced.clone(),
    };
    kill_zombie_dump_threads(own);
    let mut sender = BinlogSender {
        thd,
        protocol,
        start_pos,
        clear_created: exclude.is_none(),
        exclude,
        flags,
        file: String::new(),
        heartbeat: None,
        last_sent: Instant::now(),
        replica_alg: ChecksumAlg::Undef,
        alg: ChecksumAlg::Undef,
        wait_new_events: true,
        last_pos: 0,
        read_to: 0,
        start_file,
    };
    let result = sender.run();
    let all_sent = sender.start_pos == u64::MAX;
    let (file, last_pos, read_to) = (sender.file.clone(), sender.last_pos, sender.read_to);
    let start_file = std::mem::take(&mut sender.start_file);
    sender.thd.enter_stage(stages::stage_waiting_to_finalize_termination);
    DUMP_THREADS.lock().retain(|t| !Arc::ptr_eq(&t.thd, &thd.shared));
    let result = match result {
        Ok(()) if replaced.load(Relaxed) => Err(fatal(
            "A replica with the same server_uuid/server_id as this replica has connected to the source",
        )),
        Err(e) if e.errno == ER_SOURCE_FATAL_ERROR_READING_BINLOG && read_to > 0 => {
            let text = String::from_utf8_lossy(&e.text).into_owned();
            let last = if last_pos > 0 { file.as_str() } else { "" };
            Err(fatal(format!(
                "{text}; the first event '{start_file}' at {start_pos}, the last event read from '{last}' at {last_pos}, the last byte read from \
                 '{file}' at {read_to}."
            )))
        }
        result => result,
    };
    if all_sent {
        thd.shared.set_killed(KilledState::NotKilled);
    }
    match result {
        Ok(()) => thd.my_eof(),
        Err(e) => {
            thd.da().reset_status();
            let _ = thd.my_message(e.errno, e.text);
        }
    }
}

fn malformed(thd: &mut Thd) -> Reported {
    thd.my_error(ER_MALFORMED_PACKET, &[])
}

/// `com_binlog_dump`. The session ends with it.
pub(crate) fn com_binlog_dump(thd: &mut Thd, protocol: &mut Protocol, packet: &[u8]) -> Result<(), Reported> {
    check_global_access(thd, REPL_SLAVE_ACL)?;
    let mut r = Reader(packet);
    let mut read = || Ok::<_, EventError>((r.u32()?, r.u16()?, r.u32()?));
    let (pos, flags, server_id) = read().map_err(|_| malformed(thd))?;
    crate::set_server_id_of(thd, server_id);
    let name = r.rest().split(|c| *c == 0).next().unwrap_or_default();
    let name = String::from_utf8_lossy(name).into_owned();
    mysql_binlog_send(thd, protocol, (name, pos.into()), None, flags);
    Ok(())
}

/// `com_binlog_dump_gtid`
pub(crate) fn com_binlog_dump_gtid(thd: &mut Thd, protocol: &mut Protocol, packet: &[u8]) -> Result<(), Reported> {
    check_global_access(thd, REPL_SLAVE_ACL)?;
    let mut r = Reader(packet);
    let mut read = || {
        let (flags, server_id, name_size) = (r.u16()?, r.u32()?, r.u32()?);
        let name = String::from_utf8_lossy(r.bytes(name_size as usize)?).into_owned();
        let (pos, size) = (r.u64()?, r.u32()?);
        Ok::<_, EventError>((flags, server_id, name, pos, r.bytes(size as usize)?))
    };
    let (flags, server_id, name, pos, mut set) = read().map_err(|_| malformed(thd))?;
    let set = GtidSet::decode(&mut set).map_err(|_| thd.my_error(ER_MALFORMED_GTID_SET_ENCODING, &[]))?;
    crate::set_server_id_of(thd, server_id);
    mysql_binlog_send(thd, protocol, (name, pos), Some(set), flags);
    Ok(())
}
