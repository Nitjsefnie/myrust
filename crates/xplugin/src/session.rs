// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/session.cc, plugin/x/src/xpl_dispatcher.cc, plugin/x/src/stmt_command_handler.cc.

//! The session of a client: its login, and then a command for each message.

use crate::auth::{Authentication, Response};
use crate::client::{Client, SessionShared, State as ClientState};
use crate::command_delegate::{CollectDelegate, FieldValue};
use crate::expect::ExpectationStack;
use crate::log_plugin;
use crate::messages::*;
use crate::notices::{FrameScope, FrameType, NoticeType, WarningLevel, serialize_warning};
use crate::prepare_command_handler::PreparedStatements;
use crate::sql_data_context::SqlDataContext;
use crate::sql_statement_builder::{self, SQL_NAMESPACE};
use crate::status_variables::GLOBALS;
use crate::streaming_command_delegate::{Kind, StreamingDelegate};
use crate::xpl_error::*;
use error_log::INFORMATION_LEVEL;
use errors::*;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

const MAX_AUTH_ATTEMPTS: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Authenticating,
    Ready,
    Closing,
}

pub struct Session {
    pub shared: Arc<SessionShared>,
    pub sql: SqlDataContext,
    state: State,
    login: Option<Authentication>,
    failed_auth_count: u8,
    was_authenticated: bool,
    expect: ExpectationStack,
    pub statements: PreparedStatements,
}

/// `can_forward_error_code_to_client`
fn can_forward_error_code_to_client(error: u32) -> bool {
    matches!(
        error,
        ER_DBACCESS_DENIED_ERROR
            | ER_MUST_CHANGE_PASSWORD_LOGIN
            | ER_ACCOUNT_HAS_BEEN_LOCKED
            | ER_SECURE_TRANSPORT_REQUIRED
            | ER_SERVER_OFFLINE_MODE
            | ER_SERVER_OFFLINE_MODE_REASON
            | ER_BAD_DB_ERROR
            | ER_AUDIT_API_ABORT
    )
}

impl Session {
    pub fn new(client: &Client) -> Result<Session> {
        let mut sql = SqlDataContext::new(&client.server, client.port)?;
        let shared = sql.thd().shared.clone();
        shared.data().plugin_has_tls = client.shared.ssl().is_some();
        shared.data().is_connected = Some(client.shared.is_connected.clone());
        if let Some(thread) = psi::current_thread() {
            thread.set_processlist_id(Some(shared.thread_id.into()));
        }
        Ok(Session {
            shared: Arc::new(SessionShared::new(shared)),
            sql,
            state: State::Authenticating,
            login: None,
            failed_auth_count: 0,
            was_authenticated: false,
            expect: ExpectationStack::default(),
            statements: PreparedStatements::default(),
        })
    }

    pub fn handle_message(&mut self, client: &mut Client, message_type: u8, message: ClientMessage) {
        match self.state {
            State::Authenticating => self.handle_auth_message(client, message),
            State::Ready => self.handle_ready_message(client, message_type, message),
            State::Closing => {}
        }
    }

    /// `on_close`, with both flags
    fn on_close(&mut self, client: &mut Client, update_old_state: bool) {
        if self.state == State::Closing {
            return;
        }
        if update_old_state {
            self.shared.note_close();
        }
        self.state = State::Closing;
        // `on_server_shutdown` has closed the session already: the client has to get its notice yet.
        if client.shared.state() != ClientState::Closing {
            client.on_session_close();
        }
    }

    // Login

    fn handle_auth_message(&mut self, client: &mut Client, message: ClientMessage) {
        let (mut login, response) = match (self.login.take(), message) {
            (None, ClientMessage::AuthenticateStart(start)) => {
                let login = match Authentication::start(&start.mech_name, client.shared.is_secure()) {
                    Ok(Some(login)) => Ok(login),
                    Ok(None) => {
                        let text = [b"Invalid authentication method ", &start.mech_name[..]].concat();
                        Err(ErrorCode::new(ER_NOT_SUPPORTED_AUTH_MODE, text))
                    }
                    Err(error) => Err(error),
                };
                let mut login = match login {
                    Ok(login) => login,
                    Err(error) => {
                        client.proto().send_error(&error.fatal(), true);
                        return client.on_session_close();
                    }
                };
                let data = start.auth_data.unwrap_or_default();
                let response = login.handle_start(client, self, &data);
                (login, response)
            }
            (Some(mut login), ClientMessage::AuthenticateContinue(answer)) => {
                let response = login.handle_continue(client, self, &answer.auth_data);
                (login, response)
            }
            _ => {
                client.proto().count(|s| &s.errors_unknown_message_type, 1);
                let error = ErrorCode::new(ER_X_BAD_MESSAGE, "Invalid message").fatal();
                client.proto().send_error(&error, true);
                return client.on_session_close();
            }
        };
        match response {
            Response::Succeeded => self.on_auth_success(client),
            Response::Failed(error) => self.on_auth_failure(client, &mut login, error),
            Response::Ongoing(data) => {
                client.proto().send_auth_continue(&data);
                self.login = Some(login);
            }
        }
    }

    fn on_auth_success(&mut self, client: &mut Client) {
        let id = client.shared.id;
        client.proto().send_notice_client_id(id);
        self.state = State::Ready;
        *self.shared.owner.lock() = Some(self.sql.security_ctx().priv_user.clone());
        client.on_session_auth_success();
        client.proto().send_auth_ok(b"");
        self.failed_auth_count = 0;
        GLOBALS.accepted_sessions_count.add(1);
        GLOBALS.sessions_count.add(1);
        self.was_authenticated = true;
    }

    fn on_auth_failure(&mut self, client: &mut Client, login: &mut Authentication, error: ErrorCode) {
        self.failed_auth_count += 1;
        let may_try_again = self.failed_auth_count < MAX_AUTH_ATTEMPTS;
        let error = match can_forward_error_code_to_client(error.error) {
            true => ErrorCode::new(error.error, error.message),
            // `get_authentication_access_denied_error`
            false => {
                let used = if login.was_using_password { ER_YES } else { ER_NO };
                let host = client.shared.host.lock().clone();
                let name = &login.tried_account_name;
                sql_error!(ER_ACCESS_DENIED_ERROR, name, &host, errors::text(used))
            }
        };
        let error = if may_try_again { error } else { error.fatal() };
        client.proto().send_error(&error, true);
        if !may_try_again {
            let id = client.shared.id.to_string();
            // The number of the session, which is always 1
            log_plugin!(INFORMATION_LEVEL, ER_XPLUGIN_MAX_AUTH_ATTEMPTS_REACHED, &id, 1);
            client.on_session_close();
        }
    }

    // Commands

    fn handle_ready_message(&mut self, client: &mut Client, message_type: u8, message: ClientMessage) {
        if self.shared.is_killed() {
            let error = ErrorCode {
                sql_state: *b"70100",
                ..ErrorCode::new(ER_QUERY_INTERRUPTED, "Query execution was interrupted").fatal()
            };
            client.proto().send_result(&error);
            return self.on_close(client, false);
        }
        match &message {
            ClientMessage::ConnectionClose(_) => {
                client.proto().send_ok("bye!");
                return self.on_close(client, true);
            }
            ClientMessage::SessionReset(reset) if reset.keep_open == Some(true) => return self.on_reset(client),
            ClientMessage::SessionClose(_) | ClientMessage::SessionReset(_) => {
                self.state = State::Closing;
                return client.on_session_reset();
            }
            _ => {}
        }
        if let Err(error) = self.execute(client, message_type, message)
            && error.is_fatal
        {
            self.on_close(client, false);
        }
    }

    fn on_reset(&mut self, client: &mut Client) {
        match self.sql.reset() {
            Ok(()) => {
                self.statements.clear();
                self.shared.prepared.lock().clear();
                client.proto().send_ok("");
            }
            Err(error) => {
                client.proto().send_result(&error);
            }
        }
    }

    /// `Dispatcher::execute`
    fn execute(&mut self, client: &mut Client, message_type: u8, message: ClientMessage) -> Result {
        if let Err(error) = self.expect.before_message(message_type) {
            client.proto().send_result(&error);
            return Err(error);
        }
        let done = self.dispatch(client, message);
        if let Err(error) = &done {
            client.proto().send_result(error);
            self.expect.after_failure();
        }
        done
    }

    fn dispatch(&mut self, client: &mut Client, message: ClientMessage) -> Result {
        match message {
            ClientMessage::StmtExecute(message) => self.stmt_execute(client, &message),
            ClientMessage::ExpectOpen(open) => {
                client.proto().count(|s| &s.expect_open, 1);
                self.expect.open(&open)?;
                client.proto().send_ok("");
                Ok(())
            }
            ClientMessage::ExpectClose(_) => {
                client.proto().count(|s| &s.expect_close, 1);
                self.expect.close()?;
                client.proto().send_ok("");
                Ok(())
            }
            ClientMessage::Find(_)
            | ClientMessage::Insert(_)
            | ClientMessage::Update(_)
            | ClientMessage::Delete(_)
            | ClientMessage::CreateView(_)
            | ClientMessage::ModifyView(_)
            | ClientMessage::DropView(_) => self.crud(client, message),
            ClientMessage::Prepare(_)
            | ClientMessage::PrepareExecute(_)
            | ClientMessage::PrepareDeallocate(_)
            | ClientMessage::CursorOpen(_)
            | ClientMessage::CursorFetch(_)
            | ClientMessage::CursorClose(_) => self.prepared(client, message),
            _ => {
                client.proto().count(|s| &s.errors_unknown_message_type, 1);
                Err(ErrorCode::new(ER_UNKNOWN_COM_ERROR, "Unexpected message received"))
            }
        }
    }

    /// `Stmt_command_handler::execute`
    fn stmt_execute(&mut self, client: &mut Client, message: &StmtExecute) -> Result {
        match message.namespace.as_deref() {
            None | Some(SQL_NAMESPACE) => self.sql_stmt_execute(client, message),
            Some(b"mysqlx") => self.admin_stmt_execute(client, message),
            Some(other) => {
                let text = [b"Unknown namespace ", other].concat();
                Err(ErrorCode::new(ER_X_INVALID_NAMESPACE, text))
            }
        }
    }

    fn sql_stmt_execute(&mut self, client: &mut Client, message: &StmtExecute) -> Result {
        client.proto().count(|s| &s.stmt_execute_sql, 1);
        let mut qb = self.sql.query_string_builder();
        sql_statement_builder::build(&mut qb, &message.stmt, &message.args)?;
        let show_warnings = self.shared.notices.is_enabled(NoticeType::Warning);
        let compact = message.compact_metadata.unwrap_or_default();
        let delegate = StreamingDelegate::new(Kind::Stmt, client.take_encoder(), compact);
        let (done, delegate) = self.sql.execute(qb.get(), Box::new(delegate));
        self.finish(client, *delegate);
        if done.is_err() && show_warnings {
            self.send_warnings(client, true);
        }
        done
    }

    /// `on_destruction`: the command has warnings, which are sent before the notices and its end.
    pub fn finish(&mut self, client: &mut Client, mut delegate: StreamingDelegate) {
        if !delegate.is_notice_deferred {
            return client.put_encoder(delegate.into_encoder());
        }
        client.put_encoder(delegate.take_encoder());
        self.send_warnings(client, false);
        delegate.put_encoder(client.take_encoder());
        delegate.send_notices();
        client.put_encoder(delegate.into_encoder());
        client.proto().send_exec_ok();
    }

    /// `notices::send_warnings`. With `skip_single_error` the error that the client gets anyway is left out, if it is the only one and the
    /// last.
    pub fn send_warnings(&mut self, client: &mut Client, skip_single_error: bool) {
        let (_, warnings) = self.sql.execute(b"SHOW WARNINGS", Box::<CollectDelegate>::default());
        let (mut held_back, mut errors) = (None::<Vec<u8>>, 0);
        let proto = client.proto();
        for row in &warnings.rows {
            if let Some(notice) = held_back.take() {
                proto.send_notice(FrameType::Warning, FrameScope::Local, &notice, false);
            }
            let [
                FieldValue::String(level),
                FieldValue::Integer(code, _),
                FieldValue::String(text),
            ] = &row[..]
            else {
                return;
            };
            let level = match &level[..] {
                b"Warning" => WarningLevel::Warning,
                b"Error" => WarningLevel::Error,
                _ => WarningLevel::Note,
            };
            let notice = serialize_warning(level, *code as u32, text);
            if level == WarningLevel::Error {
                errors += 1;
                if skip_single_error && errors == 1 {
                    held_back = Some(notice);
                    continue;
                }
            }
            proto.send_notice(FrameType::Warning, FrameScope::Local, &notice, false);
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.was_authenticated {
            GLOBALS.sessions_count.add(-1);
        }
        if self.failed_auth_count > 0 && !self.was_authenticated {
            GLOBALS.rejected_sessions_count.add(1);
        }
        if self.shared.is_closed.load(Relaxed) {
            GLOBALS.closed_sessions_count.add(1);
        }
        // After a reset the thread serves the next session already.
        if let Some(thread) = psi::current_thread()
            && thread.processlist_id() == Some(self.shared.thd.thread_id.into())
        {
            thread.set_processlist_id(None);
            thread.set_account(None, None);
            thread.set_connect_attrs(b"", 0, 0);
        }
    }
}
