// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_replica.cc (handle_slave_sql, exec_relay_log_event, sql_delay_event), sql/rpl_applier_reader.cc, sql/log_event.cc
// (do_apply_event of every event but those of rows), sql/rpl_replica_until_options.cc.

//! The thread of a channel that applies: it reads the relay log and does what the events say.
//!
//! shortcut: one thread applies one transaction after the other, in the order of the source, whatever `replica_parallel_workers` says; what MySQL's
//! workers tell of a transaction that fails, this thread tells as worker 1. To be replaced when the speed of a replica matters.

use crate::log_event_rows::{RowsApplier, TableMaps};
use crate::rpl_msr::{Channel, LastError, Running};
use crate::rpl_rli::{AssignGtids, PkCheck, Until};
use binlog::binlog_reader::{BinlogFileReader, ReadError};
use binlog::rpl_gtid_state::{gtid_state, set_gtid_next};
use binlog::{gtid_mode, session_log};
use binlog_event::control_events::{GtidEvent, UNDEFINED_COMMIT_TIMESTAMP};
use binlog_event::gtid::{Gtid, GtidSpecification, Tsid, Uuid};
use binlog_event::log_event::{Body, LogEvent};
use binlog_event::statement_events::{INSERT_ID_EVENT, LoadQuery, QueryEvent, UserVarEvent};
use binlog_event::*;
use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, WARNING_LEVEL, log_err};
use errors::*;
use session::charset::CollationId;
use session::query_options::*;
use session::stages::*;
use session::{GLOBAL, MODE_NO_DIR_IN_CREATE, Reported, Sqlcom, Thd, my_micro_time};
use sql::rpl_replica::Replicated;
use sql::transaction::{trans_rollback, trans_rollback_stmt};
use std::sync::Arc;
use std::time::Duration;

/// Why an event could not be applied
pub(crate) enum Failed {
    /// The diagnostics area says why; the text is what the channel tells.
    Error { number: u32, text: Vec<u8> },
    /// The thread is to end, and nothing is wrong.
    Stopped,
}

pub(crate) type Applied<T = ()> = Result<T, Failed>;

/// A place in the relay log
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Place {
    name: String,
    pos: u64,
}

/// `Rpl_applier_reader`
struct Reader<'a> {
    channel: &'a Arc<Channel>,
    file: Option<BinlogFileReader>,
    at: Place,
}

/// An event with the place behind it in the relay log
struct Next {
    event: LogEvent,
    after: Place,
}

impl Reader<'_> {
    fn open(&mut self) -> Result<(), ReadError> {
        let verify = GLOBAL.replica_sql_verify_checksum.get();
        let mut file = BinlogFileReader::open(&self.at.name, verify)?;
        if self.at.pos > BIN_LOG_HEADER_SIZE {
            // The first events say how the others are written: this server's own, and behind it the source's.
            while file.pos < self.at.pos {
                match file.next_bytes()? {
                    Some(event) if event[EVENT_TYPE_OFFSET] == LogEventType::FORMAT_DESCRIPTION_EVENT as u8 => {}
                    Some(event) if event[EVENT_TYPE_OFFSET] == LogEventType::PREVIOUS_GTIDS_LOG_EVENT as u8 => {}
                    Some(event) if event[EVENT_TYPE_OFFSET] == LogEventType::ROTATE_EVENT as u8 => {}
                    _ => break,
                }
            }
            file.seek(self.at.pos)?;
        }
        self.file = Some(file);
        Ok(())
    }

    /// `read_next_event`: waits for it. `Ok(None)`: the thread is to end.
    fn next(&mut self, thd: &mut Thd) -> Result<Option<Next>, ReadError> {
        loop {
            if self.channel.sql.is_killed(&thd.shared) {
                return Ok(None);
            }
            if self.file.is_none() {
                self.open()?;
            }
            let log = &self.channel.relay_log;
            let (active, end) = log.end.get();
            let is_active = active == self.at.name;
            if is_active && self.at.pos >= end {
                // Nothing is left: a source that is not behind has no delay.
                self.channel.rli.lock().last_master_timestamp = 0;
                self.channel.data_cond.notify_all();
                let stage = thd.enter_stage(stage_replica_has_read_all_relay_log);
                log.end
                    .wait(thd, (&self.at.name, self.at.pos), Some(Duration::from_millis(500)));
                thd.enter_stage(stage);
                continue;
            }
            thd.enter_stage(stage_reading_event_from_the_relay_log);
            let file = self.file.as_mut().expect("just opened");
            match file.next_event()? {
                Some((_, event)) => {
                    self.at.pos = file.pos;
                    return Ok(Some(Next {
                        event,
                        after: self.at.clone(),
                    }));
                }
                None if is_active => return Err(ReadError::TruncEvent),
                None => self.next_file(),
            }
        }
    }

    /// `move_to_next_log`: the file before it is done with.
    fn next_file(&mut self) {
        let logs = self.channel.relay_log.logs();
        let next = logs
            .iter()
            .position(|n| *n == self.at.name)
            .and_then(|i| logs.get(i + 1));
        if let Some(next) = next {
            self.at = Place {
                name: next.clone(),
                pos: BIN_LOG_HEADER_SIZE,
            };
            self.file = None;
        }
    }

    fn go_to(&mut self, place: &Place) {
        self.at = place.clone();
        self.file = None;
    }
}

/// What the events of one transaction have said so far
#[derive(Default)]
struct Group {
    /// Within a transaction, from its GTID on
    open: bool,
    /// Between BEGIN and COMMIT
    begun: bool,
    /// The transaction is passed over: it is applied already, or `sql_replica_skip_counter` says so.
    skip: bool,
    gtid: Option<Gtid>,
    /// Where it begins in the relay log
    start: Place,
}

pub(crate) struct Applier<'a> {
    pub thd: &'a mut Thd,
    pub channel: &'a Arc<Channel>,
    group: Group,
    pub maps: TableMaps,
    pub rows: RowsApplier,
    /// The source's log, as its last Rotate event names it
    pub source_log: String,
    retries: u64,
    /// The log has the worker's message, not what the coordinator says of it.
    worker_failed: bool,
}

/// `handle_slave_sql`, from the start of the session to its end
pub fn handle_slave_sql(thd: &mut Thd, channel: &Arc<Channel>) {
    let mut reader = {
        let mut rli = channel.rli.lock();
        rli.sql_delay_end = 0;
        Reader {
            channel,
            file: None,
            at: Place {
                name: rli.relay_log_name.clone(),
                pos: rli.relay_log_pos,
            },
        }
    };
    set_thread_options(thd, channel);
    let (source_log, at) = {
        let rli = channel.rli.lock();
        let source = (
            crate::rpl_receiver::io_rpl_log_name(&rli.master_log_name),
            rli.master_log_pos,
        );
        log_err!(
            INFORMATION_LEVEL,
            ER_RPL_REPLICA_SQL_THREAD_STARTING,
            &channel.for_channel_str(),
            &source.0,
            &source.1.to_string(),
            &rli.relay_log_name,
            &rli.relay_log_pos.to_string()
        );
        (rli.master_log_name.clone(), reader.at.clone())
    };
    let mut applier = Applier {
        thd,
        channel,
        group: Group {
            start: at,
            ..Group::default()
        },
        maps: TableMaps::default(),
        rows: RowsApplier::default(),
        source_log,
        retries: 0,
        worker_failed: false,
    };
    let result = applier.until_at_start().and_then(|()| applier.run(&mut reader));
    applier.cleanup(true);
    let (thd, worker_failed) = (applier.thd, applier.worker_failed);
    if let Err(Failed::Error { number, text }) = result {
        match worker_failed {
            true => *channel.sql.error.lock() = LastError::new(number, &text),
            false => channel.report_error(false, number, &text),
        }
        let conditions = thd.da().conditions.iter();
        let texts: Vec<_> = conditions
            .map(|c| (String::from_utf8_lossy(&c.message_text).into_owned(), c.mysql_errno))
            .collect();
        for (text, number) in texts {
            log_err!(WARNING_LEVEL, ER_RPL_REPLICA_ERROR_INFO_FROM_DA, &text, number);
        }
        let rli = channel.rli.lock();
        let (name, pos) = (rli.master_log_name.clone(), rli.master_log_pos.to_string());
        log_err!(ERROR_LEVEL, ER_RPL_REPLICA_ERROR_RUNNING_QUERY, &name, &pos);
    } else {
        let rli = channel.rli.lock();
        let (name, pos) = (
            crate::rpl_receiver::io_rpl_log_name(&rli.master_log_name),
            rli.master_log_pos,
        );
        log_err!(
            INFORMATION_LEVEL,
            ER_RPL_REPLICA_SQL_THREAD_EXITING,
            &channel.for_channel_str(),
            &name,
            &pos.to_string()
        );
    }
    let rli = channel.rli.lock();
    let _ = channel.flush_rli(&rli);
    drop(rli);
    channel.sql.set_running(Running::No);
    channel.data_cond.notify_all();
}

/// `set_slave_thread_options`, and what the channel wants of the session
fn set_thread_options(thd: &mut Thd, channel: &Channel) {
    let rli = channel.rli.lock();
    let v = &mut thd.variables;
    v.option_bits |= OPTION_BIG_SELECTS;
    if GLOBAL.log_replica_updates.get() {
        v.option_bits |= OPTION_BIN_LOG;
    } else {
        v.option_bits &= !OPTION_BIN_LOG;
    }
    v.option_bits &= !OPTION_NOT_AUTOCOMMIT;
    v.require_row_format = rli.require_row_format;
    match rli.require_table_primary_key_check {
        PkCheck::Stream => {}
        check => v.sql_require_primary_key = check == PkCheck::On,
    }
    v.sql_generate_invisible_primary_key = rli.require_table_primary_key_check == PkCheck::Generate;
    v.restrict_fk_on_non_standard_key = false;
    thd.skip_readonly_check = true;
    thd.slot::<Replicated>().filter = Some(Arc::new(rli.filter.clone()));
}

pub(crate) fn statement_error(thd: &mut Thd) -> (u32, Vec<u8>) {
    let error = thd.da().error();
    error.map_or((0, Vec::new()), |e| (e.mysql_errno, e.message_text.clone()))
}

fn is_trans_keyword(query: &[u8]) -> bool {
    matches!(query, b"BEGIN" | b"COMMIT" | b"ROLLBACK")
        || query.starts_with(b"SAVEPOINT")
        || query.starts_with(b"ROLLBACK TO")
        || query.starts_with(b"XA ")
}

impl<'a> Applier<'a> {
    /// One that gets its events from a statement: `rli_fake`
    pub(crate) fn of_statement(thd: &'a mut Thd, channel: &'a Arc<Channel>, maps: TableMaps) -> Applier<'a> {
        Applier {
            thd,
            channel,
            group: Group::default(),
            maps,
            rows: RowsApplier::default(),
            source_log: String::new(),
            retries: 0,
            worker_failed: false,
        }
    }

    /// An event of rows, or what comes before one
    pub(crate) fn apply_row_event(&mut self, event: &LogEvent) -> Applied {
        self.thd.server_id = event.header.server_id;
        match &event.body {
            Body::TableMap(map) => self.apply_table_map(map),
            Body::Rows(rows) => self.apply_rows(rows, &event.header),
            _ => Ok(()),
        }
    }
}

impl Applier<'_> {
    fn killed(&self) -> bool {
        self.channel.sql.is_killed(&self.thd.shared)
    }

    fn read_failed(&self) -> Failed {
        let why = "Could not parse relay log event entry. The possible reasons are: the source's binary log is corrupted (you can check this by \
                   running 'mysqlbinlog' on the binary log), the replica's relay log is corrupted (you can check this by running \
                   'mysqlbinlog' on the relay log), a network problem, the server was unable to fetch a keyring key required to open an \
                   encrypted relay log file, or a bug in the source's or replica's MySQL code. If you want to check the source's binary log or \
                   replica's relay log, you will be able to know their names by issuing 'SHOW REPLICA STATUS' on this replica.";
        Failed::Error {
            number: ER_REPLICA_RELAY_LOG_READ_FAILURE,
            text: error!(ER_REPLICA_RELAY_LOG_READ_FAILURE, why),
        }
    }

    fn run(&mut self, reader: &mut Reader) -> Applied {
        loop {
            let next = match reader.next(self.thd) {
                Ok(Some(next)) => next,
                Ok(None) => return Ok(()),
                Err(_) => return Err(self.read_failed()),
            };
            self.until_before(&next.event)?;
            match self.apply(&next) {
                Ok(()) => {}
                Err(Failed::Error { number, text }) => {
                    if !self.retry(number, &text, reader) {
                        return Err(self.as_worker_error(number, text, &next));
                    }
                    continue;
                }
                Err(stopped) => return Err(stopped),
            }
            self.until_after()?;
        }
    }

    /// `has_temporary_error`, and the transaction from its start once more
    fn retry(&mut self, number: u32, text: &[u8], reader: &mut Reader) -> bool {
        let is_temporary = number == ER_LOCK_DEADLOCK || number == ER_LOCK_WAIT_TIMEOUT;
        if !is_temporary || self.retries >= GLOBAL.replica_transaction_retries.get() {
            return false;
        }
        self.cleanup(true);
        self.retries += 1;
        self.channel.worker.lock().trx.tried_in_vain(number, text, self.retries);
        self.channel.rli.lock().retried_trans += 1;
        reader.go_to(&self.group.start);
        let start = self.group.start.clone();
        self.group = Group {
            start,
            ..Group::default()
        };
        !crate::sleep(self.thd, &self.channel.sql, Duration::from_secs(self.retries.min(5)))
    }

    /// `Slave_worker::do_report`, and what the coordinator says then
    fn as_worker_error(&mut self, number: u32, text: Vec<u8>, next: &Next) -> Failed {
        let gtid = self.group.gtid.as_ref().map_or("ANONYMOUS".into(), Gtid::to_string);
        let gtid = match &self.group.gtid {
            None if !self.group.open => "NOT_YET_DETERMINED".to_owned(),
            _ => gtid,
        };
        let pos = next.event.header.log_pos;
        let log = if self.source_log.is_empty() {
            "FIRST"
        } else {
            &self.source_log
        };
        let prefix = format!("Worker 1 failed executing transaction '{gtid}' at source log {log}, end_log_pos {pos}");
        let whole = [prefix.as_bytes(), b"; ", &text].concat();
        let mut status = self.channel.worker.lock();
        status.error = LastError::new(number, &whole);
        self.channel.report_worker_error(number, &whole);
        self.worker_failed = true;
        let text = format!(
            "Coordinator stopped because there were error(s) in the worker(s). The most recent failure being: {prefix}. See error log and/or \
             performance_schema.replication_applier_status_by_worker table for more details about this failure or others, if any."
        );
        Failed::Error {
            number,
            text: text.into_bytes(),
        }
    }

    /// `cleanup_context`
    fn cleanup(&mut self, failed: bool) {
        self.rows.close(self.thd, !failed);
        self.maps.clear();
        if failed {
            trans_rollback_stmt(self.thd);
            let _ = trans_rollback(self.thd);
            self.thd.variables.original_commit_timestamp = UNDEFINED_COMMIT_TIMESTAMP;
            sql::mdl::MdlContext::release_transactional_locks(self.thd);
            binlog::rpl_gtid_state::update_on_end(self.thd, false);
            self.thd.gtid_next = GtidSpecification::default();
        }
        self.thd.variables.option_bits &= !(OPTION_NO_FOREIGN_KEY_CHECKS | OPTION_RELAXED_UNIQUE_CHECKS);
    }

    /// `is_until_satisfied_at_start_slave`
    fn until_at_start(&mut self) -> Applied {
        let mut rli = self.channel.rli.lock();
        let reached = match &rli.until {
            Until::SourcePos(name, pos) => {
                !rli.master_log_name.is_empty() && is_at(&rli.master_log_name, rli.master_log_pos, name, *pos)
            }
            Until::RelayPos(name, pos) => is_at(&rli.relay_log_name, rli.relay_log_pos, name, *pos),
            Until::BeforeGtids(set) => set.is_intersection_nonempty(&gtid_state().executed_gtids),
            Until::AfterGtids(set) => set.is_subset(&gtid_state().executed_gtids),
            _ => false,
        };
        // Without threads that work beside each other there is never a gap.
        if rli.until == Until::AfterMtsGaps {
            rli.until = Until::Done;
            return Err(Failed::Stopped);
        }
        if reached { Err(Failed::Stopped) } else { Ok(()) }
    }

    fn until_before(&mut self, event: &LogEvent) -> Applied {
        let rli = self.channel.rli.lock();
        let reached = match (&rli.until, &event.body) {
            (Until::BeforeGtids(set), Body::Gtid(gtid)) => {
                let gtid = gtid.gtid.as_ref();
                gtid.is_some_and(|g| set.contains_gtid(&g.tsid, g.gno))
            }
            // An event at the place or behind it stays, unless the source has begun another log.
            (Until::SourcePos(name, pos), Body::Gtid(_)) if !self.group.open => {
                let start = u64::from(event.header.log_pos).saturating_sub(event.header.data_written.into());
                is_at(&self.source_log, start, name, *pos)
            }
            (Until::RelayPos(name, pos), Body::Gtid(_)) if !self.group.open => {
                is_at(&rli.relay_log_name, rli.relay_log_pos, name, *pos)
            }
            _ => false,
        };
        if let (true, Until::BeforeGtids(set)) = (reached, &rli.until) {
            log_err!(
                INFORMATION_LEVEL,
                ER_REPLICA_SQL_THREAD_STOPPED_BEFORE_GTIDS_REACHED,
                &set.to_string()
            );
        }
        if reached { Err(Failed::Stopped) } else { Ok(()) }
    }

    fn until_after(&mut self) -> Applied {
        if self.group.open {
            return Ok(());
        }
        let rli = self.channel.rli.lock();
        let reached = match &rli.until {
            Until::SourcePos(name, pos) => is_at(&rli.master_log_name, rli.master_log_pos, name, *pos),
            Until::RelayPos(name, pos) => is_at(&rli.relay_log_name, rli.relay_log_pos, name, *pos),
            Until::AfterGtids(set) => set.is_subset(&gtid_state().executed_gtids),
            _ => false,
        };
        if reached { Err(Failed::Stopped) } else { Ok(()) }
    }

    /// `apply_event_and_update_pos`
    fn apply(&mut self, next: &Next) -> Applied {
        let header = &next.event.header;
        let is_own = u64::from(header.server_id) == GLOBAL.server_id.get();
        let about_log = matches!(
            next.event.body,
            Body::FormatDescription(_) | Body::Rotate(_) | Body::PreviousGtids(_) | Body::Stop
        );
        if !about_log && header.server_id != 0 {
            let exec_time = match &next.event.body {
                Body::Query(e) => i64::from(e.exec_time),
                _ => 0,
            };
            self.channel.rli.lock().last_master_timestamp = i64::from(header.when) + exec_time;
        }
        // `shall_skip`
        let skipped_as_own = is_own && !self.channel.rli.lock().replicate_same_server_id && !about_log;
        self.thd.server_id = header.server_id;
        self.thd.set_time();
        match &next.event.body {
            Body::Rotate(rotate) => return self.apply_rotate(rotate, header, next),
            Body::FormatDescription(_) => {
                // A source that has started again has not ended what it was sending.
                if self.group.open && !is_own && header.log_pos != 0 {
                    self.cleanup(true);
                    self.group = Group::default();
                }
                return Ok(());
            }
            Body::PreviousGtids(_) | Body::Stop | Body::Heartbeat(_) | Body::Other => return Ok(()),
            Body::Gtid(gtid) => return self.apply_gtid(gtid, header, next),
            _ => {}
        }
        if !self.group.open {
            self.group.open = true;
            self.group.start = next.after.clone();
        }
        if self.group.skip || skipped_as_own {
            if ends_group(&next.event.body, &mut self.group.begun) {
                self.end_group(next, false)?;
            }
            return Ok(());
        }
        let ends = match &next.event.body {
            Body::TransactionPayload(payload) => {
                let events = binlog::payload::events_of(payload, header.log_pos).map_err(|_| self.read_failed())?;
                let mut ends = false;
                for event in &events {
                    ends = self.apply_body(&event.body, &event.header, next)?;
                }
                ends
            }
            body => self.apply_body(body, header, next)?,
        };
        if ends {
            self.end_group(next, true)?;
        }
        Ok(())
    }

    /// An event of a transaction. `true`: it is the last one.
    fn apply_body(&mut self, body: &Body, header: &Header, next: &Next) -> Applied<bool> {
        match body {
            Body::Query(query) => self.apply_query(query, header, next),
            Body::Xid(_) => {
                self.store_position(next)?;
                self.run_statement(b"COMMIT")?;
                Ok(true)
            }
            Body::XaPrepare(xa) => {
                let what = if xa.one_phase { "COMMIT" } else { "PREPARE" };
                let phase = if xa.one_phase { " ONE PHASE" } else { "" };
                self.run_statement(format!("XA {what} {}{phase}", xa.xid).as_bytes())?;
                Ok(true)
            }
            Body::TableMap(map) => self.apply_table_map(map).map(|()| false),
            Body::Rows(rows) => self.apply_rows(rows, header).map(|()| false),
            Body::RowsQuery(text) => {
                self.thd.set_query(Some(text.as_slice().into()));
                Ok(false)
            }
            Body::Intvar(var) => {
                match var.type_ {
                    INSERT_ID_EVENT => self.thd.forced_insert_id = var.val,
                    _ => self.thd.first_successful_insert_id_in_prev_stmt = var.val,
                }
                Ok(false)
            }
            Body::Rand(seeds) => {
                self.thd.rand_seeds = [seeds[0] as u32, seeds[1] as u32];
                Ok(false)
            }
            Body::UserVar(var) => self.apply_user_var(var).map(|()| false),
            Body::BeginLoadQuery(block) | Body::AppendBlock(block) => {
                let is_first = matches!(body, Body::BeginLoadQuery(_));
                self.keep_block(block.file_id, &block.block, is_first).map(|()| false)
            }
            Body::DeleteFile(id) => {
                let _ = std::fs::remove_file(load_file_name(*id));
                Ok(false)
            }
            Body::Incident(incident) => {
                let text = String::from_utf8_lossy(&incident.message).into_owned();
                let text = error!(ER_REPLICA_INCIDENT, incident.description(), &text);
                Err(Failed::Error {
                    number: ER_REPLICA_INCIDENT,
                    text,
                })
            }
            _ => Ok(false),
        }
    }

    /// `Rotate_log_event::do_update_pos`
    fn apply_rotate(&mut self, rotate: &control_events::RotateEvent, header: &Header, next: &Next) -> Applied {
        // One of the relay log itself says nothing of the source.
        if header.flags & LOG_EVENT_RELAY_LOG_F != 0 {
            return Ok(());
        }
        self.source_log = String::from_utf8_lossy(&rotate.new_log_ident).into_owned();
        if self.group.open {
            return Ok(());
        }
        let mut rli = self.channel.rli.lock();
        rli.master_log_name.clone_from(&self.source_log);
        rli.master_log_pos = rotate.pos;
        rli.relay_log_name.clone_from(&next.after.name);
        rli.relay_log_pos = next.after.pos;
        rli.is_master_pos_invalid = false;
        let flushed = self.channel.flush_rli(&rli);
        drop(rli);
        self.channel.data_cond.notify_all();
        flushed.map_err(|_| self.position_failed())
    }

    fn position_failed(&self) -> Failed {
        let text = "It was not possible to update the positions of the relay log information: the replica may be in an inconsistent state.";
        Failed::Error {
            number: ER_UNKNOWN_ERROR,
            text: text.as_bytes().to_vec(),
        }
    }

    /// `Gtid_log_event::do_apply_event`
    fn apply_gtid(&mut self, event: &GtidEvent, header: &Header, next: &Next) -> Applied {
        if self.group.open {
            // The source sends the transaction once more from its start.
            self.cleanup(true);
        }
        let start = {
            let rli = self.channel.rli.lock();
            Place {
                name: rli.relay_log_name.clone(),
                pos: rli.relay_log_pos,
            }
        };
        self.group = Group {
            open: true,
            gtid: event.gtid.clone(),
            start,
            ..Group::default()
        };
        if u64::from(header.server_id) == GLOBAL.server_id.get() && !self.channel.rli.lock().replicate_same_server_id {
            self.group.skip = true;
            return Ok(());
        }
        {
            let mut rli = self.channel.rli.lock();
            if rli.skip_counter > 0 {
                rli.skip_counter -= 1;
                self.group.skip = true;
            }
        }
        let is_done = |g: &Gtid| gtid_state().executed_gtids.contains_gtid(&g.tsid, g.gno);
        let skipped = self.group.skip || event.gtid.as_ref().is_some_and(is_done);
        self.channel.worker.lock().trx.start(event, skipped);
        self.delay(event, header, next)?;
        let spec = match &event.gtid {
            Some(gtid) => {
                if gtid_mode::get() == gtid_mode::OFF {
                    let text = error!(ER_CANT_SET_GTID_NEXT_TO_GTID_WHEN_GTID_MODE_IS_OFF);
                    return Err(Failed::Error {
                        number: ER_CANT_SET_GTID_NEXT_TO_GTID_WHEN_GTID_MODE_IS_OFF,
                        text,
                    });
                }
                if is_done(gtid) {
                    self.group.skip = true;
                    return Ok(());
                }
                GtidSpecification::Assigned(gtid.clone())
            }
            None => match self.assigned_gtid() {
                Some(gtid) => {
                    self.group.gtid = Some(gtid.clone());
                    GtidSpecification::Assigned(gtid)
                }
                None => GtidSpecification::Anonymous,
            },
        };
        if self.group.skip {
            return Ok(());
        }
        self.thd.gtid_next = GtidSpecification::default();
        let variables = &mut self.thd.variables;
        variables.original_commit_timestamp = event.original_commit_timestamp;
        variables.original_server_version = event.original_server_version;
        variables.immediate_server_version = event.immediate_server_version;
        set_gtid_next(self.thd, spec).map_err(|r| self.failed(r, None))
    }

    /// `ASSIGN_GTIDS_TO_ANONYMOUS_TRANSACTIONS`: the next number of the UUID that the channel gives
    fn assigned_gtid(&self) -> Option<Gtid> {
        let uuid = match &self.channel.rli.lock().assign_gtids {
            AssignGtids::Off => return None,
            AssignGtids::Local(uuid) | AssignGtids::Uuid(uuid) => Uuid::parse(uuid.as_bytes()).ok()?,
        };
        let tsid = Tsid {
            uuid,
            tag: String::new(),
        };
        let state = gtid_state();
        let taken = state.executed_gtids.intervals(&tsid).first();
        let gno = match taken {
            Some(iv) if iv.start == 1 => iv.end,
            _ => 1,
        };
        Some(Gtid { tsid, gno })
    }

    /// `sql_delay_event`
    fn delay(&mut self, event: &GtidEvent, header: &Header, _: &Next) -> Applied {
        let delay = u64::from(self.channel.rli.lock().sql_delay);
        if delay == 0 {
            return Ok(());
        }
        let end = match event.immediate_commit_timestamp {
            0 => {
                let diff = self.channel.mi.lock().clock_diff_with_master;
                (i64::from(header.when) + diff) as u64 + delay
            }
            micros => micros.div_ceil(1_000_000) + delay,
        };
        let now = my_micro_time() / 1_000_000;
        if end <= now {
            return Ok(());
        }
        self.channel.rli.lock().sql_delay_end = end;
        let stage = self.thd.enter_stage(stage_sql_thd_waiting_until_delay);
        let stopped = crate::sleep(self.thd, &self.channel.sql, Duration::from_secs(end - now));
        self.thd.enter_stage(stage);
        if stopped { Err(Failed::Stopped) } else { Ok(()) }
    }

    /// The error of the statement as the channel tells it
    pub fn failed(&mut self, _: Reported, text: Option<Vec<u8>>) -> Failed {
        if self.killed() && !self.thd.da().is_error() {
            return Failed::Stopped;
        }
        let (number, message) = statement_error(self.thd);
        Failed::Error {
            number,
            text: text.unwrap_or(message),
        }
    }

    fn run_statement(&mut self, text: &[u8]) -> Applied {
        let done = sql::execute_query_bytes(self.thd, text);
        done.map_err(|r| self.failed(r, None))
    }

    /// The row of `slave_relay_log_info` that the transaction commits with itself
    fn store_position(&mut self, next: &Next) -> Applied {
        let row = {
            let rli = self.channel.rli.lock();
            let mut row = rli.row(&self.channel.name);
            use sql::rpl_sys_table_access::InfoValue::{Number, Text};
            row[1] = Text(next.after.name.clone().into_bytes());
            row[2] = Number(next.after.pos);
            row[3] = Text(self.source_log.clone().into_bytes());
            row[4] = Number(next.event.header.log_pos.into());
            row
        };
        let stored = sql::rpl_sys_table_access::write_info_in_transaction(self.thd, crate::rpl_rli::TABLE, &row);
        stored.map_err(|r| self.failed(r, None))
    }

    /// The transaction is done: `inc_group_relay_log_pos`.
    fn end_group(&mut self, next: &Next, applied: bool) -> Applied {
        self.maps.clear();
        self.retries = 0;
        self.group = Group::default();
        self.channel.worker.lock().trx.finish();
        self.thd.variables.original_commit_timestamp = UNDEFINED_COMMIT_TIMESTAMP;
        self.thd.gtid_next = GtidSpecification::default();
        self.thd.set_query(None);
        let mut rli = self.channel.rli.lock();
        rli.relay_log_name.clone_from(&next.after.name);
        rli.relay_log_pos = next.after.pos;
        rli.master_log_name.clone_from(&self.source_log);
        if next.event.header.log_pos != 0 {
            rli.master_log_pos = next.event.header.log_pos.into();
        }
        rli.is_master_pos_invalid = false;
        // An XID has committed the place with the transaction; others are their own.
        let with_xid = applied && matches!(next.event.body, Body::Xid(_));
        let flushed = if with_xid { Ok(()) } else { self.channel.flush_rli(&rli) };
        drop(rli);
        self.channel.data_cond.notify_all();
        self.purge(next);
        flushed.map_err(|_| self.position_failed())
    }

    /// `purge_first_log`: files whose events are all applied go.
    fn purge(&mut self, next: &Next) {
        if GLOBAL.relay_log_purge.get() {
            let _ = self.channel.relay_log.purge_before(&next.after.name);
        }
    }

    /// `User_var_log_event::do_apply_event`
    fn apply_user_var(&mut self, var: &UserVarEvent) -> Applied {
        item::item_func_var::set_user_var_from_log(self.thd, var).map_err(|r| self.failed(r, None))
    }

    fn keep_block(&mut self, file_id: u32, block: &[u8], is_first: bool) -> Applied {
        use std::io::Write;
        let name = load_file_name(file_id);
        let mut options = std::fs::File::options();
        options.write(true).create(true).append(!is_first).truncate(is_first);
        let written = options.open(&name).and_then(|mut f| f.write_all(block));
        written.map_err(|e| {
            let text = error_log::my_strerror(&e);
            Failed::Error {
                number: ER_REPLICA_FATAL_ERROR,
                text: format!("Error in Append_block event: write to '{name}' failed: {text}").into_bytes(),
            }
        })
    }

    /// `Query_log_event::do_apply_event`. `true`: the transaction ends with it.
    fn apply_query(&mut self, event: &QueryEvent, header: &Header, next: &Next) -> Applied<bool> {
        let query = &event.query[..];
        let begins = query == b"BEGIN" || query.starts_with(b"XA START");
        let ends = query == b"COMMIT" || query == b"ROLLBACK" || !self.group.begun && !begins;
        self.group.begun |= begins;
        let (db, passes) = {
            let rli = self.channel.rli.lock();
            let db = rli.filter.rewrite(&event.db).to_vec();
            let passes = is_trans_keyword(query) || rli.filter.db_ok(Some(&db), false);
            (db, passes)
        };
        if !passes {
            return Ok(ends);
        }
        if query == b"COMMIT" {
            self.store_position(next)?;
        }
        self.set_environment(event, header, &db);
        let file;
        let mut text = query.to_vec();
        if let Some(LoadQuery {
            file_id,
            fn_pos_start,
            fn_pos_end,
            dup_handling,
        }) = &event.load
        {
            file = load_file_name(*file_id);
            let what = match *dup_handling {
                0 => format!(" INFILE '{file}' INTO"),
                1 => format!(" INFILE '{file}' IGNORE INTO"),
                _ => format!(" INFILE '{file}' REPLACE INTO"),
            };
            let (start, end) = (*fn_pos_start as usize, *fn_pos_end as usize);
            if start <= end && end <= text.len() {
                text.splice(start..end, what.into_bytes());
            }
        }
        // What failed there, too, or is passed over here leaves nothing behind.
        let expected = u32::from(event.error_code);
        let unexpected = [
            ER_NET_READ_ERROR,
            ER_QUERY_INTERRUPTED,
            ER_SERVER_SHUTDOWN,
            ER_NEW_ABORTING_CONNECTION,
            ER_NET_ERROR_ON_WRITE,
        ];
        if unexpected.contains(&expected) && !crate::is_skipped_error(expected) {
            let text = error!(ER_ERROR_ON_SOURCE, expected, query);
            return Err(Failed::Error {
                number: ER_ERROR_ON_SOURCE,
                text,
            });
        }
        let done = sql::execute_query_bytes(self.thd, &text);
        self.thd.user_time = 0;
        self.thd.variables.pseudo_thread_id = self.thd.shared.thread_id;
        if let Some(load) = &event.load {
            let _ = std::fs::remove_file(load_file_name(load.file_id));
        }
        let (mut number, message) = match done {
            Ok(()) => (0, Vec::new()),
            Err(_) => statement_error(self.thd),
        };
        if number != 0 && self.killed() {
            return Err(Failed::Stopped);
        }
        if number == ER_BAD_TABLE_ERROR && expected == 0 && self.thd.sql_command == Sqlcom::DropTable {
            // The source has dropped a temporary table that a restart has taken from this server.
            let words = text.split(|c| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty());
            if words.take(4).any(|w| w.eq_ignore_ascii_case(b"temporary")) {
                number = 0;
            }
        }
        let of_concurrency = |n| [ER_LOCK_WAIT_TIMEOUT, ER_LOCK_DEADLOCK, ER_XA_RBDEADLOCK].contains(&n);
        let is_skipped = crate::is_skipped_error(number);
        if expected != 0
            && number != expected
            && !of_concurrency(expected)
            && !is_skipped
            && !crate::is_skipped_error(expected)
            && !crate::is_skipped_error(ER_INCONSISTENT_ERROR)
        {
            let was = text_in(expected, "eng");
            let here = if number == 0 { b"no error".to_vec() } else { message };
            let text = error!(ER_INCONSISTENT_ERROR, was, expected, &here[..], number, &db[..], query);
            return Err(Failed::Error {
                number: ER_INCONSISTENT_ERROR,
                text,
            });
        }
        if number != 0 && (number != expected || of_concurrency(expected)) && !is_skipped {
            let text = [
                b"Error '",
                &message[..],
                b"' on query. Default database: '",
                &db,
                b"'. Query: '",
                query,
                b"'",
            ]
            .concat();
            return Err(Failed::Error { number, text });
        }
        self.thd.slot::<Replicated>().table_map_for_update = 0;
        if self.thd.variables.option_bits & OPTION_BEGIN == 0 {
            // A statement that is passed over or whose error does not count is a transaction all the same.
            session_log::gtid_end_transaction(self.thd).map_err(|r| self.failed(r, None))?;
        }
        self.thd.da().reset_status();
        self.thd.da().reset_conditions();
        Ok(ends)
    }

    /// The session gets what the one on the source had.
    fn set_environment(&mut self, event: &QueryEvent, header: &Header, db: &[u8]) {
        const WRITTEN: u64 = OPTION_AUTO_IS_NULL | OPTION_NO_FOREIGN_KEY_CHECKS | OPTION_RELAXED_UNIQUE_CHECKS;
        let thd = &mut *self.thd;
        thd.set_db((!db.is_empty()).then(|| db.into()));
        let status = &event.status;
        let micros = status.microseconds.map_or(0, u64::from);
        thd.user_time = u64::from(header.when) * 1_000_000 + micros;
        thd.set_time();
        thd.invoker.clone_from(&status.invoker);
        let v = &mut thd.variables;
        v.pseudo_thread_id = event.thread_id;
        v.enable_cascade_triggers = status.enable_cascade_triggers.unwrap_or(false);
        if let Some(flags) = status.flags2 {
            v.option_bits = v.option_bits & !WRITTEN | u64::from(flags) & WRITTEN;
        }
        if let Some(mode) = status.sql_mode {
            v.sql_mode = v.sql_mode & MODE_NO_DIR_IN_CREATE | mode & !MODE_NO_DIR_IN_CREATE;
        }
        let [increment, offset] = status.auto_increment.unwrap_or([1, 1]);
        (v.auto_increment_increment, v.auto_increment_offset) = (increment.into(), offset.into());
        if let Some([client, connection, server]) = status.charset {
            v.character_set_client = CollationId(client);
            v.collation_connection = CollationId(connection);
            v.collation_server = CollationId(server);
        }
        if !status.time_zone.is_empty() {
            v.time_zone = Some(status.time_zone.as_slice().into());
        }
        v.lc_time_names = status.lc_time_names.into();
        if status.default_collation_for_utf8mb4 != 0 {
            v.default_collation_for_utf8mb4 = CollationId(status.default_collation_for_utf8mb4);
        }
        if let Some(explicit) = status.explicit_defaults_ts {
            v.explicit_defaults_for_timestamp = explicit;
        }
        let rli = self.channel.rli.lock();
        if let (Some(require), PkCheck::Stream) = (status.sql_require_primary_key, rli.require_table_primary_key_check)
        {
            v.sql_require_primary_key = require;
        }
        if let Some(encrypt) = status.default_table_encryption {
            v.default_table_encryption = encrypt;
        }
        drop(rli);
        thd.slot::<Replicated>().table_map_for_update = status.table_map_for_update;
    }
}

/// Whether a place of a log is at another or behind it. A log with a higher number is behind.
fn is_at(name: &str, pos: u64, until: &str, until_pos: u64) -> bool {
    let split = |n: &str| {
        let base = n.rsplit('/').next().unwrap_or(n);
        let (stem, number) = base.rsplit_once('.').unwrap_or((base, "0"));
        (stem.to_owned(), number.parse::<u64>().unwrap_or(0))
    };
    let ((stem, number), (until_stem, until_number)) = (split(name), split(until));
    stem == until_stem && (number > until_number || number == until_number && pos >= until_pos)
}

/// `ends_group`, for a transaction that is passed over
fn ends_group(body: &Body, begun: &mut bool) -> bool {
    match body {
        Body::Query(e) if e.query == b"BEGIN" || e.query.starts_with(b"XA START") => {
            *begun = true;
            false
        }
        Body::Query(e) => !*begun || e.query == b"COMMIT" || e.query == b"ROLLBACK",
        Body::Xid(_) | Body::XaPrepare(_) | Body::TransactionPayload(_) => true,
        _ => false,
    }
}

fn load_file_name(file_id: u32) -> String {
    let dir = GLOBAL.replica_load_tmpdir.get().or_else(|| GLOBAL.tmpdir.get());
    let dir = dir.map_or("/tmp".into(), |d| String::from_utf8_lossy(&d).into_owned());
    let dir = dir.split(':').next().unwrap_or("/tmp").trim_end_matches('/').to_owned();
    format!("{dir}/SQL_LOAD-{}-{file_id}.data", GLOBAL.server_id.get())
}
