// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_parse.cc (the statements of replication).

//! The border to replication, which runs statements itself and so stands above this crate.

use crate::sql_parse::Command;
use errors::ER_NOT_SUPPORTED_YET;
use parser::{PtShow, Statement};
use protocol::Protocol;
use session::{EnumServerCommand, Reported, Thd};
use std::sync::OnceLock;

pub trait Replication: Send + Sync {
    /// CHANGE REPLICATION SOURCE TO, CHANGE REPLICATION FILTER, START REPLICA, STOP REPLICA
    fn execute(&self, command: Command, statement: Statement) -> Result<(), Reported>;
    /// RESET REPLICA
    fn reset_replica(&self, thd: &mut Thd, channel: Option<&[u8]>, all: bool) -> Result<(), Reported>;
    /// FLUSH RELAY LOGS
    fn flush_relay_logs(&self, thd: &mut Thd, channel: Option<&[u8]>) -> Result<(), Reported>;
    /// SHOW REPLICA STATUS, SHOW REPLICAS, SHOW RELAYLOG EVENTS
    fn show(&self, command: Command, show: PtShow) -> Result<(), Reported>;
    /// COM_BINLOG_DUMP, COM_BINLOG_DUMP_GTID, COM_REGISTER_SLAVE
    fn other(&self, thd: &mut Thd, protocol: &mut Protocol, command: EnumServerCommand, packet: &[u8]) -> bool;
}

/// Brought by the program at the start
pub static REPLICATION: OnceLock<&'static dyn Replication> = OnceLock::new();

pub(crate) fn replication(thd: &mut Thd) -> Result<&'static dyn Replication, Reported> {
    match REPLICATION.get() {
        Some(replication) => Ok(*replication),
        None => Err(thd.my_error(ER_NOT_SUPPORTED_YET, &["replication".into()])),
    }
}
