// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/main.cc.

use error_log::Logged;
use mysqld::auth::{Account, AclLookup};
use mysqld::{Server, ServerHooks, mysqld_main};
use sql::handler::ha_initialize_handlerton;
use std::os::unix::ffi::OsStringExt;
use std::path::Path;
use std::sync::Arc;

/// The engines, then the dictionary.
struct Hooks;
impl ServerHooks for Hooks {
    fn init_server_components(&self, initialize: bool) -> Result<(), Logged> {
        sql::init();
        ha_initialize_handlerton(Arc::new(heap::HeapHton));
        ha_initialize_handlerton(Arc::new(temptable::TemptableHton));
        ha_initialize_handlerton(Arc::new(csv::TinaHton));
        ha_initialize_handlerton(Arc::new(blackhole::BlackholeHton));
        sql::handler::initialize_default_engines()?;
        // The server works in its data directory.
        dd::bootstrapper::init(Path::new("."), initialize)?;
        sql::system_tables::init(initialize);
        Ok(())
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
        hooks: Box::new(Hooks),
    };
    std::process::exit(mysqld_main(&args, server));
}
