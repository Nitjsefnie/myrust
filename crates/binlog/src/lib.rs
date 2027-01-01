// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from sql/rpl_gtid_mode.cc.

pub mod rpl_gtid_state;
pub mod sys_vars;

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
