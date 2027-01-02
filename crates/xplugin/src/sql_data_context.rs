// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/sql_data_context.cc.

//! The session of the server behind a client: statements and other commands, and as whom they run.

use crate::auth::Authentication;
use crate::client::Client;
use crate::command_delegate::{CollectDelegate, CommandDelegate};
use crate::log_plugin;
use crate::query_string_builder::QueryStringBuilder;
use crate::server::Server;
use crate::xpl_error::*;
use auth::security_context_lookup;
use error_log::ERROR_LEVEL;
use errors::*;
use protocol::ComData;
use session::{EnumServerCommand as Com, KilledState, MODE_NO_BACKSLASH_ESCAPES, SecurityContext, Thd};
use std::any::Any;
use std::sync::Arc;

/// `MYSQL_SESSION_USER`, `MYSQLXSYS_HOST`: the account that reads `mysql.user`
const MYSQL_SESSION_USER: &[u8] = b"mysql.session";
const MYSQLXSYS_HOST: &[u8] = b"localhost";

pub struct SqlDataContext {
    thd: Option<Thd>,
    server: Arc<Server>,
    pub password_expired: bool,
}

impl SqlDataContext {
    /// `init`
    pub fn new(server: &Arc<Server>, client_port: u16) -> Result<SqlDataContext> {
        let thd = server.service().open(client_port);
        let thd = thd.map_err(|(error, message)| ErrorCode::new(error, message))?;
        Ok(SqlDataContext {
            thd: Some(thd),
            server: server.clone(),
            password_expired: false,
        })
    }

    pub fn thd(&mut self) -> &mut Thd {
        self.thd.as_mut().expect("the session is there until this is dropped")
    }

    /// `has_authenticated_user_a_super_priv`
    pub fn security_ctx(&mut self) -> &SecurityContext {
        &self.thd().security_ctx
    }

    fn is_killed(&mut self) -> bool {
        self.thd().shared.killed() == KilledState::KillConnection
    }

    /// `execute_server_command`
    pub fn run<D: CommandDelegate>(
        &mut self,
        command: Com,
        data: ComData<'_>,
        mut delegate: Box<D>,
    ) -> (Result, Box<D>) {
        let internal_error = || ErrorCode::new(ER_X_SERVICE_ERROR, "Internal error executing command");
        delegate.reset();
        if self.is_killed() {
            return (Err(internal_error()), delegate);
        }
        let server = self.server.clone();
        let (failed, callbacks) = server.service().run_command(self.thd(), command, data, delegate);
        let callbacks: Box<dyn Any> = callbacks;
        let delegate = callbacks.downcast::<D>().expect("the callbacks come back");
        let done = match delegate.info().error.clone() {
            Some(error) if !failed && self.is_killed() => Err(error.fatal()),
            Some(error) => Err(error),
            None if failed => Err(internal_error()),
            None => Ok(()),
        };
        (done, delegate)
    }

    pub fn execute_sql<D: CommandDelegate>(&mut self, sql: &[u8], delegate: Box<D>) -> (Result, Box<D>) {
        let data = ComData::Query {
            query: sql,
            parameters: Vec::new(),
        };
        self.run(Com::Query, data, delegate)
    }

    /// `execute`. A session whose password has expired may do everything again once it has a new one.
    pub fn execute<D: CommandDelegate>(&mut self, sql: &[u8], delegate: Box<D>) -> (Result, Box<D>) {
        let (done, delegate) = self.execute_sql(sql, delegate);
        if done.is_ok() && self.password_expired {
            self.password_expired = self
                .execute_sql(b"select 1", Box::<CollectDelegate>::default())
                .0
                .is_err();
        }
        (done, delegate)
    }

    /// `Sql_data_result::query`
    pub fn query(&mut self, sql: &[u8]) -> Result<Box<CollectDelegate>> {
        let (done, collected) = self.execute(sql, Box::default());
        done.map(|()| collected)
    }

    /// `reset`
    pub fn reset(&mut self) -> Result {
        self.run(
            Com::ResetConnection,
            ComData::Other(b""),
            Box::<CollectDelegate>::default(),
        )
        .0
    }

    /// With the rules of quoting that the session has
    pub fn query_string_builder(&mut self) -> QueryStringBuilder {
        QueryStringBuilder::new(self.thd().variables.sql_mode & MODE_NO_BACKSLASH_ESCAPES != 0)
    }

    /// `switch_to_user`
    fn switch_to_user(&mut self, user: &[u8], host: &[u8], ip: &[u8], db: &[u8]) -> Result {
        let found = security_context_lookup(user, host, ip, Some(db).filter(|db| !db.is_empty()));
        let thd = self.thd();
        let is_found = found.is_some();
        thd.security_ctx = found.unwrap_or_else(|| SecurityContext {
            user: user.to_vec(),
            host: host.to_vec(),
            ip: ip.to_vec(),
            ..SecurityContext::nobody()
        });
        thd.publish_security_ctx();
        if is_found {
            return Ok(());
        }
        let text = [b"Unable to switch context to user ", user].concat();
        Err(ErrorCode::new(ER_X_SERVICE_ERROR, text).fatal())
    }

    /// `authenticate`, `authenticate_internal`
    pub fn authenticate(
        &mut self,
        client: &mut Client,
        login: &Authentication,
        user: &[u8],
        db: &[u8],
        password: &[u8],
    ) -> Result {
        let (hostname, address) = (
            client.hostname.clone().into_bytes(),
            client.address.clone().into_bytes(),
        );
        self.password_expired = false;
        self.thd().set_time();
        self.switch_to_user(user, &hostname, &address, db)
            .map_err(|_| ErrorCode::access_denied())?;
        let account = self.security_ctx().priv_id();
        let is_acl_disabled = self.security_ctx().skip_grants;
        self.switch_to_user(MYSQL_SESSION_USER, MYSQLXSYS_HOST, b"", b"")
            .inspect_err(|_| {
                log_plugin!(ERROR_LEVEL, ER_XPLUGIN_FAILED_TO_SWITCH_CONTEXT, MYSQL_SESSION_USER);
            })?;
        let verified = match is_acl_disabled {
            true => Ok(()),
            false => login.verify_account(client, self, &account.user, &account.host, password),
        };
        let switched = self.switch_to_user(user, &hostname, &address, db);
        match verified {
            Err(error) if error.error == ER_MUST_CHANGE_PASSWORD_LOGIN => {
                self.thd().security_ctx.password_expired = true;
                self.password_expired = true;
                if error.is_fatal && !client.supports_expired_passwords {
                    return Err(error);
                }
            }
            done => done?,
        }
        switched.inspect_err(|_| {
            log_plugin!(ERROR_LEVEL, ER_XPLUGIN_FAILED_TO_SWITCH_CONTEXT, user);
        })?;
        self.thd().security_ctx.password_used = !password.is_empty();
        let entered = match db.is_empty() {
            true => Ok(()),
            false => {
                let data = ComData::InitDb(db);
                self.run(Com::InitDb, data, Box::<CollectDelegate>::default()).0
            }
        };
        if let Some(thread) = psi::current_thread() {
            let ctx = self.security_ctx();
            thread.set_account(Some(&ctx.user), Some(ctx.host_or_ip()));
        }
        entered
    }
}

/// `deinit`
impl Drop for SqlDataContext {
    fn drop(&mut self) {
        if let Some(thd) = self.thd.take() {
            self.server.service().close(thd);
        }
    }
}
