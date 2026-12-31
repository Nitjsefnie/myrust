// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/main.cc.

use mysqld::auth::{Account, AclLookup};
use mysqld::{Server, ServerHooks, mysqld_main};
use std::os::unix::ffi::OsStringExt;

/// Until InnoDB and the dictionary are there.
struct NoEngines;
impl ServerHooks for NoEngines {}

/// Until `sql` is there: every statement is not supported yet.
struct NoStatements;
impl protocol::Dispatcher for NoStatements {}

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
    let args: Vec<Vec<u8>> = std::env::args_os().map(OsStringExt::into_vec).collect();
    let server = Server {
        dispatcher: Box::new(NoStatements),
        accounts: Box::new(RootOnly),
        hooks: Box::new(NoEngines),
    };
    std::process::exit(mysqld_main(&args, server));
}
