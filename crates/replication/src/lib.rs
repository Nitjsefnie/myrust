// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_replica.cc, sql/rpl_source.cc, sql/rpl_mi.cc, sql/rpl_rli.cc, sql/rpl_msr.cc.

//! Replication: what a source does for its replicas, and what a replica does for itself. It runs statements, and so stands above `sql`, which reaches it through
//! [`sql::rpl_replica::REPLICATION`].
//!
//! A [`rpl_msr::Channel`] is the way from one source. Its first thread ([`rpl_receiver`]) keeps what comes in the relay log (`binlog::relay_log`), its
//! second ([`rpl_applier`]) does it here.

mod log_event_rows;
mod performance_schema;
mod rpl_applier;
mod rpl_async_conn_failover;
mod rpl_binlog_sender;
mod rpl_filter;
mod rpl_mi;
mod rpl_msr;
mod rpl_receiver;
mod rpl_record;
mod rpl_replica;
mod rpl_rli;
mod rpl_source;
mod rpl_wait;
mod sql_binlog;

pub use rpl_msr::init_relay_log_names;
pub use rpl_replica::{end_slave, init_replica};

use error_log::log_err;
use parking_lot::{Condvar, Mutex};
use protocol::Dispatcher;
use rpl_msr::Runner;
use session::sys_str::SysStr;
use session::thd_manager::THD_MANAGER;
use session::{EnumServerCommand, GLOBAL, Thd, ThdShared, ThreadType};
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) fn server_id_of(thd: &Thd) -> u32 {
    thd.server_id
}

pub(crate) fn set_server_id_of(thd: &mut Thd, id: u32) {
    thd.server_id = id;
}

pub(crate) fn text(value: SysStr) -> String {
    session::sys_vars_hooks::text_of(value)
}

/// `slave_sleep`: until the time is over; `true` when the thread is to end.
pub(crate) fn sleep(thd: &Thd, runner: &Runner, time: Duration) -> bool {
    let wait = Arc::new((Mutex::new(()), Condvar::new()));
    let own = wait.clone();
    thd.shared.enter_cond(move || {
        let _guard = own.0.lock();
        own.1.notify_all();
    });
    let until = Instant::now() + time;
    let mut guard = wait.0.lock();
    while !runner.is_killed(&thd.shared) && !wait.1.wait_until(&mut guard, until).timed_out() {}
    drop(guard);
    thd.shared.exit_cond();
    runner.is_killed(&thd.shared)
}

/// `ignored_error_code`, `replica_skip_errors`: a number of the list, or any of a statement when it is `all`; `ddl_exist_errors` is a list of its own.
pub(crate) fn is_skipped_error(number: u32) -> bool {
    use errors::*;
    if number == ER_REPLICA_IGNORED_TABLE {
        return true;
    }
    const DDL_EXIST_ERRORS: [u32; 12] = [
        ER_DB_CREATE_EXISTS,
        ER_TABLE_EXISTS_ERROR,
        ER_BAD_TABLE_ERROR,
        ER_BAD_DB_ERROR,
        ER_DB_DROP_EXISTS,
        ER_DUP_FIELDNAME,
        ER_MULTIPLE_PRI_KEY,
        ER_DUP_KEYNAME,
        ER_CANT_DROP_FIELD_OR_KEY,
        ER_NO_SUCH_TABLE,
        ER_SP_ALREADY_EXISTS,
        ER_SP_DOES_NOT_EXIST,
    ];
    let list = crate::text(GLOBAL.replica_skip_errors.get());
    list.split(',').map(str::trim).any(|item| match item {
        "all" | "ALL" => true,
        "ddl_exist_errors" => DDL_EXIST_ERRORS.contains(&number),
        item => item.parse() == Ok(number),
    })
}

/// `start_slave_thread`, `init_replica_thread`: a thread of a channel with its session, which `run` has from its start to its end.
pub(crate) fn spawn(
    (name, class): (&str, &'static str),
    type_: ThreadType,
    run: impl FnOnce(&mut Thd) + Send + 'static,
) -> io::Result<()> {
    let id = THD_MANAGER.get_new_thread_id();
    let shared = Arc::new(ThdShared::new_system(id));
    shared.set_command(match type_ {
        ThreadType::SlaveIo => EnumServerCommand::Connect,
        _ => EnumServerCommand::Query,
    });
    let body = move || {
        THD_MANAGER.add_thd(shared.clone());
        let result = catch_unwind(AssertUnwindSafe(|| {
            let mut thd = Thd::from_shared(shared.clone());
            thd.system_thread = type_;
            thd.security_ctx.user = b"system user".to_vec();
            thd.security_ctx.skip_grants = true;
            thd.security_ctx.master_access = session::auth_acls::ALL_ACCESS;
            thd.publish_security_ctx();
            thd.variables.pseudo_thread_id = id;
            thd.set_time();
            run(&mut thd);
            sql::Sql.cleanup(&mut thd);
        }));
        if result.is_err() {
            log_err!(
                error_log::ERROR_LEVEL,
                errors::ER_LOG_PRINTF_MSG,
                "A thread of replication has failed."
            );
        }
        THD_MANAGER.release_thread_id(id);
        THD_MANAGER.remove_thd(&shared);
    };
    let body = move || psi::run_session(class, id, body);
    let builder = std::thread::Builder::new().name(name.into());
    builder.stack_size(session::thread_stack_size()).spawn(body)?;
    Ok(())
}
