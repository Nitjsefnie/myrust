// Copyright (c) 2008, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, storage/perfschema/pfs.cc (the stages, statements, transactions, waits and errors),
// pfs_events_{stages,statements,transactions,waits}.cc.

//! The events of a thread: what it does now, what it did last, and the sums.
//!
//! Who does something has a locker for it from the start to the end, or none while it is not measured.

use crate::digest::{Digest, count_digest, count_undigested};
use crate::program::{PreparedStmt, Program};
use crate::stat::*;
use crate::{Consumer, InstrClass, Key, PfsThread, current_thread};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::panic::Location;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::{SystemTime, UNIX_EPOCH};

/// `enum_event_type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventType {
    Transaction,
    Statement,
    Stage,
    Wait,
}

/// An event that another one happened in
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nesting {
    pub event_id: u64,
    pub event_type: EventType,
}

/// What every event has. The times are nanoseconds since the start of the server.
#[derive(Clone, Copy, Debug)]
pub struct Event {
    pub thread_internal_id: u64,
    pub event_id: u64,
    /// The last event in it
    pub end_event_id: Option<u64>,
    pub class: &'static InstrClass,
    /// `None`: it is not timed.
    pub timer_start: Option<u64>,
    pub timer_end: Option<u64>,
    pub nesting: Option<Nesting>,
    pub source: &'static Location<'static>,
}

/// `PFS_events_stages`
#[derive(Clone, Debug)]
pub struct StageEvent {
    pub event: Event,
    /// `WORK_COMPLETED`, `WORK_ESTIMATED`
    pub progress: Option<(u64, u64)>,
}

/// The program that a statement stands in
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectName {
    pub object_type: &'static str,
    pub schema: Vec<u8>,
    pub name: Vec<u8>,
}

/// `PFS_events_statements`
#[derive(Clone, Debug)]
pub struct StatementEvent {
    pub event: Event,
    pub nesting_level: u32,
    pub statement_id: u64,
    pub sql_text: Option<Arc<[u8]>>,
    /// The number of its collation
    pub sql_text_cs: u32,
    pub digest: Option<Arc<Digest>>,
    pub current_schema: Option<Arc<[u8]>>,
    pub object: Option<ObjectName>,
    pub outcome: Outcome,
    pub counters: StatementCounters,
    pub cpu_time: u64,
}

/// What the diagnostics area says at the end
#[derive(Clone, Debug, Default)]
pub struct Outcome {
    pub message_text: Option<Vec<u8>>,
    pub sql_errno: u32,
    pub sqlstate: Option<[u8; 5]>,
    pub errors: u64,
    pub warnings: u64,
}

/// `enum_transaction_state`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransactionState {
    Active,
    Committed,
    RolledBack,
}

/// `PFS_events_transactions`
#[derive(Clone, Debug)]
pub struct TransactionEvent {
    pub event: Event,
    pub state: TransactionState,
    pub trx_id: Option<u64>,
    pub gtid: Vec<u8>,
    /// Format, `gtrid`, `bqual` and the state
    pub xid: Option<(i64, Vec<u8>, Vec<u8>)>,
    pub xa_state: Option<&'static str>,
    pub is_read_only: bool,
    pub isolation_level: &'static str,
    pub autocommit: bool,
    pub savepoint_count: u64,
    pub rollback_to_savepoint_count: u64,
    pub release_savepoint_count: u64,
}

/// What a wait is for
#[derive(Clone, Debug, Default)]
pub struct WaitObject {
    /// `TABLE`, `TEMPORARY TABLE`, `FILE`, `SOCKET` or the kind of a lock on a name
    pub object_type: Option<&'static str>,
    pub schema: Option<Arc<[u8]>>,
    pub name: Option<Arc<[u8]>>,
    pub index_name: Option<Arc<str>>,
    pub instance: u64,
}

/// `PFS_events_waits`
#[derive(Clone, Debug)]
pub struct WaitEvent {
    pub event: Event,
    pub object: WaitObject,
    pub operation: &'static str,
    /// Bytes, or rows
    pub number_of_bytes: Option<u64>,
}

/// How many events a history has at most: of a thread, and of all.
pub static WAITS_HISTORY: [AtomicUsize; 2] = [AtomicUsize::new(10), AtomicUsize::new(10_000)];
pub static STAGES_HISTORY: [AtomicUsize; 2] = [AtomicUsize::new(10), AtomicUsize::new(10_000)];
pub static STATEMENTS_HISTORY: [AtomicUsize; 2] = [AtomicUsize::new(10), AtomicUsize::new(10_000)];
pub static TRANSACTIONS_HISTORY: [AtomicUsize; 2] = [AtomicUsize::new(10), AtomicUsize::new(10_000)];
/// `performance_schema_max_statement_stack`, `performance_schema_max_sql_text_length`
pub static STATEMENT_STACK: AtomicUsize = AtomicUsize::new(10);
pub static MAX_SQL_TEXT: AtomicUsize = AtomicUsize::new(1024);
/// `nested_statement_lost`, `locker_lost`
pub static NESTED_STATEMENT_LOST: AtomicU64 = AtomicU64::new(0);
pub static LOCKER_LOST: AtomicU64 = AtomicU64::new(0);

const WAIT_STACK_SIZE: usize = 4;

/// The events of all threads that ended last; a consumer of its own fills each.
pub static WAITS_LONG: Mutex<VecDeque<WaitEvent>> = Mutex::new(VecDeque::new());
pub static STAGES_LONG: Mutex<VecDeque<StageEvent>> = Mutex::new(VecDeque::new());
pub static STATEMENTS_LONG: Mutex<VecDeque<StatementEvent>> = Mutex::new(VecDeque::new());
pub static TRANSACTIONS_LONG: Mutex<VecDeque<TransactionEvent>> = Mutex::new(VecDeque::new());

/// The events of a thread. Those that run now come first, the newest of the histories last.
#[derive(Debug, Default)]
pub struct ThreadEvents {
    next_event_id: u64,
    waits: Vec<WaitEvent>,
    last_wait: Option<WaitEvent>,
    stage: Option<StageEvent>,
    statements: Vec<StatementEvent>,
    last_statement: Option<StatementEvent>,
    transaction: Option<TransactionEvent>,
    pub waits_history: VecDeque<WaitEvent>,
    pub stages_history: VecDeque<StageEvent>,
    pub statements_history: VecDeque<StatementEvent>,
    pub transactions_history: VecDeque<TransactionEvent>,
    pub stats: Stats,
}

/// Nanoseconds since the start of the server
#[inline]
pub fn timer() -> u64 {
    static START: LazyLock<u64> = LazyLock::new(crate::clock::monotonic);
    crate::clock::monotonic().saturating_sub(*START)
}

/// Microseconds since 1970
pub fn now_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

fn insert<T>(history: &mut VecDeque<T>, event: T, size: &AtomicUsize) {
    let size = size.load(Relaxed);
    while history.len() >= size.max(1) {
        history.pop_front();
    }
    if size > 0 {
        history.push_back(event);
    }
}

impl ThreadEvents {
    fn event_id(&mut self) -> u64 {
        self.next_event_id += 1;
        self.next_event_id
    }

    /// The innermost statement, stage or wait around what happens now
    fn innermost(&self) -> Option<Nesting> {
        let of = |event: &Event, event_type| Nesting {
            event_id: event.event_id,
            event_type,
        };
        let wait = self.waits.last().map(|w| of(&w.event, EventType::Wait));
        let stage = || self.stage.as_ref().map(|s| of(&s.event, EventType::Stage));
        let statement = || self.statements.last().map(|s| of(&s.event, EventType::Statement));
        let stage_is_inner = self
            .stage
            .as_ref()
            .zip(self.statements.last())
            .is_none_or(|(stage, statement)| stage.event.event_id > statement.event.event_id);
        match stage_is_inner {
            true => wait.or_else(stage).or_else(statement),
            false => wait.or_else(statement),
        }
    }

    pub fn current_waits(&self) -> impl Iterator<Item = &WaitEvent> {
        let last = self.waits.is_empty().then_some(self.last_wait.as_ref()).flatten();
        self.waits.iter().chain(last)
    }
    pub fn current_stage(&self) -> Option<&StageEvent> {
        self.stage.as_ref()
    }
    /// The statements that run, or the last one.
    pub fn current_statements(&self) -> impl Iterator<Item = &StatementEvent> {
        let last = self
            .statements
            .is_empty()
            .then_some(self.last_statement.as_ref())
            .flatten();
        self.statements.iter().chain(last)
    }
    pub fn current_transaction(&self) -> Option<&TransactionEvent> {
        self.transaction.as_ref()
    }
    pub fn current_event_id(&self) -> u64 {
        self.next_event_id
    }

    /// TRUNCATE of the tables of current events
    pub fn forget_waits(&mut self) {
        self.last_wait = None;
    }
    pub fn forget_statements(&mut self) {
        self.last_statement = None;
    }
    pub fn forget_transaction(&mut self) {
        if self
            .transaction
            .as_ref()
            .is_some_and(|t| t.state != TransactionState::Active)
        {
            self.transaction = None;
        }
    }
}

/// Whether this thread is measured: `None` if nothing is, otherwise the thread that gets the sums, or nobody for those of the server.
#[inline]
fn measured(class: &InstrClass) -> Option<Option<Arc<PfsThread>>> {
    if !class.is_enabled() || !Consumer::GlobalInstrumentation.is_on() {
        return None;
    }
    if !Consumer::ThreadInstrumentation.is_on() {
        return Some(None);
    }
    current_thread().filter(|thread| thread.is_enabled()).map(Some)
}

// Statements

/// `PSI_statement_locker_state`
#[derive(Debug)]
pub struct StatementLocker {
    class: &'static InstrClass,
    /// Nobody measures it, or no longer.
    is_off: bool,
    thread: Option<Arc<PfsThread>>,
    /// It stands on the stack of its thread.
    has_event: bool,
    timer_start: Option<u64>,
    digest: Option<Arc<Digest>>,
    schema: Option<Arc<[u8]>>,
    text: Option<Arc<[u8]>>,
    text_cs: u32,
    program: Option<Arc<Program>>,
    prepared: Option<(Arc<PreparedStmt>, bool)>,
}

/// `start_statement`
#[track_caller]
pub fn start_statement(
    key: Option<&'static InstrClass>,
    schema: Option<Arc<[u8]>>,
    program: Option<Arc<Program>>,
) -> Option<Box<StatementLocker>> {
    let class = key?;
    let thread = measured(class)?;
    let timer_start = class.is_timed().then(timer);
    let mut has_event = false;
    if let Some(thread) = &thread
        && Consumer::EventsStatementsCurrent.is_on()
    {
        let mut events = thread.events.lock();
        let event_id = events.event_id();
        if events.statements.len() >= STATEMENT_STACK.load(Relaxed) {
            NESTED_STATEMENT_LOST.fetch_add(1, Relaxed);
        } else {
            let parent = events
                .statements
                .last()
                .map(|s| (s.event.event_id, s.nesting_level + 1));
            let mut nesting = parent.map(|(event_id, _)| Nesting {
                event_id,
                event_type: EventType::Statement,
            });
            if let Some(t) = events
                .transaction
                .as_ref()
                .filter(|t| t.state == TransactionState::Active)
                && parent.is_none_or(|(id, _)| t.event.event_id > id)
            {
                nesting = Some(Nesting {
                    event_id: t.event.event_id,
                    event_type: EventType::Transaction,
                });
            }
            events.statements.push(StatementEvent {
                event: Event {
                    thread_internal_id: thread.thread_internal_id,
                    event_id,
                    end_event_id: None,
                    class,
                    timer_start,
                    timer_end: None,
                    nesting,
                    source: Location::caller(),
                },
                nesting_level: parent.map_or(0, |(_, level)| level),
                statement_id: 0,
                sql_text: None,
                sql_text_cs: 0,
                digest: None,
                current_schema: schema.clone(),
                object: program.as_ref().map(|p| p.name.clone()),
                outcome: Outcome::default(),
                counters: StatementCounters::default(),
                cpu_time: 0,
            });
            has_event = true;
        }
    }
    Some(Box::new(StatementLocker {
        class,
        is_off: false,
        thread,
        has_event,
        timer_start,
        digest: None,
        schema,
        text: None,
        text_cs: 0,
        program,
        prepared: None,
    }))
}

impl StatementLocker {
    fn change(&self, change: impl FnOnce(&mut StatementEvent)) {
        if self.has_event
            && let Some(thread) = &self.thread
            && let Some(event) = thread.events.lock().statements.last_mut()
        {
            change(event);
        }
    }

    /// `refine_statement`: what it is, now that it is known.
    pub fn refine(&mut self, class: Option<&'static InstrClass>) {
        match class.filter(|class| class.is_enabled()) {
            None => {
                self.is_off = true;
                if self.has_event
                    && let Some(thread) = &self.thread
                {
                    thread.events.lock().statements.pop();
                }
                self.has_event = false;
            }
            Some(class) => {
                self.class = class;
                if !class.is_timed() {
                    self.timer_start = None;
                }
                self.change(|event| event.event.class = class);
            }
        }
    }

    /// `set_statement_text`, `set_statement_query_id`
    pub fn set_text(&mut self, text: &Arc<[u8]>, cs: u32, query_id: u64) {
        let max = MAX_SQL_TEXT.load(Relaxed);
        self.text = Some(text.clone());
        self.text_cs = cs;
        self.change(|event| {
            event.sql_text = Some(match text.get(..max) {
                Some(start) if start.len() < text.len() => start.into(),
                _ => text.clone(),
            });
            event.sql_text_cs = cs;
            event.statement_id = query_id;
        });
    }

    pub fn wants_digest(&self) -> bool {
        !self.is_off && Consumer::StatementsDigest.is_on()
    }

    pub fn digest(&self) -> Option<Arc<Digest>> {
        self.digest.clone()
    }

    /// `digest_end`, `digest_set`
    pub fn set_digest(&mut self, digest: Arc<Digest>) {
        self.change(|event| event.digest = Some(digest.clone()));
        self.digest = Some(digest);
    }

    /// It prepares a statement, or executes one.
    pub fn set_prepared(&mut self, prepared: Arc<PreparedStmt>, is_execution: bool) {
        self.prepared = Some((prepared, is_execution));
    }

    pub(crate) fn program_name(&self) -> Option<ObjectName> {
        self.program.as_ref().map(|program| program.name.clone())
    }

    pub fn event_id(&self) -> Option<u64> {
        let thread = self.thread.as_ref().filter(|_| self.has_event)?;
        thread.events.lock().statements.last().map(|s| s.event.event_id)
    }

    /// `end_statement`
    pub fn end(self, outcome: Outcome, counters: StatementCounters) {
        if self.is_off {
            return;
        }
        let timer_end = self.timer_start.map(|_| timer());
        let time = self.timer_start.zip(timer_end).map(|(start, end)| end - start);
        let mut all = StatementStat {
            error_count: outcome.errors,
            warning_count: outcome.warnings,
            counters,
            ..StatementStat::default()
        };
        all.timer.add(1, time);
        let index = self.class.index;
        match &self.thread {
            None => crate::GLOBAL_STATS.lock().statements.of(index).aggregate(&all),
            Some(thread) => {
                let mut events = thread.events.lock();
                events.stats.statements.of(index).aggregate(&all);
                if self.has_event
                    && let Some(mut event) = events.statements.pop()
                {
                    (event.outcome, event.counters) = (outcome, counters);
                    event.event.timer_end = timer_end;
                    event.event.end_event_id = Some(events.next_event_id);
                    if thread.has_history() {
                        if Consumer::EventsStatementsHistoryLong.is_on() {
                            insert(&mut STATEMENTS_LONG.lock(), event.clone(), &STATEMENTS_HISTORY[1]);
                        }
                        if Consumer::EventsStatementsHistory.is_on() {
                            insert(&mut events.statements_history, event.clone(), &STATEMENTS_HISTORY[0]);
                        }
                    }
                    if events.statements.is_empty() {
                        events.last_statement = Some(event);
                    }
                }
            }
        }
        match &self.digest {
            Some(digest) if self.wants_digest() => {
                let text = self.text.as_ref().map(|text| (&text[..], self.text_cs));
                count_digest(self.schema.as_ref(), digest, &all, time, text);
            }
            _ => count_undigested(time),
        }
        if let Some(program) = &self.program {
            program.stat.lock().1.aggregate(&all);
        }
        if let Some((prepared, is_execution)) = &self.prepared {
            let mut stat = prepared.stat.lock();
            match is_execution {
                true => stat.execute.aggregate(&all),
                false => stat.prepare.add(1, time),
            }
        }
    }
}

// Stages

/// `start_stage`, `end_stage`: the thread leaves the stage that it is in, and enters another if there is one.
#[track_caller]
pub fn start_stage(class: Option<&'static InstrClass>) {
    if !Consumer::GlobalInstrumentation.is_on() {
        return;
    }
    let source = Location::caller();
    crate::with_current_thread(|thread| {
        if Consumer::ThreadInstrumentation.is_on() && !thread.is_enabled() {
            return;
        }
        let class = class.filter(|class| class.is_enabled());
        if class.is_none() && !thread.in_stage.load(Relaxed) {
            return;
        }
        let now = timer();
        let mut events = thread.events.lock();
        if let Some(mut old) = events.stage.take() {
            old.event.timer_end = old.event.timer_start.map(|_| now);
            let time = old.event.timer_start.map(|start| now - start);
            events.stats.stages.of(old.event.class.index).add(1, time);
            if Consumer::EventsStagesCurrent.is_on() {
                old.event.end_event_id = Some(events.next_event_id);
                if thread.has_history() {
                    if Consumer::EventsStagesHistoryLong.is_on() {
                        insert(&mut STAGES_LONG.lock(), old.clone(), &STAGES_HISTORY[1]);
                    }
                    if Consumer::EventsStagesHistory.is_on() {
                        insert(&mut events.stages_history, old, &STAGES_HISTORY[0]);
                    }
                }
            }
        }
        thread.in_stage.store(class.is_some(), Relaxed);
        let Some(class) = class else { return };
        let event_id = match Consumer::EventsStagesCurrent.is_on() {
            true => events.event_id(),
            false => 0,
        };
        let nesting = events.statements.last().map(|s| Nesting {
            event_id: s.event.event_id,
            event_type: EventType::Statement,
        });
        events.stage = Some(StageEvent {
            event: Event {
                thread_internal_id: thread.thread_internal_id,
                event_id,
                end_event_id: None,
                class,
                timer_start: class.is_timed().then_some(now),
                timer_end: None,
                nesting,
                source,
            },
            progress: class.properties.contains("progress").then_some((0, 0)),
        });
    });
}

/// `mysql_stage_set_work_completed`, `…_estimated`
pub fn set_stage_progress(completed: u64, estimated: u64) {
    crate::with_current_thread(|thread| {
        if let Some(progress) = thread
            .events
            .lock()
            .stage
            .as_mut()
            .and_then(|stage| stage.progress.as_mut())
        {
            *progress = (completed, estimated);
        }
    });
}

// Transactions

static TRANSACTION: Key = Key::new("transaction");

/// `PSI_transaction_locker_state`
#[derive(Debug)]
pub struct TransactionLocker {
    thread: Option<Arc<PfsThread>>,
    has_event: bool,
    timer_start: Option<u64>,
    is_read_only: bool,
    stat: TransactionStat,
}

/// `get_thread_transaction_locker`, `start_transaction`
#[track_caller]
pub fn start_transaction(
    isolation_level: &'static str,
    is_read_only: bool,
    autocommit: bool,
) -> Option<Box<TransactionLocker>> {
    let class = TRANSACTION.class()?;
    let thread = measured(class)?;
    let timer_start = class.is_timed().then(timer);
    let mut has_event = false;
    if let Some(thread) = &thread
        && Consumer::EventsTransactionsCurrent.is_on()
    {
        has_event = true;
        let mut events = thread.events.lock();
        let event_id = events.event_id();
        let nesting = events.statements.last().map(|s| Nesting {
            event_id: s.event.event_id,
            event_type: EventType::Statement,
        });
        events.transaction = Some(TransactionEvent {
            event: Event {
                thread_internal_id: thread.thread_internal_id,
                event_id,
                end_event_id: None,
                class,
                timer_start,
                timer_end: None,
                nesting,
                source: Location::caller(),
            },
            state: TransactionState::Active,
            trx_id: None,
            gtid: b"AUTOMATIC".to_vec(),
            xid: None,
            xa_state: None,
            is_read_only,
            isolation_level,
            autocommit,
            savepoint_count: 0,
            rollback_to_savepoint_count: 0,
            release_savepoint_count: 0,
        });
    }
    Some(Box::new(TransactionLocker {
        thread,
        has_event,
        timer_start,
        is_read_only,
        stat: TransactionStat::default(),
    }))
}

impl TransactionLocker {
    /// What becomes known of it later
    pub fn change(&self, change: impl FnOnce(&mut TransactionEvent)) {
        if self.has_event
            && let Some(thread) = &self.thread
            && let Some(event) = thread.events.lock().transaction.as_mut()
        {
            change(event);
        }
    }

    pub fn inc_savepoints(&mut self) {
        self.stat.savepoint_count += 1;
        self.change(|t| t.savepoint_count += 1);
    }
    pub fn inc_rollback_to_savepoint(&mut self) {
        self.stat.rollback_to_savepoint_count += 1;
        self.change(|t| t.rollback_to_savepoint_count += 1);
    }
    pub fn inc_release_savepoint(&mut self) {
        self.stat.release_savepoint_count += 1;
        self.change(|t| t.release_savepoint_count += 1);
    }

    /// `end_transaction`
    pub fn end(mut self, commit: bool) {
        let timer_end = self.timer_start.map(|_| timer());
        let time = self.timer_start.zip(timer_end).map(|(start, end)| end - start);
        match self.is_read_only {
            true => self.stat.read_only.add(1, time),
            false => self.stat.read_write.add(1, time),
        }
        let Some(thread) = &self.thread else {
            crate::GLOBAL_STATS.lock().transactions.aggregate(&self.stat);
            return;
        };
        let mut events = thread.events.lock();
        events.stats.transactions.aggregate(&self.stat);
        let end_event_id = events.next_event_id;
        let Some(event) = events.transaction.as_mut().filter(|_| self.has_event) else {
            return;
        };
        event.event.timer_end = timer_end;
        event.event.end_event_id = Some(end_event_id);
        event.state = if commit {
            TransactionState::Committed
        } else {
            TransactionState::RolledBack
        };
        if event.xa_state.is_some() {
            event.xa_state = Some(if commit { "COMMITTED" } else { "ROLLBACK ONLY" });
        }
        let event = event.clone();
        if thread.has_history() {
            if Consumer::EventsTransactionsHistoryLong.is_on() {
                insert(&mut TRANSACTIONS_LONG.lock(), event.clone(), &TRANSACTIONS_HISTORY[1]);
            }
            if Consumer::EventsTransactionsHistory.is_on() {
                insert(&mut events.transactions_history, event, &TRANSACTIONS_HISTORY[0]);
            }
        }
    }
}

// Waits

/// `PSI_table_locker_state` and its like
#[derive(Debug)]
pub struct WaitLocker {
    class: &'static InstrClass,
    thread: Option<Arc<PfsThread>>,
    has_event: bool,
    timer_start: Option<u64>,
}

/// `start_…_wait`. What the wait is for is asked only where the event is kept.
#[inline]
#[track_caller]
pub fn start_wait(
    class: Option<&'static InstrClass>,
    operation: &'static str,
    object: impl FnOnce() -> WaitObject,
) -> Option<WaitLocker> {
    let class = class?;
    let thread = measured(class)?;
    let timer_start = class.is_timed().then(timer);
    let has_event = match &thread {
        Some(thread) if Consumer::EventsWaitsCurrent.is_on() => {
            let source = Location::caller();
            push_wait(thread, class, operation, object(), timer_start, source)?;
            true
        }
        _ => false,
    };
    Some(WaitLocker {
        class,
        thread,
        has_event,
        timer_start,
    })
}

/// Waits that are not kept as events: `None` if nobody measures them, otherwise their time, if there is one.
pub(crate) fn count_wait(class: Option<&'static InstrClass>, count: u64, start: u64) -> Option<Option<u64>> {
    let class = class?;
    let thread = measured(class)?;
    let time = class.is_timed().then(|| timer().saturating_sub(start));
    match thread {
        None => crate::GLOBAL_STATS.lock().waits.of(class.index).add(count, time),
        Some(thread) => thread.events.lock().stats.waits.of(class.index).add(count, time),
    }
    Some(time)
}

fn push_wait(
    thread: &PfsThread,
    class: &'static InstrClass,
    operation: &'static str,
    object: WaitObject,
    timer_start: Option<u64>,
    source: &'static Location<'static>,
) -> Option<()> {
    let mut events = thread.events.lock();
    if events.waits.len() >= WAIT_STACK_SIZE {
        LOCKER_LOST.fetch_add(1, Relaxed);
        return None;
    }
    let nesting = events.innermost();
    let event = Event {
        thread_internal_id: thread.thread_internal_id,
        event_id: events.event_id(),
        end_event_id: None,
        class,
        timer_start,
        timer_end: None,
        nesting,
        source,
    };
    events.waits.push(WaitEvent {
        event,
        object,
        operation,
        number_of_bytes: None,
    });
    Some(())
}

impl WaitLocker {
    /// `end_…_wait`: how long it took. `count` is how many waits it stands for, `number` the bytes or rows.
    #[inline]
    pub fn end(self, count: u64, number: Option<u64>) -> Option<u64> {
        self.finish(Some(count), number)
    }

    /// The same for what has sums of its own: those of the thread stay.
    pub(crate) fn end_uncounted(self, number: Option<u64>) -> Option<u64> {
        self.finish(None, number)
    }

    fn finish(self, count: Option<u64>, number: Option<u64>) -> Option<u64> {
        let timer_end = self.timer_start.map(|_| timer());
        let time = self.timer_start.zip(timer_end).map(|(start, end)| end - start);
        let Some(thread) = &self.thread else {
            if let Some(count) = count {
                crate::GLOBAL_STATS.lock().waits.of(self.class.index).add(count, time);
            }
            return time;
        };
        let mut events = thread.events.lock();
        if let Some(count) = count {
            events.stats.waits.of(self.class.index).add(count, time);
        }
        if self.has_event
            && let Some(mut wait) = events.waits.pop()
        {
            wait.event.timer_end = timer_end;
            wait.event.end_event_id = Some(events.next_event_id);
            wait.number_of_bytes = number;
            if thread.has_history() {
                if Consumer::EventsWaitsHistoryLong.is_on() {
                    insert(&mut WAITS_LONG.lock(), wait.clone(), &WAITS_HISTORY[1]);
                }
                if Consumer::EventsWaitsHistory.is_on() {
                    insert(&mut events.waits_history, wait.clone(), &WAITS_HISTORY[0]);
                }
            }
            if events.waits.is_empty() {
                events.last_wait = Some(wait);
            }
        }
        time
    }
}

// Errors

static ERROR: Key = Key::new("error");

/// `performance_schema_error_size`; 0: none is counted.
pub static ERROR_SIZE: AtomicUsize = AtomicUsize::new(usize::MAX);

/// `log_error`: an error or warning was raised, or handled.
pub fn log_error(code: u32, is_handled: bool) {
    if ERROR_SIZE.load(Relaxed) == 0 {
        return;
    }
    let Some(class) = ERROR.class() else { return };
    let Some(thread) = measured(class) else { return };
    let now = now_micros();
    let sum = ErrorStat {
        raised: u64::from(!is_handled),
        handled: u64::from(is_handled),
        first_seen: now,
        last_seen: now,
    };
    match thread {
        None => crate::GLOBAL_STATS
            .lock()
            .errors
            .entry(code)
            .or_default()
            .aggregate(&sum),
        Some(thread) => thread
            .events
            .lock()
            .stats
            .errors
            .entry(code)
            .or_default()
            .aggregate(&sum),
    }
}
