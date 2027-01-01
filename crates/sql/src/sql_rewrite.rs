// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_rewrite.cc, sql/sql_admin.cc (Sql_cmd_clone::rewrite), sql/set_var.cc (set_var_password::print),
// sql/auth/sql_authorization.cc (mysql_grant, what is rewritten).

//! The texts of statements with passwords as others may see them, every account with its host: `<secret>` in place of each password, or its hash for
//! the binary log.

use crate::auth::{account_of, append_account as append_auth_id, append_query_string};
use crate::sql_show::append_identifier;
use auth::AclCaches;
use parser::*;
use session::auth_acls::acl_names;
use session::security_ctx::AuthId;
use session::{GLOBAL, Thd};

/// `Consumer_type`
#[derive(Clone, Copy)]
pub enum Consumer<'a> {
    /// Who looks at statements
    TextLog,
    /// The binary log, when the statement has run and the accounts have the hashes of their passwords
    BinLog(&'a AclCaches),
}
use Consumer::*;

/// `None` for a statement that stays as the client has written it. The binary log asks for those about accounts only.
pub fn rewrite_query(thd: &Thd, statement: &Statement, consumer: Consumer) -> Option<Vec<u8>> {
    match statement {
        Statement::CreateUser(stmt) => Some(rewrite_user(thd, stmt, true, consumer)),
        Statement::AlterUser(stmt) => Some(rewrite_user(thd, stmt, false, consumer)),
        Statement::Grant(stmt) => rewrite_grant(thd, stmt, consumer),
        Statement::Set(set) => match &set.list {
            PtStartOptionValueList::Password(set) => Some(rewrite_set_password(thd, set)),
            _ => None,
        },
        Statement::Prepare {
            prepared_stmt_name: name,
            code: PrepareSrc::Text(_),
        } => Some([b"PREPARE ", &name[..], b" FROM ..."].concat()),
        Statement::ChangeReplicationSource {
            options,
            opt_channel_name,
        } => Some(rewrite_change_source(options, opt_channel_name.as_ref())),
        Statement::StartReplica(start) => Some(rewrite_start_replica(start)),
        Statement::StartGroupReplication { connection } => {
            let mut out = Pairs::new("START GROUP_REPLICATION");
            out.text(" USER =", connection.user.as_ref());
            out.secret(" PASSWORD = '<secret>'", connection.password.is_some());
            out.text(" DEFAULT_AUTH =", connection.plugin_auth.as_ref());
            Some(out.out)
        }
        Statement::CreateServer(server) => rewrite_server(server, true),
        Statement::AlterServer(server) => rewrite_server(server, false),
        Statement::Clone(CloneStatement::Instance {
            user,
            port,
            data_dir,
            ssl_type,
        }) => {
            let mut out = b"CLONE INSTANCE FROM ".to_vec();
            append_auth_id(thd, &mut out, &account_of(thd, user));
            out.extend(format!(":{port} IDENTIFIED BY <secret>").bytes());
            if let Some(dir) = data_dir {
                out.extend(b" DATA DIRECTORY = ");
                append_query_string(thd, &mut out, dir);
            }
            out.extend(match ssl_type {
                SslType::None => &b" REQUIRE NO SSL"[..],
                SslType::Any => b" REQUIRE SSL",
                _ => b"",
            });
            Some(out)
        }
        _ => None,
    }
}

/// `append_str`, `append_int`: what is given, with a comma before all but the first
struct Pairs {
    out: Vec<u8>,
    comma: bool,
}

impl Pairs {
    fn new(head: &str) -> Pairs {
        Pairs {
            out: head.into(),
            comma: false,
        }
    }
    fn key(&mut self, key: &str) {
        if std::mem::replace(&mut self.comma, true) {
            self.out.extend(b", ");
        }
        self.out.extend(key.bytes());
    }
    fn text(&mut self, key: &str, value: Option<&LexString>) {
        if let Some(value) = value {
            self.key(key);
            self.out.extend([b" '", &value[..], b"'"].concat());
        }
    }
    /// What no comma stands before
    fn clause(&mut self, key: &str, value: Option<&LexString>) {
        self.comma = false;
        self.text(key, value);
    }
    fn number(&mut self, key: &str, value: Option<u64>) {
        if let Some(value) = value {
            self.key(key);
            self.out.extend(format!(" {value}").bytes());
        }
    }
    fn secret(&mut self, text: &str, is_given: bool) {
        if is_given {
            self.key(text);
        }
    }
}

/// `Rewriter_change_replication_source`
fn rewrite_change_source(mi: &LexSourceInfo, channel: Option<&LexString>) -> Vec<u8> {
    let on = |value: Option<bool>| value.map(u64::from);
    let mut out = Pairs::new("CHANGE REPLICATION SOURCE TO ");
    out.text("SOURCE_BIND =", mi.bind_addr.as_ref());
    out.text("SOURCE_HOST =", mi.host.as_ref());
    out.text("SOURCE_USER =", mi.user.as_ref());
    out.secret("SOURCE_PASSWORD = <secret>", mi.password.is_some());
    out.number("SOURCE_PORT =", mi.port.filter(|&n| n > 0).map(u64::from));
    let connect_retry = mi.connect_retry.filter(|&n| n > 0).map(u64::from);
    out.number("SOURCE_CONNECT_RETRY =", connect_retry);
    out.number("SOURCE_RETRY_COUNT =", mi.retry_count);
    out.number("SOURCE_DELAY =", mi.sql_delay.and_then(|n| n.try_into().ok()));
    match mi.heartbeat_period {
        None => {}
        Some(0.0) => out.key("SOURCE_HEARTBEAT_PERIOD = 0"),
        Some(period) => out.key(&format!("SOURCE_HEARTBEAT_PERIOD = {period:.6}")),
    }
    out.text("SOURCE_LOG_FILE =", mi.log_file_name.as_ref());
    out.number("SOURCE_LOG_POS =", mi.pos);
    out.number("SOURCE_AUTO_POSITION =", on(mi.auto_position));
    out.text("RELAY_LOG_FILE =", mi.relay_log_name.as_ref());
    out.number("RELAY_LOG_POS =", mi.relay_log_pos);
    out.number("SOURCE_SSL =", on(mi.ssl));
    for (key, value) in [
        ("SOURCE_SSL_CA =", &mi.ssl_ca),
        ("SOURCE_SSL_CAPATH =", &mi.ssl_capath),
        ("SOURCE_SSL_CERT =", &mi.ssl_cert),
        ("SOURCE_SSL_CRL =", &mi.ssl_crl),
        ("SOURCE_SSL_CRLPATH =", &mi.ssl_crlpath),
        ("SOURCE_SSL_KEY =", &mi.ssl_key),
        ("SOURCE_SSL_CIPHER =", &mi.ssl_cipher),
    ] {
        out.text(key, value.as_ref());
    }
    out.number("SOURCE_SSL_VERIFY_SERVER_CERT =", on(mi.ssl_verify_server_cert));
    out.text("SOURCE_TLS_VERSION =", mi.tls_version.as_ref());
    match &mi.tls_ciphersuites {
        None => {}
        Some(None) => out.key("SOURCE_TLS_CIPHERSUITES = NULL"),
        Some(suites) => out.text("SOURCE_TLS_CIPHERSUITES =", suites.as_ref()),
    }
    out.text("SOURCE_PUBLIC_KEY_PATH =", mi.public_key_path.as_ref());
    out.number("GET_SOURCE_PUBLIC_KEY =", on(mi.get_public_key));
    if let Some(ids) = &mi.repl_ignore_server_ids {
        let ids: Vec<_> = ids.iter().map(u64::to_string).collect();
        out.key(&format!("IGNORE_SERVER_IDS = ( {} )", ids.join(", ")));
    }
    out.text("SOURCE_COMPRESSION_ALGORITHMS = ", mi.compression_algorithm.as_ref());
    let level = mi.zstd_compression_level.filter(|&n| n != 0).map(u64::from);
    out.number("SOURCE_ZSTD_COMPRESSION_LEVEL = ", level);
    let failover = on(mi.source_connection_auto_failover);
    out.number("SOURCE_CONNECTION_AUTO_FAILOVER =", failover);
    out.clause(" FOR CHANNEL", channel);
    out.out
}

/// `Rewriter_replica_start`
fn rewrite_start_replica(start: &StartReplica) -> Vec<u8> {
    let mut out = Pairs::new("START REPLICA");
    let threads = [(REPLICA_IO, " IO_THREAD"), (REPLICA_SQL, " SQL_THREAD")];
    let threads = threads.iter().filter(|(bit, _)| start.thread_options & bit != 0);
    let threads: Vec<_> = threads.map(|(_, name)| *name).collect();
    out.out.extend(threads.join(",").bytes());
    if let Some(until) = &start.until {
        match &until.gtid {
            Some(gtid) if gtid.after => out.clause(" UNTIL SQL_AFTER_GTIDS =", Some(&gtid.gtid)),
            Some(gtid) => out.clause(" UNTIL SQL_BEFORE_GTIDS =", Some(&gtid.gtid)),
            None if until.until_after_gaps => out.out.extend(b" UNTIL SQL_AFTER_MTS_GAPS"),
            None if until.log_file_name.is_some() => {
                out.clause(" UNTIL SOURCE_LOG_FILE =", until.log_file_name.as_ref());
                out.number("SOURCE_LOG_POS =", until.pos);
            }
            None => {
                out.clause(" UNTIL RELAY_LOG_FILE =", until.relay_log_name.as_ref());
                out.number("RELAY_LOG_POS =", until.relay_log_pos);
            }
        }
    }
    let connection = &start.connection;
    out.clause(" USER =", connection.user.as_ref());
    if connection.password.is_some() {
        out.out.extend(b" PASSWORD = <secret>");
    }
    out.clause(" DEFAULT_AUTH =", connection.plugin_auth.as_ref());
    out.clause(" PLUGIN_DIR =", connection.plugin_dir.as_ref());
    out.clause(" FOR CHANNEL", start.opt_channel_name.as_ref());
    out.out
}

/// `Rewriter_create_server`, `Rewriter_alter_server`
fn rewrite_server(server: &ServerOptions, creates: bool) -> Option<Vec<u8>> {
    server.password.as_ref()?;
    let mut out = Pairs::new(if creates { "CREATE SERVER " } else { "ALTER SERVER " });
    out.out.extend_from_slice(&server.server_name);
    if creates {
        let scheme = server.scheme.as_deref().unwrap_or_default();
        out.out.extend([b" FOREIGN DATA WRAPPER '", scheme, b"'"].concat());
    }
    out.out.extend(b" OPTIONS ( ");
    out.key("PASSWORD <secret>");
    for (key, value) in [
        ("USER", &server.username),
        ("HOST", &server.host),
        ("DATABASE", &server.db),
        ("OWNER", &server.owner),
        ("SOCKET", &server.socket),
    ] {
        out.text(key, value.as_ref());
    }
    out.number("PORT", server.port);
    out.out.extend(b" )");
    Some(out.out)
}

/// `Rewriter_set`, `set_var_password::print`
fn rewrite_set_password(thd: &Thd, set: &PtSetPassword) -> Vec<u8> {
    let mut out = b"SET PASSWORD FOR ".to_vec();
    match &set.user {
        Some(user) if !user.is_current_user() => {
            let id = account_of(thd, user);
            append_identifier(thd, &mut out, &id.user);
            if !id.host.is_empty() {
                out.push(b'@');
                append_identifier(thd, &mut out, &id.host);
            }
        }
        _ => out.extend(b"CURRENT_USER()"),
    }
    out.extend(b"=<secret>");
    if set.current_password.is_some() {
        out.extend(b" REPLACE <secret>");
    }
    if set.retain_current_password {
        out.extend(b" RETAIN CURRENT PASSWORD");
    }
    out
}

/// `Rewriter_set_password` for the binary log: SET PASSWORD is the change of one account.
pub fn rewrite_set_password_for_log(thd: &Thd, id: &AuthId, retain: bool, acl: &AclCaches) -> Option<Vec<u8>> {
    let account = acl.find_user(id)?;
    let mut out = b"ALTER USER ".to_vec();
    append_auth_id(thd, &mut out, id);
    out.extend([b" IDENTIFIED WITH '", &account.plugin[..], b"' AS "].concat());
    append_query_string(thd, &mut out, &account.auth_string);
    out.extend(if retain { &b" RETAIN CURRENT PASSWORD"[..] } else { b"" });
    Some(out)
}

fn append_auth_ids(thd: &Thd, out: &mut Vec<u8>, ids: impl IntoIterator<Item = AuthId>) {
    for (i, id) in ids.into_iter().enumerate() {
        out.extend(if i > 0 { &b","[..] } else { b"" });
        append_auth_id(thd, out, &id);
    }
}

/// `append_mfa_plugin_name`, `append_mfa_auth_str`
fn append_factor(thd: &Thd, out: &mut Vec<u8>, factor: &LexMfa) {
    out.extend(b" IDENTIFIED");
    if !factor.plugin.is_empty() {
        out.extend(b" WITH ");
        append_query_string(thd, out, &factor.plugin);
    }
    append_auth(thd, out, factor);
}

fn append_auth(thd: &Thd, out: &mut Vec<u8>, factor: &LexMfa) {
    if factor.uses_identified_by_clause {
        out.extend(b" BY <secret>");
    } else if let Some(auth) = factor.auth.as_ref().filter(|auth| !auth.is_empty()) {
        out.extend(b" AS ");
        append_query_string(thd, out, auth);
    }
}

/// `append_user_auth_info` of CREATE and of ALTER USER
fn append_user_auth_info(thd: &Thd, out: &mut Vec<u8>, user: &LexUser, creates: bool, consumer: Consumer) {
    let id = account_of(thd, user);
    append_auth_id(thd, out, &id);
    let info = &user.first_factor_auth_info;
    let has_auth = info.uses_identified_by_clause || info.uses_authentication_string_clause;
    if creates && user.with_initial_auth {
        out.extend(b" IDENTIFIED");
        if let Some(factor) = user.mfa_list.first().filter(|factor| !factor.plugin.is_empty()) {
            out.extend(b" WITH ");
            append_query_string(thd, out, &factor.plugin);
        }
        out.extend(b" INITIAL AUTHENTICATION");
    }
    let in_log = match consumer {
        TextLog => None,
        BinLog(acl) => Some(acl.find_user(&id)),
    };
    if has_auth || info.uses_identified_with_clause || creates && in_log.is_some() {
        out.extend(b" IDENTIFIED");
        if info.uses_identified_with_clause || in_log.is_some() {
            // `append_plugin_name`: that of `authentication_policy`, if none is named
            let plugin = match in_log.flatten().map_or(&info.plugin[..], |account| &account.plugin) {
                b"" => b"caching_sha2_password",
                plugin => plugin,
            };
            out.extend(b" WITH ");
            append_query_string(thd, out, plugin);
        }
        match in_log {
            None => append_auth(thd, out, info),
            Some(account) => {
                let auth = account.map_or(&b""[..], |account| &account.auth_string);
                if !auth.is_empty() || !creates && has_auth {
                    out.extend(b" AS ");
                    append_query_string(thd, out, auth);
                }
            }
        }
        if !creates && in_log.is_none() && info.uses_identified_by_clause && user.current_auth.is_some() {
            out.extend(b" REPLACE <secret>");
        }
        if !creates && user.retain_current_password {
            out.extend(b" RETAIN CURRENT PASSWORD");
        }
    }
    for factor in user.mfa_list.iter().filter(|_| !user.with_initial_auth) {
        let n = factor.nth_factor;
        if creates {
            out.extend(b" AND");
            append_factor(thd, out, factor);
        } else if factor.unregister {
            out.extend(format!(" {n} FACTOR UNREGISTER").bytes());
        } else if factor.finish_registration || factor.modify_factor {
            out.extend(format!(" MODIFY {n} FACTOR").bytes());
            append_factor(thd, out, factor);
        } else if factor.drop_factor {
            out.extend(format!(" DROP {n} FACTOR").bytes());
        } else if factor.add_factor {
            out.extend(format!(" ADD {n} FACTOR").bytes());
            if factor.uses_identified_by_clause || factor.uses_identified_with_clause {
                append_factor(thd, out, factor);
            }
        }
    }
    if !creates && user.discard_old_password {
        out.extend(b" DISCARD OLD PASSWORD");
    }
}

/// `Rewriter_create_user`, `Rewriter_alter_user`
fn rewrite_user(thd: &Thd, statement: &UserStatement, creates: bool, consumer: Consumer) -> Vec<u8> {
    let mut out = if creates {
        b"CREATE USER ".to_vec()
    } else {
        b"ALTER USER ".to_vec()
    };
    if statement.if_exists {
        out.extend(if creates { &b"IF NOT EXISTS "[..] } else { b"IF EXISTS " });
    }
    for (i, user) in statement.users.iter().enumerate() {
        out.extend(if i > 0 { &b","[..] } else { b"" });
        append_user_auth_info(thd, &mut out, user, creates, consumer);
    }
    if !statement.default_roles.is_empty() {
        out.extend(b" DEFAULT ROLE ");
        let mut roles: Vec<_> = statement.default_roles.iter().map(|r| account_of(thd, r)).collect();
        roles.sort_by(|a, b| (&a.user, &a.host).cmp(&(&b.user, &b.host)));
        for (i, role) in roles.iter().enumerate() {
            out.extend(if i > 0 { &b","[..] } else { b"" });
            append_identifier(thd, &mut out, &role.user);
            out.push(b'@');
            append_identifier(thd, &mut out, &role.host);
        }
    }
    rewrite_require(&mut out, &statement.require);
    rewrite_options(&mut out, &statement.mqh, &statement.alter_password);
    match &statement.attribute {
        UserAttribute::None => {}
        UserAttribute::Attribute(text) => {
            out.extend(b" ATTRIBUTE ");
            append_query_string(thd, &mut out, text);
        }
        UserAttribute::Comment(text) => {
            out.extend(b" COMMENT ");
            append_query_string(thd, &mut out, text);
        }
    }
    out
}

/// `rewrite_ssl_properties`
fn rewrite_require(out: &mut Vec<u8>, require: &RequireClause) {
    out.extend(match require.ssl_type {
        SslType::NotSpecified => return,
        SslType::None => &b" REQUIRE NONE"[..],
        SslType::Any => b" REQUIRE SSL",
        SslType::X509 => b" REQUIRE X509",
        SslType::Specified => b" REQUIRE",
    });
    for (name, value) in [
        ("SUBJECT", &require.x509_subject),
        ("ISSUER", &require.x509_issuer),
        ("CIPHER", &require.ssl_cipher),
    ] {
        if let Some(value) = value {
            out.extend([b" ", name.as_bytes(), b" '", value, b"'"].concat());
        }
    }
}

/// `rewrite_user_resources`, and what there is about passwords and locks
fn rewrite_options(out: &mut Vec<u8>, limits: &UserResources, alter: &LexAlter) {
    let mut text = String::new();
    let limits = [
        ("MAX_QUERIES_PER_HOUR", limits.questions),
        ("MAX_UPDATES_PER_HOUR", limits.updates),
        ("MAX_CONNECTIONS_PER_HOUR", limits.conn_per_hour),
        ("MAX_USER_CONNECTIONS", limits.user_conn),
    ];
    for (i, (name, limit)) in limits.iter().filter_map(|(n, l)| Some((n, (*l)?))).enumerate() {
        text += if i == 0 { " WITH" } else { "" };
        text += &format!(" {name} {limit}");
    }
    match alter.password_expire {
        None => {}
        Some(PasswordExpire::Now) => text += " PASSWORD EXPIRE",
        Some(PasswordExpire::Interval(days)) => text += &format!(" PASSWORD EXPIRE INTERVAL {days} DAY"),
        Some(PasswordExpire::Default) => text += " PASSWORD EXPIRE DEFAULT",
        Some(PasswordExpire::Never) => text += " PASSWORD EXPIRE NEVER",
    }
    match alter.account_locked {
        None => {}
        Some(true) => text += " ACCOUNT LOCK",
        Some(false) => text += " ACCOUNT UNLOCK",
    }
    match alter.password_history_length {
        None => {}
        Some(OrDefault::Default) => text += " PASSWORD HISTORY DEFAULT",
        Some(OrDefault::Value(n)) => text += &format!(" PASSWORD HISTORY {n}"),
    }
    match alter.password_reuse_interval {
        None => {}
        Some(OrDefault::Default) => text += " PASSWORD REUSE INTERVAL DEFAULT",
        Some(OrDefault::Value(days)) => text += &format!(" PASSWORD REUSE INTERVAL {days} DAY"),
    }
    match alter.update_password_require_current {
        None => {}
        Some(RequireCurrent::Yes) => text += " PASSWORD REQUIRE CURRENT",
        Some(RequireCurrent::Default) => text += " PASSWORD REQUIRE CURRENT DEFAULT",
        Some(RequireCurrent::No) => text += " PASSWORD REQUIRE CURRENT OPTIONAL",
    }
    if let Some(n) = alter.failed_login_attempts {
        text += &format!(" FAILED_LOGIN_ATTEMPTS {n}");
    }
    match alter.password_lock_time {
        None => {}
        Some(days) if days >= 0 => text += &format!(" PASSWORD_LOCK_TIME {days}"),
        Some(_) => text += " PASSWORD_LOCK_TIME UNBOUNDED",
    }
    out.extend(text.bytes());
}

/// `Rewriter_grant`; the other statements about privileges have no password and stay as they are.
fn rewrite_grant(thd: &Thd, statement: &GrantStatement, consumer: Consumer) -> Option<Vec<u8>> {
    let mut out = b"GRANT ".to_vec();
    let ids = |users: &[LexUser]| users.iter().map(|u| account_of(thd, u)).collect::<Vec<_>>();
    let (grant, grant_as) = match statement {
        GrantStatement::Grant { grant, grant_as } => (grant, grant_as),
        GrantStatement::GrantProxy {
            proxied,
            users,
            with_grant_option,
        } => {
            out.extend(b"PROXY ON ");
            append_auth_id(thd, &mut out, &account_of(thd, proxied));
            out.extend(b" TO ");
            append_auth_ids(thd, &mut out, ids(users));
            out.extend(if *with_grant_option {
                &b" WITH GRANT OPTION"[..]
            } else {
                b""
            });
            return Some(out);
        }
        _ => return None,
    };
    append_privileges(thd, &mut out, grant);
    out.extend(match grant.acl_type {
        AclType::Table => &b" ON "[..],
        AclType::Procedure => b" ON PROCEDURE ",
        AclType::Function => b" ON FUNCTION ",
        AclType::Library => b" ON LIBRARY ",
    });
    let current = thd.db().map_or(&b""[..], |db| &db[..]);
    let (db, table) = match &grant.ident {
        GrantIdent::Global => (None, None),
        GrantIdent::CurrentDb => (Some(current), None),
        GrantIdent::Db(db) => (Some(&db[..]), None),
        GrantIdent::Table(table) => (table.db.as_deref().or(Some(current)), Some(&table.table)),
    };
    match db {
        Some(db) => append_identifier(thd, &mut out, db),
        None => out.push(b'*'),
    }
    out.push(b'.');
    match table {
        Some(table) => append_identifier(thd, &mut out, table),
        None => out.push(b'*'),
    }
    out.extend(b" TO ");
    append_auth_ids(thd, &mut out, ids(&grant.users));
    if grant.privileges.grant & GRANT_ACL != 0 {
        out.extend(b" WITH GRANT OPTION");
    }
    // What a global privilege takes along of the restrictions of who gives it is no more to be seen on a replica.
    let adds_grantor = matches!(consumer, BinLog(_)) && db.is_none() && GLOBAL.partial_revokes.get();
    append_grant_as(thd, &mut out, grant_as.as_deref(), adds_grantor);
    Some(out)
}

/// The privileges in the order of their bits, those of columns with the columns
fn append_privileges(thd: &Thd, out: &mut Vec<u8>, grant: &GrantPrivileges) {
    let p = &grant.privileges;
    if p.all_privileges {
        out.extend(b"ALL PRIVILEGES");
        return;
    }
    let mut count = 0;
    let mut comma = |out: &mut Vec<u8>| {
        out.extend(if count > 0 { &b", "[..] } else { b"" });
        count += 1;
    };
    for bit in (0..31).map(|n| 1u32 << n) {
        if bit == GRANT_ACL && !p.grant_privilege {
            continue;
        }
        let whole = p.grant & bit != 0;
        let columns: Vec<_> = p.columns.iter().filter(|(_, rights)| rights & bit != 0).collect();
        if !whole && columns.is_empty() {
            continue;
        }
        comma(out);
        let name = acl_names(bit.into()).next().unwrap_or_default();
        out.extend(if bit == GRANT_ACL { "GRANT OPTION" } else { name }.bytes());
        if !whole {
            out.extend(b" (");
            for (i, (column, _)) in columns.iter().enumerate() {
                out.extend(if i > 0 { &b", "[..] } else { b"" });
                append_identifier(thd, out, column);
            }
            out.push(b')');
        }
    }
    for privilege in &p.dynamic_privileges {
        comma(out);
        out.extend_from_slice(privilege);
    }
    if out.ends_with(b"GRANT ") {
        out.extend(b"USAGE");
    }
}

/// `AS user WITH ROLE ...`, as it was given or, if `adds_grantor`, with the session's account and roles
fn append_grant_as(thd: &Thd, out: &mut Vec<u8>, given: Option<&GrantAs>, adds_grantor: bool) {
    let ctx = &thd.security_ctx;
    let (user, role_type, roles) = match given {
        Some(given) => {
            let roles: Vec<_> = given.role_list.iter().map(|u| account_of(thd, u)).collect();
            (account_of(thd, &given.user), &given.role_type, roles)
        }
        None if adds_grantor && ctx.active_roles.is_empty() => (ctx.priv_id(), &RoleEnum::None, Vec::new()),
        None if adds_grantor => (ctx.priv_id(), &RoleEnum::Name, ctx.active_roles.to_vec()),
        None => return,
    };
    out.extend(b" AS ");
    append_auth_id(thd, out, &user);
    out.extend(b" WITH ROLE ");
    match role_type {
        RoleEnum::Default => out.extend(b"DEFAULT"),
        RoleEnum::All => {
            out.extend(b"ALL");
            if !roles.is_empty() {
                out.extend(b" EXCEPT ");
                append_auth_ids(thd, out, roles);
            }
        }
        RoleEnum::Name => append_auth_ids(thd, out, roles),
        RoleEnum::None => out.extend(b"NONE"),
    }
}
