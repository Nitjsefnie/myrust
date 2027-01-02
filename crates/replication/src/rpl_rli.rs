// Copyright (c) 2006, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_rli.cc, sql/rpl_rli.h.

//! What a channel knows of what it has applied: `mysql.slave_relay_log_info`.

use crate::rpl_filter::RplFilter;
use binlog_event::gtid::GtidSet;
use session::GLOBAL;
use sql::rpl_sys_table_access::InfoValue::{self, Null, Number, Text};

pub const TABLE: &str = "slave_relay_log_info";
const MAXIMUM_LINES_IN_RELAY_LOG_INFO_FILE: u64 = 14;
/// The place of `Channel_name`
pub const CHANNEL: usize = 8;

/// `enum_require_table_primary_key`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PkCheck {
    #[default]
    Stream = 1,
    On,
    Off,
    Generate,
}

/// `Assign_gtids_to_anonymous_transactions_info`
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AssignGtids {
    #[default]
    Off,
    Local(String),
    Uuid(String),
}

/// `until_condition`
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Until {
    #[default]
    None,
    SourcePos(String, u64),
    RelayPos(String, u64),
    BeforeGtids(GtidSet),
    AfterGtids(GtidSet),
    AfterMtsGaps,
    Done,
}

impl Until {
    /// As SHOW REPLICA STATUS has it
    pub fn name(&self) -> &'static str {
        match self {
            Until::None => "None",
            Until::SourcePos(..) => "Source",
            Until::RelayPos(..) => "Relay",
            Until::BeforeGtids(_) => "SQL_BEFORE_GTIDS",
            Until::AfterGtids(_) => "SQL_AFTER_GTIDS",
            Until::AfterMtsGaps => "SQL_AFTER_MTS_GAPS",
            Until::Done => "DONE",
        }
    }

    pub fn log(&self) -> (&str, u64) {
        match self {
            Until::SourcePos(name, pos) | Until::RelayPos(name, pos) => (name, *pos),
            _ => ("", 0),
        }
    }
}

/// `Relay_log_info`, as far as it is kept and told
#[derive(Debug, Default)]
pub struct RelayLogInfo {
    /// `group_relay_log_name`, `group_relay_log_pos`: what stands before is applied.
    pub relay_log_name: String,
    pub relay_log_pos: u64,
    /// The same place in the log of the source
    pub master_log_name: String,
    pub master_log_pos: u64,
    pub sql_delay: u32,
    /// When the delay of the next transaction ends; seconds since 1970
    pub sql_delay_end: u64,
    /// `replica_parallel_workers` of the last run
    pub number_of_workers: u32,
    pub privilege_checks_user: Option<(String, String)>,
    pub require_row_format: bool,
    pub require_table_primary_key_check: PkCheck,
    pub assign_gtids: AssignGtids,
    pub inited: bool,
    /// `error_on_rli_init_info`
    pub init_failed: bool,
    /// `gtid_set`: what has been received
    pub retrieved: GtidSet,
    pub until: Until,
    pub skip_counter: u64,
    /// When the source has written what is applied now; seconds since 1970, 0 when nothing is left to apply
    pub last_master_timestamp: i64,
    /// Goes up when those who wait for a place are to give up.
    pub abort_pos_wait: u64,
    /// CHANGE REPLICATION SOURCE has given a place in the relay log only.
    pub is_master_pos_invalid: bool,
    /// The events of a source are skipped that are this server's own, unless it is set.
    pub replicate_same_server_id: bool,
    pub filter: RplFilter,
    pub retried_trans: u64,
}

fn text(s: &str) -> InfoValue {
    Text(s.as_bytes().to_vec())
}

impl RelayLogInfo {
    pub fn new() -> RelayLogInfo {
        RelayLogInfo {
            replicate_same_server_id: session::mysqld_options::OPT.replicate_same_server_id.get(),
            ..RelayLogInfo::default()
        }
    }

    /// `write_info`
    pub fn row(&self, channel: &str) -> Vec<InfoValue> {
        let (user, host) = match &self.privilege_checks_user {
            Some((user, host)) => (text(user), text(host)),
            None => (Null, Null),
        };
        let (kind, value) = match &self.assign_gtids {
            AssignGtids::Off => (1, Null),
            AssignGtids::Local(uuid) => (2, text(uuid)),
            AssignGtids::Uuid(uuid) => (3, text(uuid)),
        };
        vec![
            Number(MAXIMUM_LINES_IN_RELAY_LOG_INFO_FILE),
            text(&self.relay_log_name),
            Number(self.relay_log_pos),
            text(&self.master_log_name),
            Number(self.master_log_pos),
            Number(self.sql_delay.into()),
            Number(self.number_of_workers.into()),
            Number(1),
            text(channel),
            user,
            host,
            Number(self.require_row_format.into()),
            Number(self.require_table_primary_key_check as u64),
            Number(kind),
            value,
        ]
    }

    /// `read_info`
    pub fn read_row(&mut self, row: &[InfoValue]) -> Option<()> {
        let string = |i: usize| row.get(i).map(|v| v.text().unwrap_or_default());
        let number = |i: usize| row.get(i).map(InfoValue::number);
        self.relay_log_name = string(1)?;
        self.relay_log_pos = number(2)?;
        self.master_log_name = string(3)?;
        self.master_log_pos = number(4)?;
        self.sql_delay = number(5)? as u32;
        self.number_of_workers = number(6)? as u32;
        self.privilege_checks_user = match row.get(9)? {
            Null => None,
            user => Some((user.text()?, string(10)?)),
        };
        self.require_row_format = number(11)? != 0;
        self.require_table_primary_key_check = match string(12)?.as_str() {
            "ON" => PkCheck::On,
            "OFF" => PkCheck::Off,
            "GENERATE" => PkCheck::Generate,
            _ => PkCheck::Stream,
        };
        self.assign_gtids = match string(13)?.as_str() {
            "LOCAL" => AssignGtids::Local(string(14)?),
            "UUID" => AssignGtids::Uuid(string(14)?),
            _ => AssignGtids::Off,
        };
        Some(())
    }

    /// `is_relay_log_info_persistent`: what RESET REPLICA leaves in the table, if there is something to keep
    pub fn keeps_settings(&self) -> bool {
        self.privilege_checks_user.is_some()
            || self.require_row_format
            || self.require_table_primary_key_check != PkCheck::Stream
    }

    pub fn workers_wanted() -> usize {
        GLOBAL.replica_parallel_workers.get().max(1) as usize
    }
}
