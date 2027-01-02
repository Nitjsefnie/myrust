// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/rpl_source.cc (register_replica, show_replicas).

//! The replicas that have told this source of themselves.

use crate::rpl_binlog_sender::user_var;
use auth::{CheckDb, check_access};
use binlog_event::{EventError, Reader};
use errors::*;
use handler::FieldType;
use parking_lot::Mutex;
use protocol::{SEND_EOF, SEND_NUM_ROWS, SendField};
use session::auth_acls::REPL_SLAVE_ACL;
use session::mysqld_options::OPT;
use session::{GLOBAL, Reported, Thd};
use sql::Command;
use sql::sql_show::empty_string;
use std::collections::BTreeMap;
use strings::my_charset_bin;

/// `REPLICA_INFO`
struct ReplicaInfo {
    host: Vec<u8>,
    user: Vec<u8>,
    password: Vec<u8>,
    port: u16,
    master_id: u32,
    thread_id: u32,
    uuid: Vec<u8>,
}

static SLAVE_LIST: Mutex<BTreeMap<u32, ReplicaInfo>> = Mutex::new(BTreeMap::new());

/// `register_replica`
pub fn register_replica(thd: &mut Thd, packet: &[u8]) -> Result<(), Reported> {
    check_access(thd, REPL_SLAVE_ACL, CheckDb::Any, false)?;
    let mut r = Reader(packet);
    let mut read = || {
        let id = r.u32()?;
        let mut text = |most: usize| {
            let len = usize::from(r.u8()?);
            let text = r.bytes(len)?.to_vec();
            if len > most {
                Err(EventError("too long"))
            } else {
                Ok(text)
            }
        };
        let (host, user, password) = (text(255)?, text(96)?, text(96)?);
        let port = r.u16()?;
        r.u32()?;
        let master_id = r.u32()?;
        Ok::<_, EventError>((id, host, user, password, port, master_id))
    };
    let Ok((id, host, user, password, port, master_id)) = read() else {
        return Err(thd.my_message(ER_UNKNOWN_ERROR, b"Wrong parameters when registering replica".to_vec()));
    };
    thd.server_id = id;
    let info = ReplicaInfo {
        host,
        user,
        password,
        port,
        master_id: if master_id == 0 {
            GLOBAL.server_id.get() as u32
        } else {
            master_id
        },
        thread_id: thd.shared.thread_id,
        uuid: user_var(thd, ["replica_uuid", "slave_uuid"]).unwrap_or_default(),
    };
    SLAVE_LIST.lock().insert(id, info);
    Ok(())
}

/// `unregister_replica`, when the session ends that has registered it
pub fn unregister_replica(thd: &Thd) {
    let id = thd.shared.thread_id;
    SLAVE_LIST.lock().retain(|_, info| info.thread_id != id);
}

/// `show_replicas`
pub fn show_replicas(command: Command) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    auth::check_global_access(thd, REPL_SLAVE_ACL)?;
    let number = |name, length: u32| {
        let (field, _) = empty_string(name, 0);
        let field = SendField {
            length: length + 1,
            // NOT_NULL_FLAG, UNSIGNED_FLAG, BINARY_FLAG
            flags: 1 | 32 | 128,
            decimals: 0,
            field_type: FieldType::Long,
            ..field
        };
        (field, my_charset_bin)
    };
    let with_account = OPT.show_replica_auth_info.get() || OPT.show_slave_auth_info.get();
    let mut columns = vec![number(b"Server_Id", 10), empty_string(b"Host", 255)];
    if with_account {
        columns.extend([empty_string(b"User", 32), empty_string(b"Password", 20)]);
    }
    columns.extend([
        number(b"Port", 7),
        number(b"Source_Id", 10),
        empty_string(b"Replica_UUID", 36),
    ]);
    protocol.send_result_metadata(thd, columns.into_iter(), SEND_NUM_ROWS | SEND_EOF)?;
    for (id, info) in SLAVE_LIST.lock().iter() {
        protocol.start_row();
        protocol.store_long((*id).into(), 0);
        protocol.store_string(&info.host, my_charset_bin);
        if with_account {
            protocol.store_string(&info.user, my_charset_bin);
            protocol.store_string(&info.password, my_charset_bin);
        }
        protocol.store_long(info.port.into(), 0);
        protocol.store_long(info.master_id.into(), 0);
        protocol.store_string(&info.uuid, my_charset_bin);
        protocol.end_row(thd)?;
    }
    thd.my_eof();
    Ok(())
}
