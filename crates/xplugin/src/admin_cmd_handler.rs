// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/admin_cmd_handler.cc.

//! The commands of the namespace `mysqlx`.

use crate::admin_cmd_arguments::Arguments;
use crate::client::Client;
use crate::encoder::{ColumnInfo, ColumnNames, ColumnType, Encoder};
use crate::log_plugin;
use crate::messages::StmtExecute;
use crate::notices::{NOTICE_NAMES, NoticeType};
use crate::session::Session;
use crate::xpl_error::*;
use error_log::ERROR_LEVEL;
use errors::*;
use session::security_ctx::SUPER_ACL;

/// `k_fixed_notice_names`: those that are always sent
const FIXED_NOTICE_NAMES: [&str; 4] = [
    "account_expired",
    "generated_insert_id",
    "rows_affected",
    "produced_message",
];

pub fn send_columns(proto: &mut Encoder, columns: &[(ColumnType, &str)]) {
    proto.begin_metadata();
    for (column_type, name) in columns {
        proto.add_column(&ColumnInfo {
            column_type: *column_type,
            collation: None,
            decimals: None,
            length: None,
            flags: None,
            content_type: None,
            names: Some(ColumnNames {
                name: name.as_bytes(),
                ..Default::default()
            }),
        });
    }
    proto.send_columns();
}

pub fn end_result(proto: &mut Encoder) {
    proto.send_result_fetch_done();
    proto.send_exec_ok();
}

fn send_optional(proto: &mut Encoder, text: &[u8]) {
    match text.is_empty() {
        true => proto.field_null(),
        false => proto.field_string(text),
    }
}

impl Session {
    /// `Admin_command_handler::execute`
    pub fn admin_stmt_execute(&mut self, client: &mut Client, message: &StmtExecute) -> Result {
        client.proto().count(|s| &s.stmt_execute_mysqlx, 1);
        if self.sql.password_expired {
            let text = "You must reset your password using ALTER USER statement before executing this statement.";
            return Err(ErrorCode::new(ER_MUST_CHANGE_PASSWORD, text));
        }
        if message.stmt.is_empty() {
            log_plugin!(ERROR_LEVEL, ER_XPLUGIN_EMPTY_ADMIN_CMD);
            return Err(ErrorCode::new(ER_INTERNAL_ERROR, "Error executing statement"));
        }
        let command = lossy(&message.stmt).to_ascii_lowercase();
        let args = &mut Arguments::new(&message.args);
        let done = match command.as_str() {
            "ping" => self.ping(client, args),
            "list_clients" => self.list_clients(client, args),
            "kill_client" => self.kill_client(client, args),
            "enable_notices" => self.switch_notices(client, args, true),
            "disable_notices" => self.switch_notices(client, args, false),
            "list_notices" => self.list_notices(client, args),
            "create_collection" => self.create_collection(client, args),
            "drop_collection" => self.drop_collection(client, args),
            "ensure_collection" => self.ensure_collection(client, args),
            "modify_collection_options" => self.modify_collection_options(client, args),
            "get_collection_options" => self.get_collection_options(client, args),
            "create_collection_index" => self.create_collection_index(client, args),
            "drop_collection_index" => self.drop_collection_index(client, args),
            "list_objects" => self.list_objects(client, args),
            _ => {
                let text = format!("Invalid mysqlx command {command}");
                Err(ErrorCode::new(ER_X_INVALID_ADMIN_COMMAND, text))
            }
        };
        done.map_err(|error| match error.error {
            ER_X_CMD_INVALID_ARGUMENT => {
                let text = format!("{} for {command} command", error.text());
                ErrorCode::new(ER_X_CMD_INVALID_ARGUMENT, text)
            }
            _ => error,
        })
    }

    fn ping(&mut self, client: &mut Client, args: &mut Arguments<'_>) -> Result {
        client.proto().count(|s| &s.stmt_ping, 1);
        args.end()?;
        client.proto().send_exec_ok();
        Ok(())
    }

    fn list_clients(&mut self, client: &mut Client, args: &mut Arguments<'_>) -> Result {
        client.proto().count(|s| &s.stmt_list_clients, 1);
        args.end()?;
        let is_super = self.sql.security_ctx().check_access(SUPER_ACL);
        let own = self.shared.owner.lock().clone().unwrap_or_default();
        let clients = client.server.clients();
        let proto = client.proto();
        let columns = [
            (ColumnType::Uint, "client_id"),
            (ColumnType::Bytes, "user"),
            (ColumnType::Bytes, "host"),
            (ColumnType::Uint, "sql_session"),
        ];
        send_columns(proto, &columns);
        for other in clients {
            let session = other.session();
            let user = session.as_ref().and_then(|session| session.owner.lock().clone());
            // `can_see_user`
            if !is_super && (own.is_empty() || user.as_ref() != Some(&own)) {
                continue;
            }
            proto.start_row();
            proto.field_unsigned_longlong(other.id);
            send_optional(proto, user.as_deref().unwrap_or_default());
            send_optional(proto, other.host.lock().as_bytes());
            match session.filter(|_| user.is_some()) {
                Some(session) => proto.field_unsigned_longlong(session.thd.thread_id.into()),
                None => proto.field_null(),
            }
            proto.send_row();
        }
        end_result(proto);
        Ok(())
    }

    fn kill_client(&mut self, client: &mut Client, args: &mut Arguments<'_>) -> Result {
        client.proto().count(|s| &s.stmt_kill_client, 1);
        let id = args.uint("id")?;
        args.end()?;
        let server = client.server.clone();
        server.kill_client(id, client.shared.id, |thread_id| {
            self.sql.query(format!("KILL {thread_id}").as_bytes()).map(drop)
        })?;
        client.proto().send_exec_ok();
        Ok(())
    }

    fn switch_notices(&mut self, client: &mut Client, args: &mut Arguments<'_>, on: bool) -> Result {
        match on {
            true => client.proto().count(|s| &s.stmt_enable_notices, 1),
            false => client.proto().count(|s| &s.stmt_disable_notices, 1),
        }
        let names = args.strings("notice")?;
        args.end()?;
        let mut notices = Vec::new();
        for name in &names {
            let error = |number, what: &str| Err(ErrorCode::new(number, [what.as_bytes(), name].concat()));
            if FIXED_NOTICE_NAMES.iter().any(|fixed| fixed.as_bytes() == name) {
                if !on {
                    return error(ER_X_CANNOT_DISABLE_NOTICE, "Cannot disable notice ");
                }
                continue;
            }
            match NOTICE_NAMES.iter().find(|(known, _)| known.as_bytes() == name) {
                Some((_, notice)) => notices.push(*notice),
                None => return error(ER_X_BAD_NOTICE, "Invalid notice name "),
            }
        }
        for notice in notices {
            self.shared.notices.set_enabled(notice, on);
        }
        client.proto().send_exec_ok();
        Ok(())
    }

    fn list_notices(&mut self, client: &mut Client, args: &mut Arguments<'_>) -> Result {
        client.proto().count(|s| &s.stmt_list_notices, 1);
        args.end()?;
        let proto = client.proto();
        send_columns(proto, &[(ColumnType::Bytes, "notice"), (ColumnType::Sint, "enabled")]);
        let mut add = |name: &str, on: bool| {
            proto.start_row();
            proto.field_string(name.as_bytes());
            proto.field_signed_longlong(on.into());
            proto.send_row();
        };
        // In the order of `Notice_type`: the warnings first
        let (warnings, others): (Vec<_>, Vec<_>) = NOTICE_NAMES.iter().partition(|(_, n)| *n == NoticeType::Warning);
        for (name, notice) in warnings.into_iter().chain(others) {
            add(name, self.shared.notices.is_enabled(notice));
        }
        for name in FIXED_NOTICE_NAMES {
            add(name, true);
        }
        end_result(proto);
        Ok(())
    }
}
