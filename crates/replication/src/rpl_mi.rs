// Copyright (c) 2006, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_mi.cc, sql/rpl_mi.h.

//! What a channel knows of its source: `mysql.slave_master_info`.

use binlog_event::BIN_LOG_HEADER_SIZE;
use session::GLOBAL;
use sql::rpl_sys_table_access::InfoValue::{self, Null, Number, Text};

pub const TABLE: &str = "slave_master_info";
const LINES_IN_MASTER_INFO: u64 = 33;
/// The place of `Channel_name`
pub const CHANNEL: usize = 23;
const DEFAULT_CONNECT_RETRY: u32 = 60;

/// `Master_info`, as far as it is kept and told
#[derive(Clone, Debug)]
pub struct MasterInfo {
    pub host: String,
    pub user: String,
    pub password: String,
    /// `start_user_configured`: what START REPLICA has given for one run
    pub start_user: Option<String>,
    pub start_password: Option<String>,
    pub port: u32,
    pub connect_retry: u32,
    pub retry_count: u64,
    pub log_name: String,
    pub log_pos: u64,
    pub ssl: bool,
    pub ssl_ca: String,
    pub ssl_capath: String,
    pub ssl_cert: String,
    pub ssl_cipher: String,
    pub ssl_key: String,
    pub ssl_verify_server_cert: bool,
    pub ssl_crl: String,
    pub ssl_crlpath: String,
    pub tls_version: String,
    pub tls_ciphersuites: Option<String>,
    pub heartbeat_period: f32,
    pub received_heartbeats: u64,
    /// Microseconds since 1970
    pub last_heartbeat: u64,
    pub bind_addr: String,
    pub network_namespace: String,
    pub ignore_server_ids: Vec<u64>,
    pub master_uuid: String,
    pub master_id: u32,
    pub uuid_from: Option<(String, u32)>,
    pub auto_position: bool,
    pub public_key_path: String,
    pub get_public_key: bool,
    pub compression_algorithm: String,
    pub zstd_compression_level: u32,
    pub source_connection_auto_failover: bool,
    pub gtid_only: bool,
    pub clock_diff_with_master: i64,
    /// The row of the table stands for it.
    pub inited: bool,
    /// RESET REPLICA has kept it in memory.
    pub reset: bool,
}

impl Default for MasterInfo {
    fn default() -> MasterInfo {
        MasterInfo {
            host: String::new(),
            user: String::new(),
            password: String::new(),
            start_user: None,
            start_password: None,
            port: 3306,
            connect_retry: DEFAULT_CONNECT_RETRY,
            retry_count: session::mysqld_options::OPT.master_retry_count.get(),
            log_name: String::new(),
            log_pos: BIN_LOG_HEADER_SIZE,
            ssl: true,
            ssl_ca: String::new(),
            ssl_capath: String::new(),
            ssl_cert: String::new(),
            ssl_cipher: String::new(),
            ssl_key: String::new(),
            ssl_verify_server_cert: false,
            ssl_crl: String::new(),
            ssl_crlpath: String::new(),
            tls_version: String::new(),
            tls_ciphersuites: None,
            heartbeat_period: 0.0,
            received_heartbeats: 0,
            last_heartbeat: 0,
            bind_addr: String::new(),
            network_namespace: String::new(),
            ignore_server_ids: Vec::new(),
            master_uuid: String::new(),
            master_id: 0,
            uuid_from: None,
            auto_position: false,
            public_key_path: String::new(),
            get_public_key: false,
            compression_algorithm: "uncompressed".into(),
            zstd_compression_level: 3,
            source_connection_auto_failover: false,
            gtid_only: false,
            clock_diff_with_master: 0,
            inited: false,
            reset: false,
        }
    }
}

fn text(s: &str) -> InfoValue {
    Text(s.as_bytes().to_vec())
}

fn flag(b: bool) -> InfoValue {
    Number(b.into())
}

/// `Server_ids`: how many there are, then each
fn pack_ids(ids: &[u64]) -> String {
    let all = std::iter::once(ids.len() as u64).chain(ids.iter().copied());
    all.map(|n| n.to_string()).collect::<Vec<_>>().join(" ")
}

impl MasterInfo {
    /// `is_configured`, but for the channel
    pub fn has_source(&self) -> bool {
        (self.inited || self.reset) && !self.host.is_empty()
    }

    /// `get_user`
    pub fn get_user(&self) -> &str {
        self.start_user.as_ref().unwrap_or(&self.user)
    }

    pub fn get_password(&self) -> &str {
        match (&self.start_password, &self.start_user) {
            (Some(password), _) => password,
            (None, Some(_)) => "",
            (None, None) => &self.password,
        }
    }

    /// `reset_start_info`
    pub fn reset_start_info(&mut self) {
        (self.start_user, self.start_password) = (None, None);
    }

    /// `init_master_log_pos`
    pub fn init_master_log_pos(&mut self) {
        self.log_name.clear();
        self.log_pos = BIN_LOG_HEADER_SIZE;
    }

    /// `write_info`
    pub fn row(&self, channel: &str) -> Vec<InfoValue> {
        vec![
            Number(LINES_IN_MASTER_INFO),
            text(&self.log_name),
            Number(self.log_pos),
            text(&self.host),
            text(&self.user),
            text(&self.password),
            Number(self.port.into()),
            Number(self.connect_retry.into()),
            flag(self.ssl),
            text(&self.ssl_ca),
            text(&self.ssl_capath),
            text(&self.ssl_cert),
            text(&self.ssl_cipher),
            text(&self.ssl_key),
            flag(self.ssl_verify_server_cert),
            text(&format!("{:.3}", self.heartbeat_period)),
            text(&self.bind_addr),
            text(&pack_ids(&self.ignore_server_ids)),
            text(&self.master_uuid),
            Number(self.retry_count),
            text(&self.ssl_crl),
            text(&self.ssl_crlpath),
            flag(self.auto_position),
            text(channel),
            text(&self.tls_version),
            text(&self.public_key_path),
            flag(self.get_public_key),
            text(&self.network_namespace),
            text(&self.compression_algorithm),
            Number(self.zstd_compression_level.into()),
            self.tls_ciphersuites.as_ref().map_or(Null, |s| text(s)),
            flag(self.source_connection_auto_failover),
            flag(self.gtid_only),
        ]
    }

    /// `read_info`. The name of the channel comes with it.
    pub fn from_row(row: &[InfoValue]) -> Option<(String, MasterInfo)> {
        let mut row = row.iter().skip(1);
        let mut next = || row.next();
        macro_rules! string {
            () => {
                next()?.text().unwrap_or_default()
            };
        }
        macro_rules! number {
            () => {
                next()?.number()
            };
        }
        let mut mi = MasterInfo {
            log_name: string!(),
            log_pos: number!(),
            host: string!(),
            user: string!(),
            password: string!(),
            port: number!() as u32,
            connect_retry: number!() as u32,
            ssl: number!() != 0,
            ssl_ca: string!(),
            ssl_capath: string!(),
            ssl_cert: string!(),
            ssl_cipher: string!(),
            ssl_key: string!(),
            ssl_verify_server_cert: number!() != 0,
            heartbeat_period: string!().parse().unwrap_or(0.0),
            bind_addr: string!(),
            inited: true,
            ..MasterInfo::default()
        };
        let ids = string!();
        mi.ignore_server_ids = ids.split(' ').skip(1).filter_map(|n| n.parse().ok()).collect();
        mi.master_uuid = string!();
        mi.retry_count = number!();
        mi.ssl_crl = string!();
        mi.ssl_crlpath = string!();
        mi.auto_position = number!() != 0;
        let channel = string!();
        mi.tls_version = string!();
        mi.public_key_path = string!();
        mi.get_public_key = number!() != 0;
        mi.network_namespace = string!();
        mi.compression_algorithm = string!();
        mi.zstd_compression_level = number!() as u32;
        mi.tls_ciphersuites = next()?.text();
        mi.source_connection_auto_failover = number!() != 0;
        mi.gtid_only = number!() != 0;
        Some((channel, mi))
    }

    /// The period that a channel gets when it is given another source
    pub fn default_heartbeat_period() -> f32 {
        const REPLICA_MAX_HEARTBEAT_PERIOD: f32 = 4_294_967.0;
        (GLOBAL.replica_net_timeout.get() as f32 / 2.0).min(REPLICA_MAX_HEARTBEAT_PERIOD)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_row_comes_back_as_it_was() {
        let mi = MasterInfo {
            host: "h".into(),
            port: 3307,
            heartbeat_period: 1.5,
            ignore_server_ids: vec![3, 9],
            tls_ciphersuites: Some("x".into()),
            auto_position: true,
            log_name: "binlog.000002".into(),
            log_pos: 157,
            ..MasterInfo::default()
        };
        let row = mi.row("ch");
        assert_eq!(row.len() as u64, LINES_IN_MASTER_INFO);
        assert_eq!(row[17], text("2 3 9"));
        let (channel, back) = MasterInfo::from_row(&row).unwrap();
        assert_eq!(channel, "ch");
        assert_eq!(row[CHANNEL], text("ch"));
        assert!(back.inited);
        assert_eq!(back.row("ch"), row);
    }
}
