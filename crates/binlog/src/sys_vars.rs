// Copyright (c) 2009, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sys_vars.cc, sql/sys_vars.h (Sys_var_gtid_next, Sys_var_gtid_purged, Sys_var_gtid_executed, Sys_var_gtid_owned).

//! The variables whose values are the binary log's.

use crate::opt_bin_log;
use crate::rpl_gtid_state::{add_lost_gtids, gtid_state, set_gtid_next};
use binlog_event::gtid::{GtidSet, GtidSpecification};
use errors::ER_MALFORMED_GTID_SPECIFICATION;
use session::set_var::SetVar;
use session::sys_vars_hooks::{register_pre_update, register_read, register_update};
use session::{Reported, Thd, Value};

/// Once, at the start
pub fn init() {
    register_read("gtid_executed", |_, _| text(gtid_state().executed_gtids.to_string()));
    register_read("gtid_purged", |_, _| {
        let state = gtid_state();
        // Without a log every transaction is as good as purged.
        let set = match opt_bin_log() {
            true => &state.lost_gtids,
            false => &state.executed_gtids,
        };
        text(set.to_string())
    });
    register_read("gtid_owned", |thd, global| match global {
        true => text(gtid_state().owned_gtids_text()),
        false => text(thd.owned_gtid.to_string()),
    });
    register_pre_update("gtid_next", update_gtid_next);
    // `Sys_var_enum_binlog_checksum::global_update`: another checksum begins with another file.
    register_update("binlog_checksum_update", |thd, _, _| {
        let rotated = crate::binlog::rotate_and_purge(true);
        rotated.map_err(|(code, text)| thd.my_message(code, text))
    });
    register_pre_update("gtid_purged", |thd, set| {
        let parsed = GtidSet::parse(set.save.as_bytes().unwrap_or_default());
        match parsed {
            Ok(parsed) => add_lost_gtids(thd, parsed),
            Err(_) => unreachable!("the check has read it"),
        }
    });
}

fn text(text: String) -> Value {
    Value::Str(text.into_bytes().as_slice().into())
}

fn update_gtid_next(thd: &mut Thd, set: &SetVar) -> Result<(), Reported> {
    let value = set.save.as_bytes().unwrap_or_default();
    match GtidSpecification::parse(value) {
        Ok(spec) => set_gtid_next(thd, spec),
        Err(_) => Err(thd.my_error(ER_MALFORMED_GTID_SPECIFICATION, &[value.into()])),
    }
}
