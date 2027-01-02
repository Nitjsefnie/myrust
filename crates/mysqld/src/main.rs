// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/main.cc.

use error_log::{ERROR_LEVEL, Logged, SYSTEM_LEVEL, log_err};
use errors::{
    ER_DD_INIT_FAILED, ER_DD_SE_INIT_FAILED, ER_IB_MSG_INNODB_END_INITIALIZE, ER_IB_MSG_INNODB_START_INITIALIZE,
    ER_LOG_PRINTF_MSG,
};
use ha_innodb::InnobaseHton;

use mysqld::sql_initialize::SystemScript;
use mysqld::{Server, ServerHooks, mysqld_main};
use session::GLOBAL;
use sql::handler::ha_initialize_handlerton;
use std::os::unix::ffi::OsStringExt;
use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, OnceLock};

/// The engines, then the dictionary.
#[derive(Default)]
struct Hooks {
    innodb: OnceLock<Arc<InnobaseHton>>,
}

fn innodb_failed(e: innodb::db0err::dberr_t) -> Logged {
    log_err!(ERROR_LEVEL, ER_LOG_PRINTF_MSG, &format!("InnoDB: {e}"));
    Logged
}

impl Hooks {
    fn shutdown_innodb(&self) {
        if let Some(hton) = self.innodb.get()
            && let Err(e) = hton.shutdown()
        {
            innodb_failed(e);
        }
    }
}

impl ServerHooks for Hooks {
    fn init_server_components(&self, initialize: bool) -> Result<(), Logged> {
        sql::init();
        ha_initialize_handlerton(Arc::new(heap::HeapHton));
        ha_initialize_handlerton(Arc::new(temptable::TemptableHton));
        ha_initialize_handlerton(Arc::new(csv::TinaHton));
        myisam::init();
        ha_initialize_handlerton(Arc::new(myisam::MyisamHton));
        ha_initialize_handlerton(Arc::new(blackhole::BlackholeHton));
        ha_initialize_handlerton(Arc::new(perfschema::PERFORMANCE_SCHEMA));
        sql::transaction::init();
        let cfg = ha_innodb::innodb_init_params();
        innodb::univ::srv_page_size_set(GLOBAL.innodb_page_size.get() as usize);
        ha_innodb::charsets_init();
        ha_innodb::srv0mon::init();
        ha_innodb::i_s::init();
        replication::init_relay_log_names()?;
        let _ = innodb::undo::dd_change_undo_space.set(sql::sql_tablespace::change_undo_space);
        log_err!(SYSTEM_LEVEL, ER_IB_MSG_INNODB_START_INITIALIZE);
        let hton = InnobaseHton::start(&cfg).map_err(|e| {
            // InnoDB has told the reason of this one.
            if e != innodb::db0err::dberr_t::DB_CANNOT_OPEN_FILE {
                innodb_failed(e);
            }
            log_err!(ERROR_LEVEL, ER_DD_SE_INIT_FAILED);
            log_err!(ERROR_LEVEL, ER_DD_INIT_FAILED);
            Logged
        })?;
        // It cuts the log: not before InnoDB has the data directory for itself.
        sql::rpl_source::recover_log();
        log_err!(SYSTEM_LEVEL, ER_IB_MSG_INNODB_END_INITIALIZE);
        ha_initialize_handlerton(hton.clone());
        let hton = self.innodb.get_or_init(|| hton);
        let (tablespaces, later_tablespaces) = ha_innodb::predefined_tablespaces(&cfg);
        let ddse = dd::bootstrapper::Ddse {
            engine: hton.clone(),
            tablespaces,
            later_tablespaces,
            execute_query: &sql::execute_query,
        };
        sql::handler::initialize_default_engines()?;
        // The server works in its data directory.
        dd::bootstrapper::init(Path::new("."), initialize, &ddse)?;
        let find = |id| dd::cache::dictionary().table_by_se_private_id("InnoDB", id);
        hton.dict_recover(&cfg, find).map_err(innodb_failed)?;
        sql::system_tables::init(initialize);
        perfschema::register(
            "tls_channel_status",
            perfschema::StateTable::readonly(tls_channel_status),
        );
        sql::rpl_source::init_gtid_state(initialize)
    }

    fn init_system_views(&self) -> Result<(), Logged> {
        sql::system_tables::init_non_dd_based_views();
        Ok(())
    }

    fn clean_up(&self) {
        binlog::binlog::close_at_end();
        let _ = handler::Handlerton::panic(&myisam::MyisamHton);
        if mysqld::options::opt_initialize() {
            self.shutdown_innodb();
        }
    }

    fn plugin_deinitialize(&self, plugin: &'static str) {
        if plugin == "InnoDB" {
            self.shutdown_innodb();
        }
    }

    fn init_grant_tables(&self, no_acl: bool) -> Result<(), Logged> {
        sql::auth::acl_init(no_acl)?;
        sql::tztime::init()?;
        if !mysqld::options::opt_initialize() {
            sql::init_components(&mysqld::options::collected("plugin_load"), no_acl);
        }
        components::SERVER_STARTED.store(true, Relaxed);
        // What went wrong is in the log; the server starts without events then.
        let _ = sql::events::init(no_acl);
        if !mysqld::options::opt_initialize() {
            replication::init_replica();
        }
        Ok(())
    }

    fn end_background_sessions(&self) {
        sql::events::deinit();
        replication::end_slave();
    }

    fn script(&self, script: SystemScript) -> &'static [u8] {
        match script {
            SystemScript::SystemTables => sql::scripts::SYSTEM_TABLES,
            SystemScript::SystemData => sql::scripts::SYSTEM_DATA,
            SystemScript::FillHelpTables => sql::scripts::FILL_HELP_TABLES,
            SystemScript::SystemUsers => sql::scripts::SYSTEM_USERS,
            SystemScript::SysSchema => sql::scripts::SYS_SCHEMA,
        }
    }
}

/// `table_tls_channel_status`
fn tls_channel_status(_: &mut session::Thd) -> Result<Vec<perfschema::Row>, session::Reported> {
    let rows = tls::channel_status().into_iter();
    Ok(rows.map(|row| row.map(perfschema::text).to_vec()).collect())
}

fn main() {
    let _ = sql::sql_reload::RELOAD_TLS.set(tls::reload);
    components::init();
    let _ = components::SET_OPTION.set(mysqld::my_getopt::set_option);
    let _ = sql::sql_reload::KILL_MYSQL.set(mysqld::connection::kill_mysql);
    let args: Vec<Vec<u8>> = std::env::args_os().map(OsStringExt::into_vec).collect();
    let server = Server {
        dispatcher: Box::new(sql::Sql),
        hooks: Box::new(Hooks::default()),
    };
    std::process::exit(mysqld_main(&args, server));
}
