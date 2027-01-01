// Copyright (c) 2004, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4: sql/event_scheduler.cc, sql/event_data_objects.cc (Event_job_data).

//! The thread that waits for the next event, and the threads that run them.

use crate::Sql;
use crate::event_queue::{EVENT_QUEUE, EventQueueElement};
use crate::events::{drop_named_event, event_program, load_named_event};
use crate::mdl::MdlContext;
use crate::sp::protocol_of_nobody;
use crate::sp_rcontext::SpRcontext;
use auth::{CheckDb, change_security_context, check_access};
use error_log::{ERROR_LEVEL, INFORMATION_LEVEL, WARNING_LEVEL, log_err};
use errors::*;
use parking_lot::{Condvar, Mutex};
use protocol::Dispatcher;
use session::auth_acls::EVENT_ACL;
use session::security_ctx::AuthId;
use session::thd_manager::THD_MANAGER;
use session::{EnumServerCommand, GLOBAL, KilledState, Reported, Severity, Thd, ThdShared, ThreadType};
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::thread;

/// `Event_scheduler::enum_state`, with the session of the thread while there is one.
#[derive(Default)]
enum State {
    #[default]
    Initialized,
    Running(Arc<ThdShared>),
    Stopping,
}

/// `Event_scheduler`
pub struct EventScheduler {
    state: Mutex<State>,
    /// `COND_state`
    changed: Condvar,
}

pub static SCHEDULER: EventScheduler = EventScheduler {
    state: Mutex::new(State::Initialized),
    changed: Condvar::new(),
};

/// `pre_init_event_thread`, and the thread with its session from the start to the end.
fn spawn(
    name: &str,
    type_: ThreadType,
    command: EnumServerCommand,
    run: impl FnOnce(&mut Thd) + Send + 'static,
) -> io::Result<Arc<ThdShared>> {
    let id = THD_MANAGER.get_new_thread_id();
    let shared = Arc::new(ThdShared::new_system(id));
    shared.set_command(command);
    let own = shared.clone();
    let body = move || {
        THD_MANAGER.add_thd(own.clone());
        let result = catch_unwind(AssertUnwindSafe(|| {
            let mut thd = Thd::from_shared(own.clone());
            thd.system_thread = type_;
            thd.security_ctx.user = b"event_scheduler".to_vec();
            thd.security_ctx.host = b"localhost".to_vec();
            if let Some(thread) = psi::current_thread() {
                thread.set_account(Some(b"event_scheduler"), Some(b"localhost"));
            }
            thd.publish_security_ctx();
            thd.set_time();
            run(&mut thd);
            Sql.cleanup(&mut thd);
        }));
        drop(result);
        THD_MANAGER.release_thread_id(id);
        THD_MANAGER.remove_thd(&own);
    };
    let class = match type_ {
        ThreadType::EventScheduler => "thread/sql/event_scheduler",
        _ => "thread/sql/event_worker",
    };
    let body = move || psi::run_session(class, id, body);
    let builder = thread::Builder::new().name(name.into());
    builder.stack_size(session::thread_stack_size()).spawn(body)?;
    Ok(shared)
}

impl EventScheduler {
    /// `start`
    pub fn start(&self) -> io::Result<()> {
        let mut state = self.state.lock();
        if !matches!(*state, State::Initialized) {
            return Ok(());
        }
        let (type_, command) = (ThreadType::EventScheduler, EnumServerCommand::Daemon);
        match spawn("evt_sched", type_, command, |thd| SCHEDULER.run(thd)) {
            Ok(thd) => *state = State::Running(thd),
            Err(error) => {
                let code = error.raw_os_error().unwrap_or(0);
                log_err!(ERROR_LEVEL, ER_CANT_CREATE_SCHEDULER_THREAD, code);
                return Err(error);
            }
        }
        Ok(())
    }

    fn run(&self, thd: &mut Thd) {
        log_err!(INFORMATION_LEVEL, ER_SCHEDULER_STARTED, thd.shared.thread_id);
        EVENT_QUEUE.recalculate_activation_times(thd);
        while let Some(event) = EVENT_QUEUE.get_top_for_execution_if_time(thd) {
            // `execute_top`
            let (type_, command) = (ThreadType::EventWorker, EnumServerCommand::Connect);
            if let Err(error) = spawn("evt_wkr", type_, command, move |thd| run_event(thd, &event)) {
                let code = error.raw_os_error().unwrap_or(0);
                log_err!(ERROR_LEVEL, ER_SCHEDULER_STOPPING_FAILED_TO_CREATE_WORKER, code);
                GLOBAL.event_scheduler.set(crate::events::EVENTS_OFF);
                break;
            }
        }
        *self.state.lock() = State::Initialized;
        self.changed.notify_all();
    }

    /// `stop`: waits until the thread has ended.
    pub fn stop(&self) {
        let mut state = self.state.lock();
        if let State::Running(thd) = &*state {
            let thd = thd.clone();
            log_err!(INFORMATION_LEVEL, ER_SCHEDULER_KILLING, thd.thread_id);
            *state = State::Stopping;
            drop(state);
            thd.awake(KilledState::KillConnection);
            state = self.state.lock();
        }
        while !matches!(*state, State::Initialized) {
            self.changed.wait(&mut state);
        }
        log_err!(INFORMATION_LEVEL, ER_SCHEDULER_STOPPED);
    }
}

/// `Event_worker_thread::run`
fn run_event(thd: &mut Thd, element: &EventQueueElement) {
    let (db, name) = (&element.schema_name, &element.event_name);
    let Ok(event) = load_named_event(thd, db, name) else {
        return MdlContext::release_transactional_locks(thd);
    };
    MdlContext::release_transactional_locks(thd);
    let definer = format!("{}@{}", event.definer_user, event.definer_host);
    let mut done = execute(thd, &event, &definer);
    if element.dropped && !thd.is_fatal_error {
        log_err!(INFORMATION_LEVEL, ER_EVENT_DROPPING, db.as_str(), name.as_str());
        done = drop_named_event(thd, db, name, true);
        MdlContext::release_transactional_locks(thd);
    }
    print_warnings(thd, &format!("Event Scheduler: [{definer}][{db}.{name}] "));
    if done.is_err() {
        let args = (definer.as_str(), db.as_str(), name.as_str());
        log_err!(INFORMATION_LEVEL, ER_EVENT_EXECUTION_FAILED, args.0, args.1, args.2);
    }
}

/// `Event_job_data::execute`
fn execute(thd: &mut Thd, event: &dd::Event, definer: &str) -> Result<(), Reported> {
    let (db, name) = (event.schema_ref.as_str(), event.name.as_str());
    thd.reset_for_next_command();
    thd.set_db(Some(db.as_bytes().into()));
    let id = AuthId::new(event.definer_user.as_str(), event.definer_host.as_str());
    let scheduler = change_security_context(thd, &id, Some(db.as_bytes())).inspect_err(|_| {
        log_err!(
            ERROR_LEVEL,
            ER_EVENT_EXECUTION_FAILED_CANT_AUTHENTICATE_USER,
            definer,
            db,
            name
        );
    })?;
    thd.publish_security_ctx();
    let allowed = check_access(thd, EVENT_ACL, CheckDb::Name(db.as_bytes()), false).inspect_err(|_| {
        log_err!(
            ERROR_LEVEL,
            ER_EVENT_EXECUTION_FAILED_USER_LOST_EVEN_PRIVILEGE,
            definer,
            db,
            name
        );
    });
    let done = allowed.and_then(|_| {
        thd.variables.sql_mode = event.sql_mode;
        thd.variables.time_zone = Some(event.time_zone.as_bytes().into());
        let sp = event_program(thd, event).inspect_err(|_| {
            log_err!(ERROR_LEVEL, ER_EVENT_ERROR_DURING_COMPILATION, "", db, name);
        })?;
        let rctx = SpRcontext::new(thd, &sp, None);
        let mut protocol = protocol_of_nobody(thd);
        sp.execute_procedure(thd, &mut protocol, rctx, &[])
    });
    if let Some(scheduler) = scheduler {
        thd.security_ctx = scheduler;
    }
    done
}

/// `print_warnings`
fn print_warnings(thd: &mut Thd, prefix: &str) {
    for condition in &thd.da().conditions {
        let level = match condition.severity {
            Severity::Error => ERROR_LEVEL,
            Severity::Warning => WARNING_LEVEL,
            Severity::Note => INFORMATION_LEVEL,
        };
        let text = format!("{prefix}{}", String::from_utf8_lossy(&condition.message_text));
        log_err!(level, ER_EVENT_MESSAGE_STACK, text.len() as u32, text.as_str());
    }
}
