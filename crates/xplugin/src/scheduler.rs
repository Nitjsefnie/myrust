// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/ngs/scheduler.cc, plugin/x/src/server/session_scheduler.cc,
// plugin/x/src/server/scheduler_monitor.h.

//! The threads that serve clients: some always wait for the next client, and one that was needed for a while stays for
//! `mysqlx_idle_worker_thread_timeout`.

use crate::log_plugin;
use crate::status_variables::GLOBALS;
use error_log::{ERROR_LEVEL, WARNING_LEVEL};
use errors::*;
use parking_lot::{Condvar, Mutex};
use session::GLOBAL;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
use std::thread;
use std::time::{Duration, Instant};

type Task = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Queue {
    is_running: bool,
    tasks: VecDeque<Task>,
    workers: i64,
    /// Those that run or wait to
    tasks_count: i64,
}

/// `Scheduler_dynamic`
#[derive(Default)]
pub struct Scheduler {
    queue: Mutex<Queue>,
    worker_pending: Condvar,
    min_workers: AtomicI64,
}

impl Scheduler {
    /// `launch`
    pub fn launch(self: &Arc<Scheduler>) {
        self.queue.lock().is_running = true;
        self.set_num_workers(GLOBAL.mysqlx_min_worker_threads.get().into());
    }

    /// `set_num_workers`
    pub fn set_num_workers(self: &Arc<Scheduler>, wanted: i64) {
        self.min_workers.store(wanted, Relaxed);
        let mut queue = self.queue.lock();
        while queue.is_running && queue.workers < wanted {
            if self.create_thread(&mut queue).is_err() {
                let (wanted, there) = (wanted.to_string(), queue.workers.to_string());
                log_plugin!(
                    WARNING_LEVEL,
                    ER_XPLUGIN_FAILED_TO_SET_MIN_NUMBER_OF_WORKERS,
                    &wanted,
                    &there
                );
                self.min_workers.store(queue.workers, Relaxed);
                return;
            }
        }
    }

    /// `set_idle_worker_timeout`: those that wait look at the variable again.
    pub fn on_idle_timeout_changed(&self) {
        self.worker_pending.notify_all();
    }

    /// `m_workers_count`
    pub fn workers(&self) -> i64 {
        self.queue.lock().workers
    }

    /// `post`. `false`: nobody can do it.
    pub fn post(self: &Arc<Scheduler>, task: Task) -> bool {
        let mut queue = self.queue.lock();
        if !queue.is_running {
            return false;
        }
        if queue.tasks_count + 1 >= queue.workers
            && let Err(error) = self.create_thread(&mut queue)
        {
            log_plugin!(ERROR_LEVEL, ER_XPLUGIN_EXCEPTION_IN_TASK_SCHEDULER, &error.to_string());
            return false;
        }
        queue.tasks_count += 1;
        GLOBALS.active_worker_thread_count.add(1);
        queue.tasks.push_back(task);
        self.worker_pending.notify_one();
        true
    }

    /// `stop`: what nobody has begun is not done. Who still serves a client ends after it.
    pub fn stop(&self) {
        let mut queue = self.queue.lock();
        queue.is_running = false;
        queue.tasks.clear();
        self.worker_pending.notify_all();
    }

    fn create_thread(self: &Arc<Scheduler>, queue: &mut Queue) -> std::io::Result<()> {
        let own = self.clone();
        let builder = thread::Builder::new()
            .name("xpl_worker".into())
            .stack_size(session::thread_stack_size());
        builder.spawn(move || psi::run_thread("thread/mysqlx/worker", || own.worker()))?;
        queue.workers += 1;
        Ok(())
    }

    fn worker(&self) {
        if let Some(thread) = psi::current_thread() {
            thread.set_account(None, None);
        }
        let mut waiting_since = Instant::now();
        let mut queue = self.queue.lock();
        while queue.is_running {
            if let Some(task) = queue.tasks.pop_front() {
                drop(queue);
                task();
                queue = self.queue.lock();
                queue.tasks_count -= 1;
                GLOBALS.active_worker_thread_count.add(-1);
                waiting_since = Instant::now();
                continue;
            }
            // `wait_if_idle_then_delete_worker`
            let timeout = Duration::from_secs(GLOBAL.mysqlx_idle_worker_thread_timeout.get().into());
            let left = timeout.saturating_sub(waiting_since.elapsed());
            let is_over = left.is_zero() || self.worker_pending.wait_for(&mut queue, left).timed_out();
            if !is_over || !queue.tasks.is_empty() {
                continue;
            }
            if queue.workers > self.min_workers.load(Relaxed) {
                break;
            }
            waiting_since = Instant::now();
            if timeout.is_zero() && queue.is_running {
                self.worker_pending.wait(&mut queue);
            }
        }
        queue.workers -= 1;
    }
}
