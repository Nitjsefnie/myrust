// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_timer.cc and the timer of sql/sql_select.cc (set_statement_timer, is_timer_applicable_to_statement).

//! `max_execution_time` and the hint MAX_EXECUTION_TIME: one thread kills the statements whose time is over.

use errors::ER_NON_RO_SELECT_DISABLE_TIMER;
use parking_lot::{Condvar, Mutex};
use session::{KilledState, Severity, Slot, Sqlcom, Thd, ThdShared, ThreadType};
use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, Instant};

/// When the time of a statement is over; the number tells those of one moment apart.
type Key = (Instant, u64);

#[derive(Default)]
struct Timers {
    due: BTreeMap<Key, Weak<ThdShared>>,
    last_number: u64,
}

static TIMERS: Mutex<Timers> = Mutex::new(Timers {
    due: BTreeMap::new(),
    last_number: 0,
});
static EARLIER: Condvar = Condvar::new();

/// Whether there is a thread that looks at the timers
static NOTIFIER: LazyLock<bool> = LazyLock::new(|| {
    let notifier = || psi::run_thread("thread/mysys/thread_timer_notifier", notify);
    let builder = std::thread::Builder::new().name("timer_notifier".into());
    builder.spawn(notifier).is_ok()
});

/// The server starts: everybody can see the thread from then on.
pub fn start() {
    LazyLock::force(&NOTIFIER);
}

/// `timer_notify_thread_func`
fn notify() {
    let mut timers = TIMERS.lock();
    loop {
        match timers.due.first_key_value().map(|(key, _)| key.0) {
            None => EARLIER.wait(&mut timers),
            Some(at) if at > Instant::now() => {
                EARLIER.wait_until(&mut timers, at);
            }
            Some(_) => {
                // The lock is held: a statement that has ended meanwhile waits for it, and the next one is not killed.
                let session = timers.due.pop_first().and_then(|(_, session)| session.upgrade());
                if let Some(session) = session.filter(|s| s.killed() != KilledState::KillConnection) {
                    session.awake(KilledState::KillTimeout);
                }
            }
        }
    }
}

/// `THD::timer`: what was armed for the statement that runs
#[derive(Default)]
struct StatementTimer(Option<Key>);

impl Slot for StatementTimer {}

/// `is_timer_applicable_to_statement`, `set_statement_timer`. `hint`: the milliseconds of MAX_EXECUTION_TIME. Tells whether the timer was armed.
pub(crate) fn set_statement_timer(thd: &mut Thd, sql_command: Sqlcom, hint: Option<u64>) -> bool {
    let time = hint.filter(|t| *t != 0).unwrap_or(thd.variables.max_execution_time);
    if sql_command != Sqlcom::Select
        || time == 0
        || thd.system_thread == ThreadType::SlaveSql
        || thd.sp_runtime_ctx.is_some()
        || thd.slot::<StatementTimer>().0.is_some()
    {
        return false;
    }
    let at = Instant::now().checked_add(Duration::from_millis(time));
    let Some(at) = at.filter(|_| *NOTIFIER) else {
        thd.shared.status.max_execution_time_set_failed.add(1);
        return false;
    };
    let mut timers = TIMERS.lock();
    timers.last_number += 1;
    let key = (at, timers.last_number);
    timers.due.insert(key, Arc::downgrade(&thd.shared));
    if timers.due.first_key_value().is_some_and(|(first, _)| *first == key) {
        EARLIER.notify_one();
    }
    drop(timers);
    *thd.slot() = StatementTimer(Some(key));
    thd.shared.status.max_execution_time_set.add(1);
    true
}

/// Tells whether there was one.
pub(crate) fn reset_statement_timer(thd: &mut Thd) -> bool {
    let Some(key) = thd.slot::<StatementTimer>().0.take() else {
        return false;
    };
    TIMERS.lock().due.remove(&key);
    true
}

/// A function of the statement changes data: it may take as long as it wants.
pub(crate) fn is_not_read_only(thd: &mut Thd) {
    if reset_statement_timer(thd) {
        thd.push_warning(Severity::Note, ER_NON_RO_SELECT_DISABLE_TIMER, &[]);
    }
}
