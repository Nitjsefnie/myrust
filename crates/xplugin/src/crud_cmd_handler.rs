// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/crud_cmd_handler.cc, plugin/x/src/get_detailed_validation_error.h.

//! The CRUD messages: each becomes one statement, and some of its errors get words that fit a collection of documents.

use crate::client::Client;
use crate::command_delegate::{CollectDelegate, FieldValue, Info};
use crate::document_id::IdVariables;
use crate::expr_generator::{Generator, document_model_is_table};
use crate::messages::*;
use crate::notices::NoticeType;
use crate::query_string_builder::QueryStringBuilder;
use crate::session::Session;
use crate::statement_builder::DocumentIds;
use crate::streaming_command_delegate::{Kind, StreamingDelegate};
use crate::xpl_error::*;
use errors::*;

static NO_COLLECTION: Collection = Collection {
    name: Vec::new(),
    schema: None,
    has: 0,
};

/// The text before one of these words, which MySQL's message has
fn before<'a>(message: &'a [u8], words: &[u8]) -> Option<&'a [u8]> {
    let at = message.windows(words.len()).position(|part| part == words)?;
    Some(&message[..at.saturating_sub(1)])
}

impl Session {
    pub fn crud(&mut self, client: &mut Client, message: ClientMessage) -> Result {
        let mut qb = self.sql.query_string_builder();
        match message {
            ClientMessage::Find(find) => self.crud_find(client, qb, &find),
            ClientMessage::Insert(insert) => self.crud_insert(client, qb, &insert),
            ClientMessage::Update(update) => {
                client.proto().count(|s| &s.crud_update, 1);
                let is_table = document_model_is_table(update.data_model);
                Generator::new(&mut qb, &update.args, &update.collection, is_table).update(&update)?;
                let info = self.run_crud(client, &qb, |error| match error.error {
                    ER_BAD_NULL_ERROR if !is_table => missing_field(),
                    ER_INVALID_JSON_TEXT_IN_PARAM if !is_table => ErrorCode::new(
                        ER_X_BAD_UPDATE_DATA,
                        "Invalid data for update operation on document collection table",
                    ),
                    ER_CHECK_CONSTRAINT_VIOLATED if !is_table => wrong_document(),
                    _ => error,
                })?;
                client.proto().send_notice_rows_affected(info.affected_rows);
                client.proto().send_exec_ok();
                Ok(())
            }
            ClientMessage::Delete(delete) => {
                client.proto().count(|s| &s.crud_delete, 1);
                let is_table = document_model_is_table(delete.data_model);
                Generator::new(&mut qb, &delete.args, &delete.collection, is_table).delete(&delete)?;
                let info = self.run_crud(client, &qb, |error| error)?;
                client.proto().send_notice_rows_affected(info.affected_rows);
                client.proto().send_exec_ok();
                Ok(())
            }
            ClientMessage::CreateView(view) => {
                client.proto().count(|s| &s.crud_create_view, 1);
                qb.put("CREATE ");
                if view.replace_existing == Some(true) {
                    qb.put("OR REPLACE ");
                }
                self.run_view(client, qb, |gen_| gen_.view(&view))
            }
            ClientMessage::ModifyView(view) => {
                client.proto().count(|s| &s.crud_modify_view, 1);
                let Some(stmt) = view.stmt.clone() else {
                    let text = "The field that defines the select statement is required";
                    return Err(ErrorCode::new(ER_X_INVALID_ARGUMENT, text));
                };
                let view = CreateView {
                    collection: view.collection.clone(),
                    definer: view.definer.clone(),
                    algorithm: view.algorithm,
                    security: view.security,
                    check: view.check,
                    column: view.column.clone(),
                    stmt,
                    ..Default::default()
                };
                qb.put("ALTER ");
                self.run_view(client, qb, |gen_| gen_.view(&view))
            }
            ClientMessage::DropView(view) => {
                client.proto().count(|s| &s.crud_drop_view, 1);
                self.run_view(client, qb, |gen_| gen_.drop_view(&view))
            }
            _ => Err(ErrorCode::new(ER_UNKNOWN_COM_ERROR, "Unexpected message received")),
        }
    }

    fn run_view(
        &mut self,
        client: &mut Client,
        mut qb: QueryStringBuilder,
        build: impl FnOnce(&mut Generator<'_>) -> Result,
    ) -> Result {
        build(&mut Generator::new(&mut qb, &[], &NO_COLLECTION, true))?;
        self.run_crud(client, &qb, |error| error)?;
        client.proto().send_ok("");
        Ok(())
    }

    /// `execute`, `notice_handling_common`, for a statement without rows
    fn run_crud(
        &mut self,
        client: &mut Client,
        qb: &QueryStringBuilder,
        error_handling: impl FnOnce(ErrorCode) -> ErrorCode,
    ) -> Result<Info> {
        let (done, collected) = self.sql.execute_sql(qb.get(), Box::<CollectDelegate>::default());
        if let Err(error) = done {
            let error = error_handling(error);
            return Err(match error.error {
                ER_X_DOCUMENT_DOESNT_MATCH_EXPECTED_SCHEMA => self.detailed_validation_error(error)?,
                _ => error,
            });
        }
        let info = collected.info;
        if info.num_warnings > 0 && self.shared.notices.is_enabled(NoticeType::Warning) {
            self.send_warnings(client, false);
        }
        if !info.message.is_empty() {
            client.proto().send_notice_txt_message(&info.message);
        }
        Ok(info)
    }

    /// `get_detailed_validation_error`
    pub fn detailed_validation_error(&mut self, mut error: ErrorCode) -> Result<ErrorCode> {
        self.sql
            .query(b"GET DIAGNOSTICS CONDITION 1 @$internal_validation_error_message = MESSAGE_TEXT;")?;
        let told = self.sql.query(b"SELECT @$internal_validation_error_message")?;
        if let Some([FieldValue::String(text)]) = told.rows.first().map(|row| &row[..]) {
            error.message.extend_from_slice(text);
        }
        Ok(error)
    }

    /// `Document_id_aggregator::configue`
    pub fn configure_document_ids(&mut self) {
        let prefix = session::GLOBAL.mysqlx_document_id_unique_prefix.get() as u16;
        let variables = &self.sql.thd().variables;
        let variables = IdVariables {
            prefix,
            offset: variables.auto_increment_offset as u16,
            increment: variables.auto_increment_increment as u16,
        };
        let mut ids = self.shared.document_ids.lock();
        ids.ids.clear();
        ids.variables = variables;
        ids.is_kept = true;
    }

    fn crud_insert(&mut self, client: &mut Client, mut qb: QueryStringBuilder, insert: &Insert) -> Result {
        self.configure_document_ids();
        client.proto().count(|s| &s.crud_insert, 1);
        let is_table = document_model_is_table(insert.data_model);
        let server = client.server.clone();
        let shared = self.shared.clone();
        Generator::new(&mut qb, &insert.args, &insert.collection, is_table).insert(
            insert,
            &mut DocumentIds {
                generator: &server.document_ids.read(),
                made: &mut shared.document_ids.lock(),
            },
        )?;
        let info = self.run_crud(client, &qb, |error| match error.error {
            _ if is_table => error,
            ER_BAD_NULL_ERROR => missing_field(),
            ER_BAD_FIELD_ERROR => {
                let text = [
                    b"Table '",
                    &insert.collection.name[..],
                    b"' is not a document collection",
                ]
                .concat();
                ErrorCode::new(ER_X_DOC_REQUIRED_FIELD_MISSING, text)
            }
            ER_DUP_ENTRY | ER_X_BAD_UPSERT_DATA => ErrorCode::new(
                ER_X_DUPLICATE_ENTRY,
                "Document contains a field value that is not unique but required to be",
            ),
            ER_CHECK_CONSTRAINT_VIOLATED => wrong_document(),
            _ => error,
        });
        let ids = {
            let mut made = shared.document_ids.lock();
            made.is_kept = false;
            std::mem::take(&mut made.ids)
        };
        let info = info?;
        let proto = client.proto();
        proto.send_notice_rows_affected(info.affected_rows);
        if !is_table {
            proto.send_notice_generated_document_ids(&ids);
        } else if info.last_insert_id > 0 {
            proto.send_notice_last_insert_id(info.last_insert_id);
        }
        proto.send_exec_ok();
        Ok(())
    }

    fn crud_find(&mut self, client: &mut Client, mut qb: QueryStringBuilder, find: &Find) -> Result {
        client.proto().count(|s| &s.crud_find, 1);
        let is_table = document_model_is_table(find.data_model);
        Generator::new(&mut qb, &find.args, &find.collection, is_table).find(find)?;
        let delegate = StreamingDelegate::new(Kind::Crud, client.take_encoder(), false);
        let (done, delegate) = self.sql.execute_sql(qb.get(), Box::new(delegate));
        self.finish(client, *delegate);
        done.map_err(|error| {
            if is_table || error.error != ER_BAD_FIELD_ERROR {
                return error;
            }
            let message = &error.message[..];
            if before(message, b"having clause").is_some() {
                let text = "Invalid expression in grouping criteria";
                return ErrorCode::new(ER_X_EXPR_BAD_VALUE, text);
            }
            let found = [
                (&b"where clause"[..], &b"selection criteria"[..]),
                (b"field list", b"collection"),
            ];
            let found = found
                .iter()
                .find_map(|(words, own)| Some([before(message, words)?, own].concat()));
            found.map_or(error.clone(), |text| {
                ErrorCode::new(ER_X_DOC_REQUIRED_FIELD_MISSING, text)
            })
        })
    }
}

fn missing_field() -> ErrorCode {
    ErrorCode::new(ER_X_DOC_ID_MISSING, "Document is missing a required field")
}

/// The details are added when the session has told them.
pub fn wrong_document() -> ErrorCode {
    let text = "Document is not valid according to the schema assigned to collection. ";
    ErrorCode::new(ER_X_DOCUMENT_DOESNT_MATCH_EXPECTED_SCHEMA, text)
}
