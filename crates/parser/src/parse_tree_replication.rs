// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4: LEX_SOURCE_INFO and LEX_REPLICA_CONNECTION of sql/sql_lex.h, and their use in sql/sql_yacc.yy.

//! `CHANGE REPLICATION ...`, `START REPLICA`, `STOP REPLICA`, `START GROUP_REPLICATION`.

use crate::error::Reported;
use crate::lex_string::LexString;
use crate::parse_location::Pos;
use crate::parse_tree_helpers::c_str;
use crate::reported;
use crate::sql_parse::Parser;
use errors::*;

pub(crate) const BIN_LOG_HEADER_SIZE: u64 = 4;

/// `LEX_SOURCE_INFO`: `None` is `LEX_MI_UNCHANGED`, or an option that is not given.
#[derive(Clone, Debug, Default)]
pub struct LexSourceInfo {
    pub host: Option<LexString>,
    pub network_namespace: Option<LexString>,
    pub bind_addr: Option<LexString>,
    pub user: Option<LexString>,
    pub password: Option<LexString>,
    pub port: Option<u32>,
    pub connect_retry: Option<u32>,
    pub retry_count: Option<u64>,
    pub sql_delay: Option<i32>,
    pub ssl: Option<bool>,
    pub ssl_ca: Option<LexString>,
    pub ssl_capath: Option<LexString>,
    pub tls_version: Option<LexString>,
    /// `Some(None)`: `NULL`
    pub tls_ciphersuites: Option<Option<LexString>>,
    pub ssl_cert: Option<LexString>,
    pub ssl_cipher: Option<LexString>,
    pub ssl_key: Option<LexString>,
    pub ssl_verify_server_cert: Option<bool>,
    pub ssl_crl: Option<LexString>,
    pub ssl_crlpath: Option<LexString>,
    pub public_key_path: Option<LexString>,
    pub get_public_key: Option<bool>,
    /// More than `replica_net_timeout` gives the warning `ER_REPLICA_HEARTBEAT_VALUE_OUT_OF_RANGE_MAX`: that is for who knows
    /// this variable.
    pub heartbeat_period: Option<f32>,
    /// `None`: `IGNORE_SERVER_IDS` is not given.
    pub repl_ignore_server_ids: Option<Vec<u64>>,
    pub compression_algorithm: Option<LexString>,
    pub zstd_compression_level: Option<u32>,
    pub auto_position: Option<bool>,
    /// The account's name and host; `Some(None)`: `NULL`.
    pub privilege_checks_user: Option<Option<(LexString, LexString)>>,
    pub require_row_format: Option<bool>,
    pub require_table_primary_key_check: Option<PrimaryKeyCheck>,
    pub source_connection_auto_failover: Option<bool>,
    pub assign_gtids_to_anonymous_transactions: Option<AnonymousToGtid>,
    pub gtid_only: Option<bool>,
    // Where to read from, and `UNTIL`.
    pub log_file_name: Option<LexString>,
    /// 4 at least.
    pub pos: Option<u64>,
    pub relay_log_name: Option<LexString>,
    /// 4 at least.
    pub relay_log_pos: Option<u64>,
    pub gtid: Option<UntilGtid>,
    pub until_after_gaps: bool,
}

/// `LEX_MI_PK_CHECK_*`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrimaryKeyCheck {
    Stream,
    On,
    Off,
    Generate,
}

/// `LEX_MI_ANONYMOUS_TO_GTID_*`
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnonymousToGtid {
    Off,
    Local,
    Uuid(LexString),
}

/// `gtid`, `gtid_until_condition`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UntilGtid {
    /// `SQL_AFTER_GTIDS`, not `SQL_BEFORE_GTIDS`.
    pub after: bool,
    pub gtid: LexString,
}

/// A rule of `CHANGE REPLICATION FILTER`. An empty list takes all rules of the kind away.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplicationFilter {
    DoDb(Vec<LexString>),
    IgnoreDb(Vec<LexString>),
    /// Names `db.table`.
    DoTable(Vec<LexString>),
    IgnoreTable(Vec<LexString>),
    WildDoTable(Vec<LexString>),
    WildIgnoreTable(Vec<LexString>),
    RewriteDb(Vec<(LexString, LexString)>),
}

// `replica_thd_opt`
pub const REPLICA_IO: u32 = 1;
pub const REPLICA_SQL: u32 = 2;

/// `LEX_REPLICA_CONNECTION`
#[derive(Clone, Debug, Default)]
pub struct LexReplicaConnection {
    pub user: Option<LexString>,
    pub password: Option<LexString>,
    pub plugin_auth: Option<LexString>,
    pub plugin_dir: Option<LexString>,
}

impl LexReplicaConnection {
    pub(crate) fn is_empty(&self) -> bool {
        self.user.is_none() && self.password.is_none() && self.plugin_auth.is_none() && self.plugin_dir.is_none()
    }
}

/// `START REPLICA`
#[derive(Clone, Debug)]
pub struct StartReplica {
    /// Bits `REPLICA_IO`, `REPLICA_SQL`; 0 is both.
    pub thread_options: u32,
    /// `replica_until`: `UNTIL`, in the last six fields.
    pub until: Option<Box<LexSourceInfo>>,
    pub connection: Box<LexReplicaConnection>,
    pub opt_channel_name: Option<LexString>,
}

/// `opt_replica_until`: what belongs together.
pub(crate) fn check_until(mi: &LexSourceInfo) -> Result<(), Reported> {
    let source = (mi.log_file_name.is_some(), mi.pos.is_some());
    let relay = (mi.relay_log_name.is_some(), mi.relay_log_pos.is_some());
    let any = |pair: (bool, bool)| pair.0 || pair.1;
    let gtid = mi.gtid.is_some();
    let positions = any(source) || any(relay);
    let complete = source == (true, true) || relay == (true, true) || gtid || mi.until_after_gaps;
    match positions && gtid || !complete || (positions || gtid) && mi.until_after_gaps {
        true => Err(reported!(ER_BAD_REPLICA_UNTIL_COND)),
        false => Ok(()),
    }
}

/// `mysql::gtid::Uuid::is_valid(text, TEXT_LENGTH)`: the first 36 characters.
pub(crate) fn is_uuid(text: &[u8]) -> bool {
    let is_right = |(i, c): (usize, &u8)| match i {
        8 | 13 | 18 | 23 => *c == b'-',
        _ => c.is_ascii_hexdigit(),
    };
    text.get(..36).is_some_and(|text| text.iter().enumerate().all(is_right))
}

impl Parser<'_> {
    /// `SOURCE_PASSWORD`
    pub(crate) fn source_password(&mut self, password: LexString) -> Result<(), Reported> {
        if c_str(&password).len() > 32 {
            return Err(reported!(ER_CHANGE_SOURCE_PASSWORD_LENGTH));
        }
        self.mi.password = Some(password);
        self.contains_plaintext_password = true;
        Ok(())
    }

    /// `SOURCE_DELAY`
    pub(crate) fn source_delay(&mut self, pos: Pos, delay: u64) -> Result<(), Reported> {
        const SOURCE_DELAY_MAX: i32 = 0x7fff_ffff;
        let Ok(delay) = i32::try_from(delay) else {
            let text = self.lip.cpp_text(pos.cpp.start, pos.cpp.end).to_vec();
            return Err(reported!(
                ER_SOURCE_DELAY_VALUE_OUT_OF_RANGE,
                &text[..],
                SOURCE_DELAY_MAX as i64
            ));
        };
        self.mi.sql_delay = Some(delay);
        Ok(())
    }

    /// `SOURCE_HEARTBEAT_PERIOD`; the text of a number.
    pub(crate) fn heartbeat_period(&mut self, number: &[u8]) -> Result<(), Reported> {
        const REPLICA_MAX_HEARTBEAT_PERIOD: u32 = 4_294_967;
        let period: f64 = std::str::from_utf8(number)
            .ok()
            .and_then(|text| text.parse().ok())
            .unwrap_or(f64::MAX);
        let mut period = period as f32;
        if period > REPLICA_MAX_HEARTBEAT_PERIOD as f32 {
            let most = REPLICA_MAX_HEARTBEAT_PERIOD.to_string();
            return Err(reported!(ER_REPLICA_HEARTBEAT_VALUE_OUT_OF_RANGE, most.as_str()));
        }
        if period > 0.0 && (period as f64) < 0.001 {
            self.warn(
                ER_REPLICA_HEARTBEAT_VALUE_OUT_OF_RANGE_MIN,
                ER_REPLICA_HEARTBEAT_VALUE_OUT_OF_RANGE_MIN,
            );
            period = 0.0;
        }
        self.mi.heartbeat_period = Some(period);
        Ok(())
    }

    /// An option that is 0 or 1.
    pub(crate) fn zero_or_one(&self, pos: Pos, n: u64, text: Option<&str>) -> Result<Option<bool>, Reported> {
        match (n, text) {
            (0, _) => Ok(Some(false)),
            (1, _) => Ok(Some(true)),
            (_, Some(text)) => Err(self.syntax_error_text(pos, text)),
            (_, None) => Err(self.syntax_error_at(pos)),
        }
    }
}
