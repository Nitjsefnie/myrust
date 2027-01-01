// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_gtid_mode.cc.

#[allow(clippy::module_inception)]
pub mod binlog;
mod binlog_cache;
mod binlog_index;
pub mod binlog_reader;
pub mod rpl_filter;
pub mod rpl_gtid_state;
pub mod session_log;
pub mod sys_vars;
mod table_map;

pub mod gtid_mode {
    pub const OFF: u64 = 0;
    pub const ON_PERMISSIVE: u64 = 2;
    pub const ON: u64 = 3;

    pub fn get() -> u64 {
        session::GLOBAL.gtid_mode.get()
    }
}

pub fn opt_bin_log() -> bool {
    session::GLOBAL.log_bin.get()
}
