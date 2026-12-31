// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/main.cc.

use error_log::{ERROR_LEVEL, Logged, SYSTEM_LEVEL, log_err};
use errors::{ER_IB_MSG_INNODB_END_INITIALIZE, ER_IB_MSG_INNODB_START_INITIALIZE, ER_LOG_PRINTF_MSG};
use ha_innodb::InnobaseHton;
use mysqld::auth::{Account, AclLookup};
use mysqld::{Server, ServerHooks, mysqld_main};
use session::GLOBAL;
use sql::handler::ha_initialize_handlerton;
use std::os::unix::ffi::OsStringExt;
use std::path::Path;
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
        ha_initialize_handlerton(Arc::new(blackhole::BlackholeHton));
        sql::transaction::init();
        let cfg = ha_innodb::innodb_init_params();
        innodb::univ::srv_page_size_set(GLOBAL.innodb_page_size.get() as usize);
        ha_innodb::charsets_init();
        log_err!(SYSTEM_LEVEL, ER_IB_MSG_INNODB_START_INITIALIZE);
        let hton = InnobaseHton::start(&cfg).map_err(innodb_failed)?;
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
        Ok(())
    }

    fn clean_up(&self) {
        if mysqld::options::opt_initialize() {
            self.shutdown_innodb();
        }
    }

    fn plugin_deinitialize(&self, plugin: &'static str) {
        if plugin == "InnoDB" {
            self.shutdown_innodb();
        }
    }
}

/// Until the tables in `mysql` are there: the one account of `--initialize-insecure`.
struct RootOnly;
impl AclLookup for RootOnly {
    fn find_acl_user(&self, user: &[u8], host: &[u8], _ip: &[u8]) -> Option<Account> {
        (user == b"root" && host == b"localhost").then(|| Account {
            user: b"root".to_vec(),
            host: b"localhost".to_vec(),
            plugin: "caching_sha2_password".into(),
            auth_string: Vec::new(),
            access: u64::MAX,
            dynamic: Vec::new(),
        })
    }
}

fn main() {
    let _ = sql::sql_reload::KILL_MYSQL.set(mysqld::connection::kill_mysql);
    let args: Vec<Vec<u8>> = std::env::args_os().map(OsStringExt::into_vec).collect();
    let server = Server {
        dispatcher: Box::new(sql::Sql),
        accounts: Box::new(RootOnly),
        hooks: Box::new(Hooks::default()),
    };
    std::process::exit(mysqld_main(&args, server));
}
