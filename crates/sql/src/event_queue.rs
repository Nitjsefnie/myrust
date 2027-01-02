// Copyright (c) 2004, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4: sql/event_queue.cc, sql/event_data_objects.cc (Event_queue_element).

//! The events that will run, and when each is next.

use crate::events::{drop_ended_event, interval_type, lock_event, query_start_in_secs};
use crate::mdl::MdlContext;
use dd::{DictionaryClient, EnumEventStatus, EnumOnCompletion, Event};
use error_log::{INFORMATION_LEVEL, log_err};
use errors::{ER_EVENT_LAST_EXECUTION, ER_EVENT_PURGING_QUEUE};
use mysys::MysqlTime;
use mysys::my_time::{Interval, IntervalType, calc_time_diff, date_add_interval};
use mysys::tztime::{TimeZone, my_tz_find};
use parking_lot::{Condvar, Mutex};
use session::stages;
use session::{KilledState, Thd};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use strings::my_charset_utf8mb3_general_ci as system_charset_info;

/// `Event_queue_element`
#[derive(Clone)]
pub struct EventQueueElement {
    pub schema_name: String,
    pub event_name: String,
    time_zone: Option<Arc<TimeZone>>,
    on_completion: EnumOnCompletion,
    status: EnumEventStatus,
    last_executed: Option<i64>,
    /// `None`: it does not run any more.
    execute_at: Option<i64>,
    starts: Option<i64>,
    ends: Option<i64>,
    /// `m_expression`, `m_interval`; `None`: the event runs once.
    interval: Option<(i64, IntervalType)>,
    /// It is to be dropped, since it has ended.
    pub dropped: bool,
}

impl EventQueueElement {
    /// `fill_event_info`
    pub fn new(event: &Event) -> EventQueueElement {
        let interval = event.interval_value.zip(event.interval_field);
        EventQueueElement {
            schema_name: event.schema_ref.clone(),
            event_name: event.name.clone(),
            time_zone: my_tz_find(event.time_zone.as_bytes()),
            on_completion: event.on_completion,
            status: event.event_status,
            last_executed: event.last_executed,
            execute_at: event.execute_at,
            starts: event.starts,
            ends: event.ends,
            interval: interval.map(|(value, field)| (value.into(), interval_type(field))),
            dropped: false,
        }
    }

    fn is(&self, db: &str, name: &str) -> bool {
        let same = |a: &str, b: &str| system_charset_info.strnncoll(a.as_bytes(), b.as_bytes(), false) == 0;
        same(&self.schema_name, db) && same(&self.event_name, name)
    }

    fn end(&mut self) {
        self.dropped = self.on_completion == EnumOnCompletion::Drop;
        self.status = EnumEventStatus::Disabled;
    }

    /// `compute_next_execution_time`
    pub fn compute_next_execution_time(&mut self, thd: &Thd) {
        if self.status != EnumEventStatus::Enabled {
            return;
        }
        let Some((value, interval)) = self.interval else {
            if self.last_executed.is_some() {
                self.end();
            }
            return;
        };
        let now = query_start_in_secs(thd);
        if self.ends.is_some_and(|ends| ends < now) {
            self.execute_at = None;
            return self.end();
        }
        if let Some(starts) = self.starts
            && now <= starts
            && !(now == starts && self.last_executed == Some(starts))
        {
            self.execute_at = Some(starts);
            return;
        }
        if self.starts.is_none() && self.last_executed.is_none() {
            self.execute_at = Some(now);
            return;
        }
        let next = self
            .time_zone
            .as_ref()
            .and_then(|tz| get_next_time(tz, self.starts.unwrap_or(0), now, value, interval));
        match next {
            None => self.status = EnumEventStatus::Disabled,
            Some(next) if self.ends.is_some_and(|ends| ends < next) => {
                self.execute_at = None;
                self.end();
            }
            next => self.execute_at = next,
        }
    }
}

/// `add_interval`: 0 if there is no such time.
fn add_interval(time: &mut MysqlTime, tz: &TimeZone, scale: IntervalType, interval: &Interval) -> i64 {
    let mut warnings = 0;
    match date_add_interval(time, scale, interval, &mut warnings) {
        true => 0,
        false => tz.TIME_to_gmt_sec(time).0,
    }
}

/// `get_next_time`: the first time after `now` that is a multiple of the interval from `start` on. Months have no fixed length, and a day
/// keeps its hour when the clocks change, so that the sum is made in the time of the zone.
fn get_next_time(tz: &TimeZone, start: i64, now: i64, value: i64, interval: IntervalType) -> Option<i64> {
    use IntervalType::*;
    let (months, seconds) = match interval {
        Year => (value * 12, 0),
        Quarter | YearMonth | Month => (value, 0),
        Week | Day => (0, value * 24 * 3600),
        DayHour | Hour => (0, value * 3600),
        DayMinute | HourMinute | Minute => (0, value * 60),
        DaySecond | HourSecond | MinuteSecond | Second => (0, value),
        _ => return None,
    };
    let mut local_start = tz.gmt_sec_to_TIME(start);
    let local_now = tz.gmt_sec_to_TIME(now);
    let mut step = |scale, count: i64| {
        let mut interval = Interval::default();
        match scale {
            Month => interval.month = count as u64,
            _ => interval.second = count as u64,
        }
        let next = add_interval(&mut local_start, tz, scale, &interval);
        (next != 0).then_some(next)
    };
    if seconds == 0 {
        let years = i64::from(local_now.year) - i64::from(tz.gmt_sec_to_TIME(start).year);
        let diff = years * 12 + i64::from(local_now.month) - i64::from(tz.gmt_sec_to_TIME(start).month);
        let next = step(Month, diff - diff % months)?;
        return if next <= now { step(Month, months) } else { Some(next) };
    }
    let (negative, diff, _) = calc_time_diff(&local_now, &tz.gmt_sec_to_TIME(start), 1);
    let mut next = match negative {
        // The clocks were set back.
        true => 0,
        false => step(Second, diff - diff % seconds + seconds)?,
    };
    while next <= now {
        next = step(Second, seconds)?;
    }
    Some(next)
}

/// `Event_queue`
#[derive(Default)]
pub struct EventQueue {
    queue: Mutex<Vec<EventQueueElement>>,
    /// `COND_queue_state`
    changed: Condvar,
}

pub static EVENT_QUEUE: LazyLock<Arc<EventQueue>> = LazyLock::new(Arc::default);

impl EventQueue {
    /// `false`: it will not run.
    pub fn create_event(&self, thd: &Thd, mut element: EventQueueElement) -> bool {
        element.compute_next_execution_time(thd);
        if element.status != EnumEventStatus::Enabled {
            return false;
        }
        self.queue.lock().push(element);
        self.changed.notify_all();
        true
    }

    pub fn update_event(&self, thd: &Thd, db: &str, name: &str, element: EventQueueElement) {
        self.drop_event(db, name);
        self.create_event(thd, element);
    }

    pub fn drop_event(&self, db: &str, name: &str) {
        self.queue.lock().retain(|e| !e.is(db, name));
    }

    pub fn drop_schema_events(&self, db: &str) {
        self.queue.lock().retain(|e| e.schema_name != db);
    }

    /// `recalculate_activation_times`, when the scheduler starts: what has ended meanwhile is dropped.
    pub fn recalculate_activation_times(&self, thd: &mut Thd) {
        let mut ended = Vec::new();
        self.queue.lock().retain_mut(|e| {
            e.compute_next_execution_time(thd);
            if e.dropped {
                ended.push((e.schema_name.clone(), e.event_name.clone()));
            }
            e.status == EnumEventStatus::Enabled
        });
        for (db, name) in ended {
            let _ = drop_ended_event(thd, &db, &name, false);
        }
        MdlContext::release_transactional_locks(thd);
    }

    /// `empty_queue`
    pub fn empty_queue(&self) {
        let mut queue = self.queue.lock();
        log_err!(INFORMATION_LEVEL, ER_EVENT_PURGING_QUEUE, queue.len() as u32);
        queue.clear();
    }

    /// `get_top_for_execution_if_time`: waits until an event is to run. `None`: the scheduler is to stop.
    pub fn get_top_for_execution_if_time(&self, thd: &mut Thd) -> Option<EventQueueElement> {
        let mut queue = self.queue.lock();
        let element = loop {
            if thd.shared.killed() != KilledState::NotKilled {
                return None;
            }
            thd.set_time();
            let now = query_start_in_secs(thd);
            let next = (0..queue.len()).min_by_key(|&i| queue[i].execute_at.unwrap_or(0));
            let wait = next.map(|i| queue[i].execute_at.unwrap_or(0) - now);
            if let Some(i) = next.filter(|_| wait.is_some_and(|wait| wait <= 0)) {
                let top = &mut queue[i];
                top.last_executed = Some(now);
                top.compute_next_execution_time(thd);
                let element = top.clone();
                if element.status == EnumEventStatus::Disabled {
                    let what = if element.dropped { "Dropping." } else { "" };
                    let (db, name) = (element.schema_name.as_str(), element.event_name.as_str());
                    log_err!(INFORMATION_LEVEL, ER_EVENT_LAST_EXECUTION, db, name, what);
                    queue.remove(i);
                }
                break element;
            }
            thd.enter_stage(match wait {
                None => stages::stage_waiting_on_empty_queue,
                Some(_) => stages::stage_waiting_for_next_activation,
            });
            let own = EVENT_QUEUE.clone();
            thd.shared.enter_cond(move || {
                let _queue = own.queue.lock();
                own.changed.notify_all();
            });
            if thd.shared.killed() == KilledState::NotKilled {
                match wait {
                    None => self.changed.wait(&mut queue),
                    Some(wait) => {
                        let wait = Duration::from_secs(wait as u64);
                        self.changed.wait_for(&mut queue, wait);
                    }
                }
            }
            thd.shared.exit_cond();
            thd.leave_stage();
        };
        drop(queue);
        update_timing_fields(thd, &element);
        MdlContext::release_transactional_locks(thd);
        Some(element)
    }
}

/// `update_timing_fields_for_event`
fn update_timing_fields(thd: &mut Thd, element: &EventQueueElement) {
    let (db, name) = (&element.schema_name, &element.event_name);
    if lock_event(thd, db, name).is_err() {
        return;
    }
    if let Ok(Some(event)) = DictionaryClient::acquire_event(thd, db, name) {
        let mut event = (*event).clone();
        (event.event_status, event.last_executed) = (element.status, element.last_executed);
        DictionaryClient::update(thd, Arc::new(event));
        let _ = DictionaryClient::commit_modified_objects(thd);
    }
}
