// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/auth/sql_authentication.cc, sql/auth/sha2_password.cc, sql/sql_connect.cc
// (thd_init_client_charset).

//! The handshake, the login by `caching_sha2_password` and `sha256_password`, and what an account needs besides its password. Missing: the login
//! by other plugins, further factors, proxy users, resources of an account.

use crate::Server;
use crate::connection::default_zlib;
use crate::crypt_genhash::sha256;
use crate::sha2_password::*;
use auth::{AclUser, acl_read};
use error_log::{INFORMATION_LEVEL, WARNING_LEVEL, log_err};
use errors::*;
use protocol::mysql_com::*;
use protocol::{CompressContext, CompressionAlgorithm, Protocol, VioType};
use session::charset::CollationId;
use session::security_ctx::SUPER_ACL;
use session::services::notify_connection;
use session::status_vars::GLOBAL_STATUS;
use session::system_variables::global_system_variables;
use session::{EnumServerCommand as Com, GLOBAL, Reported, SERVER_STATUS_AUTOCOMMIT, Thd};
use sql::query_logger::general_log_print;
use strings::{copy_and_convert, my_charset_utf8mb3_general_ci as system_charset_info};

const FAST_AUTH_SUCCESS: u8 = 3;
const PERFORM_FULL_AUTHENTICATION: u8 = 4;

/// `Validate_scramble`: the client sent XOR(SHA256(password), SHA256(SHA256(SHA256(password)), scramble)).
fn validate_scramble(reply: &Digest, stored: &Digest, scramble: &[u8]) -> bool {
    let mask = sha256(&[stored, scramble]);
    let mut stage1 = *reply;
    stage1.iter_mut().zip(mask).for_each(|(a, b)| *a ^= b);
    sha256(&[&stage1]) == *stored
}

/// How a handshake fails: with the error already reported, or refused (`login_failed_error`).
enum Failed {
    Reported(Reported),
    Denied { password_used: bool },
}

impl From<Reported> for Failed {
    fn from(r: Reported) -> Failed {
        Failed::Reported(r)
    }
}

struct Handshake<'a> {
    thd: &'a mut Thd,
    protocol: &'a mut Protocol,
    /// Nobody, until the packet has named one
    user: Option<Vec<u8>>,
    db: Vec<u8>,
    compress: Option<CompressContext>,
}

/// `acl_authenticate`: the session gets its account and database, or an error. Ends with the compression to be used from then on; the
/// caller sends the OK packet before. `change_user` is the packet of COM_CHANGE_USER, without which a new client greets.
pub fn acl_authenticate(
    thd: &mut Thd,
    protocol: &mut Protocol,
    server: &Server,
    change_user: Option<&[u8]>,
) -> Result<Option<CompressContext>, Reported> {
    let result = acl_authenticate_inner(thd, protocol, server, change_user);
    let status = match result {
        Ok(_) => 0,
        Err(_) => thd.da().error().map_or(ER_ACCESS_DENIED_ERROR, |e| e.mysql_errno),
    };
    notify_connection(thd, status);
    result
}

fn acl_authenticate_inner(
    thd: &mut Thd,
    protocol: &mut Protocol,
    server: &Server,
    change_user: Option<&[u8]>,
) -> Result<Option<CompressContext>, Reported> {
    let mut handshake = Handshake {
        thd,
        protocol,
        user: None,
        db: Vec::new(),
        compress: None,
    };
    let account = match change_user {
        Some(packet) => handshake.authenticate_again(packet),
        None => handshake.authenticate(),
    };
    let Handshake { user, db, compress, .. } = handshake;
    if let Some(user) = user {
        thd.security_ctx.user = user;
        let command = if change_user.is_some() {
            Com::ChangeUser
        } else {
            Com::Connect
        };
        acl_log_connect(thd, protocol, &db, command);
    }
    let account = match account {
        Ok(account) => account,
        Err(failed) => {
            // `server_mpvio_update_thd`: others see who it was while the login is delayed.
            thd.publish_security_ctx();
            set_thread_account(thd);
            return Err(match failed {
                Failed::Reported(r) => r,
                Failed::Denied { password_used } => login_failed_error(thd, password_used),
            });
        }
    };
    enter_account(thd, protocol, account.as_ref())?;
    if change_user.is_none() {
        check_restrictions_for_com_connect_command(thd)?;
    }
    if !db.is_empty() {
        server.dispatcher.init_db(thd, &db)?;
    }
    thd.da().reset_status();
    thd.my_ok(0, 0, b"");
    Ok(compress)
}

/// `check_restrictions_for_com_connect_command`
fn check_restrictions_for_com_connect_command(thd: &mut Thd) -> Result<(), Reported> {
    let ctx = &thd.security_ctx;
    let service = ctx.has_global_grant("SERVICE_CONNECTION_ADMIN");
    if thd.is_admin_connection && !service {
        return Err(thd.my_error(ER_SPECIFIC_ACCESS_DENIED_ERROR, &["SERVICE_CONNECTION_ADMIN".into()]));
    }
    let admin = service || ctx.check_access(SUPER_ACL) || ctx.has_global_grant("CONNECTION_ADMIN");
    if !admin && GLOBAL_STATUS.connection_count.get() > GLOBAL.max_connections.get() {
        GLOBAL_STATUS.connection_errors_max_connection.add(1);
        return Err(thd.my_error(ER_CON_COUNT_ERROR, &[]));
    }
    Ok(())
}

/// `acl_log_connect`
fn acl_log_connect(thd: &mut Thd, protocol: &Protocol, db: &[u8], command: Com) {
    let transport = protocol.net.vio().map_or("", |v| v.vio_type().name());
    general_log_print(thd, command, |thd| {
        let ctx = &thd.security_ctx;
        let using = [b" using ", transport.as_bytes()].concat();
        [&ctx.user[..], b"@", ctx.host_or_ip(), b" on ", db, &using].concat()
    });
}

/// `login_failed_error`
fn login_failed_error(thd: &mut Thd, password_used: bool) -> Reported {
    let ctx = &thd.security_ctx;
    let (user, host) = (ctx.user.clone(), ctx.host_or_ip().to_vec());
    let used = text_in(if password_used { ER_YES } else { ER_NO }, thd.message_language);
    let args = [(&user).into(), (&host).into(), used.into()];
    log_err!(
        INFORMATION_LEVEL,
        ER_ACCESS_DENIED_ERROR_WITH_PASSWORD,
        &text(&user),
        &text(&host),
        used
    );
    general_log_print(thd, Com::Connect, |_| {
        let used = text_in(if password_used { ER_YES } else { ER_NO }, "eng");
        session::message(
            ER_ACCESS_DENIED_ERROR,
            "eng",
            &[(&user).into(), (&host).into(), used.into()],
        )
    });
    thd.my_error(ER_ACCESS_DENIED_ERROR, &args)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// `check_password_lifetime`
fn is_password_too_old(thd: &mut Thd, user: &AclUser) -> bool {
    let days = user
        .password_lifetime
        .map_or(GLOBAL.default_password_lifetime.get(), u32::from);
    let Some(changed) = user.password_last_changed.filter(|_| days != 0) else {
        return false;
    };
    let now = thd.time_zone().gmt_sec_to_TIME(thd.query_start_in_secs());
    let day = |t: &mysys::my_time::MysqlTime| mysys::my_time::calc_daynr(t.year, t.month, t.day);
    day(&now) - day(&changed) >= i64::from(days)
}

/// What `setup_actors` says of the session
fn set_thread_account(thd: &Thd) {
    if let Some(thread) = psi::current_thread() {
        let ctx = &thd.security_ctx;
        thread.set_account(Some(&ctx.user), Some(ctx.host_or_ip()));
    }
}

/// The second half of `acl_authenticate`: the session gets the privileges and roles of the account, unless something is against it.
/// Without accounts (`--skip-grant-tables`) everybody may do everything.
fn enter_account(thd: &mut Thd, protocol: &Protocol, account: Option<&AclUser>) -> Result<(), Reported> {
    let (Some(user), Some(acl)) = (account, acl_read()) else {
        thd.security_ctx.skip_grants = true;
        thd.security_ctx.master_access = session::auth_acls::ALL_ACCESS;
        thd.publish_security_ctx();
        set_thread_account(thd);
        return Ok(());
    };
    let ctx = &mut thd.security_ctx;
    let id = user.id();
    (ctx.priv_user, ctx.priv_host) = (id.user.clone(), id.host.clone());
    acl.enter_account(ctx, user);
    let mut roles = Vec::new();
    if GLOBAL.activate_all_roles_on_login.get() {
        roles.extend(acl.roles.of(&id).map(|(role, _)| role.clone()));
        roles.extend(acl.mandatory_roles());
    } else {
        if GLOBAL.activate_mandatory_roles.get() {
            roles.extend(acl.mandatory_roles());
        }
        for role in acl.roles.default_roles(&id) {
            if acl.is_granted_role(&id, &role) {
                roles.push(role);
            } else {
                let names = [text(&role.auth_str()), text(&id.auth_str())];
                log_err!(WARNING_LEVEL, ER_AUTH_CANT_ACTIVATE_ROLE, &names[0], &names[1]);
            }
        }
    }
    for role in roles {
        if !ctx.active_roles.contains(&role) {
            ctx.active_roles.push(role);
        }
    }
    auth::checkout_access_maps(&acl, ctx);
    drop(acl);
    let admin = ctx.check_access(SUPER_ACL) || ctx.has_global_grant("CONNECTION_ADMIN");
    let host = ctx.host_or_ip().to_vec();
    thd.publish_security_ctx();
    set_thread_account(thd);
    if GLOBAL.offline_mode.get() && !admin {
        return Err(thd.my_error(ER_SERVER_OFFLINE_MODE, &[]));
    }
    if !has_required_ssl(thd, &user.require) {
        let password_used = thd.security_ctx.password_used;
        return Err(login_failed_error(thd, password_used));
    }
    if user.account_locked {
        GLOBAL_STATUS.locked_account_connection_count.add(1);
        let args = [(&id.user).into(), (&host).into()];
        log_err!(
            INFORMATION_LEVEL,
            ER_ACCESS_DENIED_FOR_USER_ACCOUNT_LOCKED,
            &text(&id.user),
            &text(&host)
        );
        return Err(thd.my_error(ER_ACCOUNT_HAS_BEEN_LOCKED, &args));
    }
    let transport = protocol.net.vio().map(|v| v.vio_type());
    if GLOBAL.require_secure_transport.get() && !matches!(transport, Some(VioType::Socket | VioType::Ssl)) {
        return Err(thd.my_error(ER_SECURE_TRANSPORT_REQUIRED, &[]));
    }
    let expired = user.password_expired || is_password_too_old(thd, user);
    let can_handle = protocol.has_client_capability(CLIENT_CAN_HANDLE_EXPIRED_PASSWORDS);
    if expired && !can_handle && GLOBAL.disconnect_on_expired_password.get() {
        general_log_print(thd, Com::Connect, |_| {
            session::message(ER_MUST_CHANGE_PASSWORD_LOGIN, "eng", &[])
        });
        return Err(thd.my_error(ER_MUST_CHANGE_PASSWORD_LOGIN, &[]));
    }
    thd.security_ctx.password_expired = expired;
    Ok(())
}

/// `acl_check_ssl`
fn has_required_ssl(thd: &Thd, require: &auth::Require) -> bool {
    let ssl = thd.shared.ssl();
    let peer = ssl.as_ref().and_then(|ssl| ssl.peer.as_ref());
    match require {
        auth::Require::None => true,
        auth::Require::Ssl => ssl.is_some(),
        auth::Require::X509 => peer.is_some(),
        auth::Require::Specified {
            cipher,
            issuer,
            subject,
        } => {
            let is = |wanted: &[u8], got: Option<&String>| {
                wanted.is_empty() || got.is_some_and(|got| got.as_bytes() == wanted)
            };
            peer.is_some()
                && is(cipher, ssl.as_ref().map(|ssl| &ssl.cipher))
                && is(issuer, peer.map(|peer| &peer.0))
                && is(subject, peer.map(|peer| &peer.1))
        }
    }
}

impl Handshake<'_> {
    /// The client has asked for TLS with the start of its packet; the whole one comes inside.
    fn start_tls(&mut self, packet: Vec<u8>) -> Result<Vec<u8>, Failed> {
        let asks = packet
            .get(..2)
            .is_some_and(|short| u32::from(u16::from_le_bytes([short[0], short[1]])) & CLIENT_SSL != 0);
        if !asks {
            return Ok(packet);
        }
        let (Some(channel), Some(vio)) = (tls::channel_of(self.thd.is_admin_connection), self.protocol.net.end())
        else {
            return Err(self.handshake_error());
        };
        let Ok(vio) = tls::accept(vio, &channel) else {
            return Err(self.handshake_error());
        };
        self.thd.shared.data().ssl = Some(vio.info());
        self.protocol.net.set_vio(Box::new(vio));
        self.read()
    }

    fn transport(&self) -> Option<VioType> {
        self.protocol.net.vio().map(|vio| vio.vio_type())
    }

    /// A password that comes in plain text if the transport is secure, and with the key of the server if not.
    fn read_password(
        &mut self,
        is_secure: bool,
        mut answer: Vec<u8>,
        scramble: &[u8],
        keys: Option<&tls::RsaKeys>,
        asks_for_key: u8,
    ) -> Result<Option<Vec<u8>>, Failed> {
        if !is_secure {
            let Some(keys) = keys else {
                return Ok(None);
            };
            if answer == [asks_for_key] {
                self.write(&[&[1], &keys.public_pem[..]].concat())?;
                answer = self.read()?;
            }
            let Some(text) = keys.decrypt(&answer, scramble) else {
                return Ok(None);
            };
            answer = text;
        }
        if answer.pop_if(|last| *last == 0).is_none() {
            return Ok(None);
        }
        Ok(Some(answer))
    }

    /// `sha256_password_authenticate`
    fn prove_sha256_password(&mut self, account: &AclUser, scramble: &[u8]) -> Result<(), Failed> {
        const ASKS_FOR_KEY: u8 = 1;
        warn_of_sha256_password();
        let request = [&[254], SHA256_PASSWORD.as_bytes(), b"\0", scramble, b"\0"].concat();
        self.write(&request)?;
        let answer = self.read()?;
        let is_empty = matches!(answer[..], [] | [0]);
        self.thd.security_ctx.password_used = !is_empty;
        let denied = Failed::Denied {
            password_used: !is_empty,
        };
        if is_empty {
            return if account.auth_string.is_empty() {
                Ok(())
            } else {
                Err(denied)
            };
        }
        // `my_vio_is_encrypted`: a socket is not, and the client sends the password there as over TCP.
        let is_encrypted = self.transport() == Some(VioType::Ssl);
        let keys = tls::sha256_rsa_keys();
        let Some(password) = self.read_password(is_encrypted, answer, scramble, keys, ASKS_FOR_KEY)? else {
            return Err(denied);
        };
        let both = [&account.auth_string, &account.second_auth_string];
        let fits = both.iter().any(|text| !text.is_empty() && sha256_fits(text, &password));
        if fits { Ok(()) } else { Err(denied) }
    }

    fn handshake_error(&mut self) -> Failed {
        self.thd.my_error(ER_HANDSHAKE_ERROR, &[]).into()
    }

    fn unknown_command(&mut self) -> Failed {
        self.thd.my_error(ER_UNKNOWN_COM_ERROR, &[]).into()
    }

    fn client_is_too_old(&mut self) -> Failed {
        general_log_print(self.thd, Com::Connect, |_| {
            session::message(ER_NOT_SUPPORTED_AUTH_MODE, "eng", &[])
        });
        self.thd.my_error(ER_NOT_SUPPORTED_AUTH_MODE, &[]).into()
    }

    /// `do_auth_once`: who the client is. `Ok(None)` without accounts.
    fn authenticate(&mut self) -> Result<Option<AclUser>, Failed> {
        let Ok(scramble) = generate_user_salt() else {
            return Err(self.handshake_error());
        };
        self.send_server_handshake_packet(&scramble)?;
        let packet = self.read()?;
        let packet = self.start_tls(packet)?;
        let offered = self.parse_client_handshake_packet(&packet)?;
        let account = self.find_user();
        let reply = match offered {
            Some(reply) => reply,
            None => self.ask_for_plugin_of(account.as_ref(), &scramble)?,
        };
        self.thd.security_ctx.password_used = !matches!(reply[..], [] | [0]);
        if !auth::is_initialized() {
            return Ok(None);
        }
        self.judge(account, &reply, &scramble)
    }

    /// `acl_authenticate(COM_CHANGE_USER)`. What the client made of its password for an older scramble is never looked at: it is asked anew.
    fn authenticate_again(&mut self, packet: &[u8]) -> Result<Option<AclUser>, Failed> {
        let mut p = PacketReader::new(packet);
        let mut names = || {
            let user = p.c_string()?;
            let n = p.u8()?;
            p.bytes(n.into())?;
            Some((user, p.c_string()?))
        };
        let Some((user, db)) = names() else {
            return Err(self.unknown_command());
        };
        if let Some(charset) = p.u16() {
            self.thd_init_client_charset(charset)?;
        }
        self.user = Some(self.user_in_utf8(user));
        self.db = db[..db.len().min(NAME_LEN)].to_vec();
        if !auth::is_initialized() {
            return Ok(None);
        }
        let account = self.find_user();
        if !self.protocol.has_client_capability(CLIENT_PLUGIN_AUTH) {
            return Err(self.client_is_too_old());
        }
        if p.c_string().is_none() {
            return Err(self.unknown_command());
        }
        if self.protocol.has_client_capability(CLIENT_CONNECT_ATTRS) {
            let attributes = p.string().filter(|a| a.len() <= 65535);
            let attributes = attributes.ok_or(Failed::Denied { password_used: false })?;
            self.set_connection_attributes(attributes);
        }
        let Ok(scramble) = generate_user_salt() else {
            return Err(self.handshake_error());
        };
        let reply = self.ask_for_plugin_of(account.as_ref(), &scramble)?;
        self.thd.security_ctx.password_used = !matches!(reply[..], [] | [0]);
        self.judge(account, &reply, &scramble)
    }

    /// `find_mpvio_user`
    fn find_user(&self) -> Option<AclUser> {
        let (user, ctx) = (self.user.as_deref().unwrap_or_default(), &self.thd.security_ctx);
        acl_read().and_then(|acl| acl.find_user_for(user, &ctx.host, &ctx.ip).cloned())
    }

    /// Whether the client is who it says, and may try at all
    fn judge(&mut self, account: Option<AclUser>, reply: &[u8], scramble: &[u8]) -> Result<Option<AclUser>, Failed> {
        let password_used = self.thd.security_ctx.password_used;
        // `assign_priv_user_host`: who listens to failed logins wants to know the account.
        if let Some(account) = &account {
            let id = account.id();
            (self.thd.security_ctx.priv_user, self.thd.security_ctx.priv_host) = (id.user, id.host);
        }
        let proved = self.prove_password(account.as_ref(), reply, scramble);
        if let Err(Failed::Reported(r)) = proved {
            return Err(Failed::Reported(r));
        }
        if let Some(account) = &account {
            self.check_and_update_password_lock_state(account, proved.is_ok())?;
        }
        proved?;
        account.map(Some).ok_or(Failed::Denied { password_used })
    }

    /// `check_and_update_password_lock_state`
    fn check_and_update_password_lock_state(&mut self, account: &AclUser, good: bool) -> Result<(), Failed> {
        if !account.password_locked_state.is_active() {
            return Ok(());
        }
        let now = self.thd.time_zone().gmt_sec_to_TIME(self.thd.query_start_in_secs());
        let today = mysys::my_time::calc_daynr(now.year, now.month, now.day);
        let id = account.id();
        let mut acl = auth::acl_write();
        let Some(user) = acl.find_user_mut(&id) else {
            return Ok(());
        };
        let left = user.password_locked_state.update(good, today);
        let state = user.password_locked_state;
        drop(acl);
        let Some(left) = left else { return Ok(()) };
        let days = |n: i64| if n > 0 { n.to_string() } else { "unlimited".into() };
        let (host, of) = (
            self.thd.security_ctx.host_or_ip().to_vec(),
            days(state.password_lock_time_days.into()),
        );
        let left = days(left);
        let attempts = state.failed_login_attempts;
        let code = ER_ACCESS_DENIED_FOR_USER_ACCOUNT_BLOCKED_BY_PASSWORD_LOCK;
        log_err!(
            INFORMATION_LEVEL,
            code,
            &text(&id.user),
            &text(&host),
            &of,
            &left,
            attempts
        );
        let args = [
            (&id.user).into(),
            (&host).into(),
            (&of).into(),
            (&left).into(),
            attempts.into(),
        ];
        let code = ER_USER_ACCESS_DENIED_FOR_USER_ACCOUNT_BLOCKED_BY_PASSWORD_LOCK;
        Err(self.thd.my_error(code, &args).into())
    }

    /// `caching_sha2_password_authenticate`. An unknown user goes the same way as a known one, so that nobody learns which it is.
    fn prove_password(&mut self, account: Option<&AclUser>, reply: &[u8], scramble: &[u8]) -> Result<(), Failed> {
        let password_used = self.thd.security_ctx.password_used;
        let denied = Failed::Denied { password_used };
        if let Some(account) = account
            && account.plugin == SHA256_PASSWORD.as_bytes()
        {
            return self.prove_sha256_password(account, scramble);
        }
        if let Some(account) = account
            && account.plugin != CACHING_SHA2.as_bytes()
        {
            let args = [(&account.plugin).into()];
            return Err(self.thd.my_error(ER_PLUGIN_IS_NOT_LOADED, &args).into());
        }
        if !password_used {
            let is_empty = account.is_some_and(|a| a.auth_string.is_empty());
            return if is_empty { Ok(()) } else { Err(denied) };
        }
        let Ok(reply) = Digest::try_from(reply) else {
            return Err(denied);
        };
        let key = account.map(|a| hash_key(&a.user, a.host.name()));
        let stored = key.as_ref().map_or([None; 2], |key| cached(key));
        if stored.iter().flatten().any(|s| validate_scramble(&reply, s, scramble)) {
            return self.write(&[1, FAST_AUTH_SUCCESS]);
        }
        self.write(&[1, PERFORM_FULL_AUTHENTICATION])?;
        let answer = self.read()?;
        const ASKS_FOR_KEY: u8 = 2;
        let is_secure = matches!(self.transport(), Some(VioType::Socket | VioType::Ssl));
        let keys = tls::caching_sha2_rsa_keys();
        let Some(password) = self.read_password(is_secure, answer, scramble, keys, ASKS_FOR_KEY)? else {
            return Err(denied);
        };
        let password = &password[..];
        let both = account.map_or([&b""[..]; 2], |a| [&a.auth_string, &a.second_auth_string]);
        let fits = |i: &usize| !both[*i].is_empty() && password_fits(both[*i], password);
        let (Some(which), Some(key)) = ((0..2).find(fits), key) else {
            return Err(denied);
        };
        remember(key, which, password);
        Ok(())
    }

    fn write(&mut self, packet: &[u8]) -> Result<(), Failed> {
        let done = self.protocol.net.write(packet).and_then(|()| self.protocol.net.flush());
        done.map_err(|e| Failed::Reported(e.report(self.thd)))
    }

    fn read(&mut self) -> Result<Vec<u8>, Failed> {
        self.protocol
            .net
            .read()
            .map_err(|e| Failed::Reported(e.report(self.thd)))
    }

    /// `send_server_handshake_packet`
    fn send_server_handshake_packet(&mut self, scramble: &[u8; SCRAMBLE_LENGTH]) -> Result<(), Failed> {
        let mut capabilities = CLIENT_BASIC_FLAGS;
        for name in self.server_compression() {
            match name.as_str() {
                "zlib" => capabilities |= CLIENT_COMPRESS,
                "zstd" => capabilities |= CLIENT_ZSTD_COMPRESSION_ALGORITHM,
                _ => {}
            }
        }
        if tls::channel_of(self.thd.is_admin_connection).is_some() {
            capabilities |= CLIENT_SSL | CLIENT_SSL_VERIFY_SERVER_CERT;
        }
        self.protocol.set_client_capabilities(capabilities);
        let mut packet = vec![PROTOCOL_VERSION];
        packet.extend_from_slice(&GLOBAL.version.get().unwrap_or(session::Str::Static("")));
        packet.push(0);
        packet.extend_from_slice(&self.thd.shared.thread_id.to_le_bytes());
        packet.extend_from_slice(&scramble[..AUTH_PLUGIN_DATA_PART_1_LENGTH]);
        packet.push(0);
        packet.extend_from_slice(&(capabilities as u16).to_le_bytes());
        packet.push(global_system_variables().collation_server.0 as u8);
        packet.extend_from_slice(&(SERVER_STATUS_AUTOCOMMIT as u16).to_le_bytes());
        packet.extend_from_slice(&((capabilities >> 16) as u16).to_le_bytes());
        packet.push(SCRAMBLE_LENGTH as u8 + 1);
        packet.extend_from_slice(&[0; 10]);
        packet.extend_from_slice(&scramble[AUTH_PLUGIN_DATA_PART_1_LENGTH..]);
        packet.push(0);
        packet.extend_from_slice(CACHING_SHA2.as_bytes());
        packet.push(0);
        self.write(&packet)
    }

    /// `parse_compression_algorithms_list(opt_protocol_compression_algorithms)`
    fn server_compression(&self) -> Vec<String> {
        let list = GLOBAL.protocol_compression_algorithms.get();
        let list = String::from_utf8_lossy(list.as_deref().unwrap_or(b"")).to_ascii_lowercase();
        list.split(',').map(|n| n.trim().to_string()).collect()
    }

    /// `parse_client_handshake_packet`: user, database, attributes, compression; returns the plugin's answer, or `None` of a client that began
    /// with another plugin.
    fn parse_client_handshake_packet(&mut self, packet: &[u8]) -> Result<Option<Vec<u8>>, Failed> {
        let Some((charset, reply, plugin, level)) = self.take_apart(packet) else {
            return Err(self.handshake_error());
        };
        self.thd_init_client_charset(charset)?;
        self.user = self.user.take().map(|user| self.user_in_utf8(&user));
        self.pick_compression(level)?;
        if !self.protocol.has_client_capability(CLIENT_PLUGIN_AUTH) {
            return Err(self.client_is_too_old());
        }
        let fits = plugin.eq_ignore_ascii_case(CACHING_SHA2.as_bytes());
        Ok(fits.then_some(reply))
    }

    /// The name of a user is in the character set of the client.
    fn user_in_utf8(&self, user: &[u8]) -> Vec<u8> {
        let client = self.thd.variables.character_set_client.get();
        let mut utf8 = Vec::new();
        copy_and_convert(
            &mut utf8,
            system_charset_info,
            user,
            client.unwrap_or(system_charset_info),
        );
        utf8.truncate(USERNAME_LENGTH);
        utf8
    }

    /// `send_plugin_request_packet`, and the answer
    fn ask_for_plugin_of(&mut self, account: Option<&AclUser>, scramble: &[u8]) -> Result<Vec<u8>, Failed> {
        // `prove_password` asks those of the other plugins, or refuses them.
        if account.is_some_and(|a| a.plugin != CACHING_SHA2.as_bytes()) {
            return Ok(Vec::new());
        }
        let request = [&[254], CACHING_SHA2.as_bytes(), b"\0", scramble, b"\0"].concat();
        self.write(&request)?;
        self.read()
    }

    #[allow(clippy::type_complexity)]
    fn take_apart(&mut self, packet: &[u8]) -> Option<(u16, Vec<u8>, Vec<u8>, Option<u8>)> {
        let mut p = PacketReader::new(packet);
        let short = p.u16()?;
        // A client from before 4.1 has no plugins, and none of MySQL's own is that old.
        if u32::from(short) & CLIENT_PROTOCOL_41 == 0 {
            return None;
        }
        let capabilities = u32::from(p.u16()?) << 16 | u32::from(short);
        let offered = self.protocol.get_client_capabilities();
        self.protocol.set_client_capabilities(capabilities);
        // The largest packet of the client, which nobody asks for.
        p.u32()?;
        let charset = p.u8()?;
        p.bytes(23)?;
        let user = p.c_string()?;
        self.user = Some(match user {
            [b'\'', inner @ .., b'\''] => inner.to_vec(),
            _ => user.to_vec(),
        });
        let reply = if capabilities & CLIENT_PLUGIN_AUTH_LENENC_CLIENT_DATA != 0 {
            p.string()?
        } else {
            let n = p.u8()?;
            p.bytes(n.into())?
        };
        if capabilities & CLIENT_CONNECT_WITH_DB != 0 {
            self.db = p.c_string()?.to_vec();
            self.db.truncate(NAME_LEN);
        }
        let plugin = p.c_string().unwrap_or(b"").to_vec();
        if capabilities & CLIENT_CONNECT_ATTRS != 0 {
            let attributes = p.string().filter(|a| a.len() <= 65535)?;
            self.set_connection_attributes(attributes);
        }
        // The compression that both can.
        let both = capabilities & offered;
        let level = match () {
            () if both & CLIENT_COMPRESS != 0 => {
                self.compress = Some(default_zlib());
                None
            }
            () if both & CLIENT_ZSTD_COMPRESSION_ALGORITHM != 0 => Some(p.u8()?),
            () => None,
        };
        Some((charset.into(), reply.to_vec(), plugin, level))
    }

    /// `read_client_connect_attrs`
    fn set_connection_attributes(&mut self, attributes: &[u8]) {
        self.thd.connection_attributes = attributes.to_vec();
        if let Some(thread) = psi::current_thread() {
            let max = usize::try_from(GLOBAL.performance_schema_session_connect_attrs_size.get()).unwrap_or(512);
            let attributes = attributes[..attributes.len().min(max)].to_vec();
            *thread.connect_attrs.lock() = (attributes, self.thd.variables.character_set_client.0.into());
        }
    }

    fn pick_compression(&mut self, zstd_level: Option<u8>) -> Result<(), Failed> {
        if let Some(level) = zstd_level {
            if !(1..=22).contains(&level) {
                let args = ["zstd".into()];
                return Err(self.thd.my_error(ER_WRONG_COMPRESSION_LEVEL_CLIENT, &args).into());
            }
            self.compress = Some(CompressContext {
                algorithm: CompressionAlgorithm::Zstd,
                level: level.into(),
            });
        }
        let list = self.server_compression();
        let optional = list.iter().any(|n| n == "uncompressed" || n.is_empty());
        if self.compress.is_none() && !optional {
            let args = ["uncompressed".into()];
            return Err(self.thd.my_error(ER_WRONG_COMPRESSION_ALGORITHM_CLIENT, &args).into());
        }
        Ok(())
    }

    /// `thd_init_client_charset`
    fn thd_init_client_charset(&mut self, number: u16) -> Result<(), Failed> {
        let vars = global_system_variables();
        let (client, connection, results) = (
            vars.character_set_client,
            vars.collation_connection,
            vars.character_set_results,
        );
        drop(vars);
        let given = CollationId(number);
        let own = given.get().is_none() || given == client;
        let used = if own { client } else { given };
        if let Some(cs) = used.get()
            && cs.mbminlen != 1
        {
            let args = ["character_set_client".into(), cs.csname.into()];
            return Err(self.thd.my_error(ER_WRONG_VALUE_FOR_VAR, &args).into());
        }
        let vars = &mut self.thd.variables;
        vars.character_set_client = used;
        vars.collation_connection = if own { connection } else { given };
        vars.character_set_results = if own { results } else { given };
        Ok(())
    }
}
