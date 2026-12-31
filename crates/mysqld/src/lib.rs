// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/mysqld.cc.

//! The program: options, connections, authentication, commands. What a statement does comes from outside, as a
//! `protocol::Dispatcher`; the accounts too, as an [`auth::AclLookup`].

pub mod auth;
pub mod connection;
pub mod crypt_genhash;
pub mod my_getopt;
pub mod socket_connection;
pub mod sql_parse;
mod sys;

use session::GLOBAL;
use session::sys_str::Str;
use std::sync::Arc;

/// What the crates above bring.
pub struct Server {
    pub dispatcher: Box<dyn protocol::Dispatcher>,
    pub accounts: Box<dyn auth::AclLookup>,
}

/// `MYSQL_PORT`, `MYSQL_UNIX_ADDR`
const DEFAULT_PORT: u32 = 3306;
const DEFAULT_SOCKET: &str = "/tmp/mysql.sock";

/// `mysqld_main`, without what the start still lacks: option files, the error log, the data directory.
/// Returns the exit code.
pub fn mysqld_main(args: &[Vec<u8>], server: Server) -> i32 {
    // Every thread made from here on has the signals blocked, and one thread waits for them.
    sys::block_signals();
    match my_getopt::handle_options(args) {
        Ok(options) if options.version => {
            let text = |s: session::SysStr| String::from_utf8_lossy(s.as_deref().unwrap_or(b"")).into_owned();
            println!(
                "{}  Ver {} for Linux on {} ({})",
                String::from_utf8_lossy(&args[0]),
                text(GLOBAL.version.get()),
                std::env::consts::ARCH,
                text(GLOBAL.version_comment.get()),
            );
            return 0;
        }
        Ok(options) => options.warnings.iter().for_each(|w| eprintln!("{w}")),
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    }
    if GLOBAL.port.get() == 0 {
        GLOBAL.port.set(DEFAULT_PORT);
    }
    if GLOBAL.socket.get().is_none_or(|s| s.is_empty()) {
        GLOBAL.socket.set(Some(Str::Static(DEFAULT_SOCKET)));
    }
    let listener = match socket_connection::MysqldSocketListener::setup() {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    connection::connection_event_loop(listener, &Arc::new(server));
    0
}
