// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/prepare_command_handler.cc, plugin/x/src/prepare_param_handler.cc,
// plugin/x/src/prepared_statement_builder.cc.

//! Prepared statements, whose numbers the client gives, and cursors on them.

use crate::client::Client;
use crate::command_delegate::{CollectDelegate, CommandDelegate, FieldValue, Info};
use crate::expr_generator::{CT_JSON, Generator, Placeholder, document_model_is_table};
use crate::getter_any::{ScalarValue, scalar_value};
use crate::messages::*;
use crate::notices::NoticeType;
use crate::query_string_builder::QueryStringBuilder;
use crate::session::Session;
use crate::sql_statement_builder::{self, SQL_NAMESPACE};
use crate::statement_builder::DocumentIds;
use crate::streaming_command_delegate::{Kind, StreamingDelegate};
use crate::xpl_error::*;
use handler::FieldType;
use protocol::mysql_com::{CURSOR_TYPE_NO_CURSOR, CURSOR_TYPE_READ_ONLY};
use protocol::{ComData, PsParam};
use session::EnumServerCommand as Com;
use std::collections::BTreeMap;

/// `Prepared_stmt_info`
struct Prepared {
    server_id: u32,
    kind: PrepareType,
    placeholders: Vec<Placeholder>,
    args_offset: u32,
    is_table_model: bool,
    cursor: Option<u32>,
}

#[derive(Default)]
pub struct PreparedStatements {
    statements: BTreeMap<u32, Prepared>,
    /// Each with the number of its statement; the encoder is here only while a command runs.
    cursors: BTreeMap<u32, (u32, Box<StreamingDelegate>)>,
}

impl PreparedStatements {
    pub fn clear(&mut self) {
        *self = PreparedStatements::default();
    }

    fn get(&self, id: u32, end: &str) -> Result<&Prepared> {
        let text = || format!("Statement with ID={id} was not prepared{end}");
        self.statements
            .get(&id)
            .ok_or_else(|| ErrorCode::new(ER_X_BAD_STATEMENT_ID, text()))
    }
}

/// `Any_to_param_handler`, `Any_to_json_param_handler`: the type, and the value in the form of the binary protocol.
fn parameter(value: ScalarValue<'_>, is_json: bool) -> (FieldType, bool, Option<Vec<u8>>) {
    use ScalarValue::*;
    let quoted = |text: &[u8]| [b"\"", text, b"\""].concat();
    let (field_type, bytes) = match value {
        Null if is_json => (FieldType::String, b"null".to_vec()),
        Null => return (FieldType::Null, false, None),
        Bool(value) if is_json => (FieldType::String, value.to_string().into_bytes()),
        String(text) if is_json => (FieldType::String, quoted(text)),
        Octets(text, content_type) if is_json && content_type != CT_JSON => (FieldType::String, quoted(text)),
        String(text) | Octets(text, _) => (FieldType::String, text.to_vec()),
        Signed(value) => (FieldType::Longlong, value.to_le_bytes().to_vec()),
        Unsigned(value) => return (FieldType::Longlong, true, Some(value.to_le_bytes().to_vec())),
        Double(value) => (FieldType::Double, value.to_le_bytes().to_vec()),
        Float(value) => (FieldType::Float, value.to_le_bytes().to_vec()),
        Bool(value) => (FieldType::Tiny, vec![value.into()]),
    };
    (field_type, false, Some(bytes))
}

impl Session {
    pub fn prepared(&mut self, client: &mut Client, message: ClientMessage) -> Result {
        match message {
            ClientMessage::Prepare(prepare) => self.execute_prepare(client, &prepare),
            ClientMessage::PrepareExecute(execute) => self.execute_execute(client, &execute),
            ClientMessage::PrepareDeallocate(deallocate) => {
                client.proto().count(|s| &s.prep_deallocate, 1);
                self.statements.get(deallocate.stmt_id, "")?;
                self.deallocate(deallocate.stmt_id)?;
                client.proto().send_ok("");
                Ok(())
            }
            ClientMessage::CursorOpen(open) => self.execute_cursor_open(client, &open),
            ClientMessage::CursorFetch(fetch) => {
                client.proto().count(|s| &s.cursor_fetch, 1);
                self.cursor_fetch(client, fetch.cursor_id, fetch.fetch_rows.unwrap_or_default())?;
                client.proto().send_exec_ok();
                Ok(())
            }
            ClientMessage::CursorClose(close) => {
                client.proto().count(|s| &s.cursor_close, 1);
                let id = close.cursor_id;
                let Some((stmt_id, _)) = self.statements.cursors.remove(&id) else {
                    return Err(no_cursor(id));
                };
                if let Some(statement) = self.statements.statements.get_mut(&stmt_id) {
                    statement.cursor = None;
                }
                client.proto().send_ok("");
                Ok(())
            }
            _ => unreachable!("the dispatcher gives these messages only"),
        }
    }

    /// `build_query`: how many arguments the message itself has, and whether it is about a table.
    fn build_query(
        &mut self,
        client: &Client,
        qb: &mut QueryStringBuilder,
        message: &PrepareOneOfMessage,
        placeholders: &mut Vec<Placeholder>,
    ) -> Result<(u32, bool)> {
        macro_rules! generate {
            ($message:expr, |$generator:ident, $crud:ident| $build:expr) => {{
                let $crud = $message.clone().unwrap_or_default();
                let is_table = document_model_is_table($crud.data_model);
                let mut $generator = Generator::new(qb, &$crud.args, &$crud.collection, is_table);
                $generator.placeholders = Some(placeholders);
                $build?;
                Ok(($crud.args.len() as u32, is_table))
            }};
        }
        match message.type_ {
            PrepareType::Find => generate!(message.find, |g, find| g.find(&find)),
            PrepareType::Insert => {
                let shared = self.shared.clone();
                let mut ids = DocumentIds {
                    generator: &client.server.document_ids.read(),
                    made: &mut shared.document_ids.lock(),
                };
                generate!(message.insert, |g, insert| g.insert(&insert, &mut ids))
            }
            PrepareType::Update => generate!(message.update, |g, update| g.update(&update)),
            PrepareType::Delete => generate!(message.delete, |g, delete| g.delete(&delete)),
            PrepareType::Stmt => {
                let stmt = message.stmt_execute.clone().unwrap_or_default();
                if stmt.namespace.as_deref().unwrap_or(SQL_NAMESPACE) != SQL_NAMESPACE {
                    return Err(ErrorCode::new(ER_X_INVALID_NAMESPACE, "Expected namespace 'sql'"));
                }
                sql_statement_builder::build(qb, &stmt.stmt, &stmt.args)?;
                let numbers = 0..qb.count_tags() as u32;
                placeholders.extend(numbers.map(|id| Placeholder { id, is_json: false }));
                Ok((stmt.args.len() as u32, true))
            }
        }
    }

    fn execute_prepare(&mut self, client: &mut Client, message: &Prepare) -> Result {
        client.proto().count(|s| &s.prep_prepare, 1);
        let id = message.stmt_id;
        if self.statements.statements.contains_key(&id) {
            self.deallocate(id)?;
        }
        let mut qb = self.sql.query_string_builder();
        let mut placeholders = Vec::new();
        let (args_offset, is_table_model) = self.build_query(client, &mut qb, &message.stmt, &mut placeholders)?;
        let data = ComData::StmtPrepare(qb.get());
        let (done, collected) = self.sql.run(Com::StmtPrepare, data, Box::<CollectDelegate>::default());
        done?;
        let server_id = match collected.rows.first().and_then(|row| row.first()) {
            Some(FieldValue::Integer(id, _)) => *id as u32,
            _ => 0,
        };
        let statement = Prepared {
            server_id,
            kind: message.stmt.type_,
            placeholders,
            args_offset,
            is_table_model,
            cursor: None,
        };
        self.statements.statements.insert(id, statement);
        self.shared.prepared.lock().insert(id, server_id);
        client.proto().send_ok("");
        Ok(())
    }

    /// `execute_deallocate_impl`
    fn deallocate(&mut self, id: u32) -> Result {
        let server_id = self.statements.get(id, "")?.server_id;
        let data = ComData::StmtClose(server_id);
        self.sql
            .run(Com::StmtClose, data, Box::<CollectDelegate>::default())
            .0?;
        if let Some(cursor) = self.statements.statements.remove(&id).and_then(|s| s.cursor) {
            self.statements.cursors.remove(&cursor);
        }
        self.shared.prepared.lock().remove(&id);
        Ok(())
    }

    /// `execute_execute_impl`. The delegate has the encoder, and comes back with it.
    fn run_prepared(
        &mut self,
        message: &PrepareExecute,
        delegate: Box<StreamingDelegate>,
    ) -> (Result, Box<StreamingDelegate>) {
        let values = self.parameters(message);
        let (server_id, has_cursor, is_insert, values) = match values {
            Ok(values) => values,
            Err(error) => return (Err(error), delegate),
        };
        let parameters = values.iter().map(|(field_type, unsigned_type, value)| PsParam {
            field_type: *field_type,
            unsigned_type: *unsigned_type,
            value: value.as_deref(),
            name: b"",
        });
        let open_cursor = match has_cursor {
            true => CURSOR_TYPE_READ_ONLY,
            false => CURSOR_TYPE_NO_CURSOR,
        };
        let data = ComData::StmtExecute {
            stmt_id: server_id,
            open_cursor,
            parameters: parameters.collect(),
            has_new_types: true,
        };
        if is_insert {
            self.configure_document_ids();
        }
        let done = self.sql.run(Com::StmtExecute, data, delegate);
        self.shared.document_ids.lock().is_kept = false;
        done
    }

    #[allow(clippy::type_complexity)]
    fn parameters(
        &self,
        message: &PrepareExecute,
    ) -> Result<(u32, bool, bool, Vec<(FieldType, bool, Option<Vec<u8>>)>)> {
        let statement = self.statements.get(message.stmt_id, "")?;
        let args = &message.args;
        if let Some(missing) = statement.placeholders.iter().find(|p| p.id as usize >= args.len()) {
            let position = missing.id + statement.args_offset;
            let text = format!("There is no argument for statement placeholder at position: {position}");
            return Err(ErrorCode::new(ER_X_PREPARED_EXECUTE_ARGUMENT_CONSISTENCY, text));
        }
        let value = |placeholder: &Placeholder| {
            let arg = &args[placeholder.id as usize];
            scalar_value(arg)
                .map(|value| parameter(value, placeholder.is_json))
                .map_err(|_| {
                    let of = if arg.scalar.is_some() { "Scalar" } else { "Any" };
                    let text = format!(
                        "Argument at index '{}' and of type 'Mysqlx.Datatypes.{of}' is not supported for binding to prepared \
                         statement",
                        placeholder.id
                    );
                    ErrorCode::new(ER_X_PREPARED_EXECUTE_ARGUMENT_NOT_SUPPORTED, text)
                })
        };
        let values = statement.placeholders.iter().map(value).collect::<Result<_>>()?;
        let is_insert = statement.kind == PrepareType::Insert;
        Ok((statement.server_id, statement.cursor.is_some(), is_insert, values))
    }

    fn execute_execute(&mut self, client: &mut Client, message: &PrepareExecute) -> Result {
        client.proto().count(|s| &s.prep_execute, 1);
        let statement = self.statements.get(message.stmt_id, "")?;
        let gives_ids = matches!(statement.kind, PrepareType::Insert | PrepareType::Stmt);
        let kind = Kind::Prepare {
            affected_rows: statement.kind != PrepareType::Find,
            insert_id: gives_ids && statement.is_table_model,
            document_ids: gives_ids && !statement.is_table_model,
        };
        let compact = message.compact_metadata.unwrap_or_default();
        let delegate = Box::new(StreamingDelegate::new(kind, client.take_encoder(), compact));
        let (done, delegate) = self.run_prepared(message, delegate);
        self.finish(client, *delegate);
        done
    }

    /// `send_notices`
    fn send_cursor_notices(&mut self, client: &mut Client, stmt_id: u32, info: &Info) {
        if info.num_warnings > 0 && self.shared.notices.is_enabled(NoticeType::Warning) {
            self.send_warnings(client, false);
        }
        let Some(statement) = self.statements.statements.get(&stmt_id).filter(|_| info.got_eof) else {
            return;
        };
        let proto = client.proto();
        if !info.message.is_empty() {
            proto.send_notice_txt_message(&info.message);
        }
        if statement.kind != PrepareType::Find {
            proto.send_notice_rows_affected(info.affected_rows);
        }
        if matches!(statement.kind, PrepareType::Insert | PrepareType::Stmt) {
            if !statement.is_table_model {
                let ids = self.shared.document_ids.lock().ids.clone();
                proto.send_notice_generated_document_ids(&ids);
            } else if info.last_insert_id > 0 {
                proto.send_notice_last_insert_id(info.last_insert_id);
            }
        }
    }

    fn execute_cursor_open(&mut self, client: &mut Client, message: &CursorOpen) -> Result {
        client.proto().count(|s| &s.cursor_open, 1);
        let execute = message.stmt.prepare_execute.clone().unwrap_or_default();
        let (id, stmt_id) = (message.cursor_id, execute.stmt_id);
        self.statements.cursors.remove(&id);
        self.statements.get(stmt_id, ".")?;
        let statement = self.statements.statements.get_mut(&stmt_id).expect("it was found");
        if let Some(other) = statement.cursor.replace(id) {
            self.statements.cursors.remove(&other);
        }
        let fetch_rows = message.fetch_rows.unwrap_or_default();
        let compact = execute.compact_metadata.unwrap_or_default();
        let mut delegate = Box::new(StreamingDelegate::new(Kind::Cursor, client.take_encoder(), compact));
        delegate.ignore_fetch_suspended = fetch_rows > 0;
        let (done, mut delegate) = self.run_prepared(&execute, delegate);
        client.put_encoder(delegate.take_encoder());
        let info = delegate.info().clone();
        self.send_cursor_notices(client, stmt_id, &info);
        done?;
        self.statements.cursors.insert(id, (stmt_id, delegate));
        if fetch_rows > 0 && !info.got_eof {
            self.cursor_fetch(client, id, fetch_rows)?;
        }
        client.proto().send_exec_ok();
        Ok(())
    }

    /// `execute_cursor_fetch_impl`
    fn cursor_fetch(&mut self, client: &mut Client, id: u32, rows: u64) -> Result {
        let found = self.statements.cursors.get(&id);
        let (stmt_id, delegate) = found.ok_or_else(|| no_cursor(id))?;
        if delegate.info().got_eof {
            let text = format!("No more data in cursor (cursor id:{id})");
            return Err(ErrorCode::new(ER_X_CURSOR_REACHED_EOF, text));
        }
        let stmt_id = *stmt_id;
        let server_id = self.statements.get(stmt_id, "")?.server_id;
        let (_, mut delegate) = self.statements.cursors.remove(&id).expect("it was found");
        delegate.put_encoder(client.take_encoder());
        let data = ComData::StmtFetch {
            stmt_id: server_id,
            num_rows: rows as u32,
        };
        let (done, mut delegate) = self.sql.run(Com::StmtFetch, data, delegate);
        client.put_encoder(delegate.take_encoder());
        let info = delegate.info().clone();
        self.statements.cursors.insert(id, (stmt_id, delegate));
        self.send_cursor_notices(client, stmt_id, &info);
        done
    }
}

fn no_cursor(id: u32) -> ErrorCode {
    ErrorCode::new(ER_X_BAD_CURSOR_ID, format!("Cursor with ID={id} was not opened."))
}
