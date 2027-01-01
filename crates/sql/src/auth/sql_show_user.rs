// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_show.cc (Sql_cmd_show_grants), sql/auth/sql_user.cc (mysql_show_create_user), sql/sql_rewrite.cc
// (Rewriter_show_create_user), sql/auth/sql_authorization.cc (fill_schema_user_privileges and its like).

//! SHOW GRANTS, SHOW CREATE USER, and the privileges in `information_schema`.

use super::*;
use crate::sql_parse::Command;
use crate::sql_show::{append_identifier, empty_string};
use perfschema::{Row, Value};
use protocol::{SEND_EOF, SEND_NUM_ROWS};

fn send_texts(command: Command, title: &[u8], width: u32, rows: &[Vec<u8>]) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    let (mut field, cs) = empty_string(title, width);
    // `new Item_string("", 0, &my_charset_latin1)` with a `max_length` of its own
    field.length = width;
    protocol.send_result_metadata(thd, [(field, cs)].into_iter(), SEND_NUM_ROWS | SEND_EOF)?;
    for row in rows {
        protocol.start_row();
        protocol.store_string(row, strings::my_charset_utf8mb3_general_ci);
        protocol.end_row(thd)?;
    }
    thd.my_eof();
    Ok(())
}

/// `mysql_show_grants`
pub fn show_grants(command: Command, user: Option<&LexUser>, using: &[LexUser]) -> Result<(), Reported> {
    let thd = &mut *command.thd;
    let id = user.map_or_else(|| thd.security_ctx.priv_id(), |u| account_of(thd, u));
    let is_own = is_priv_user(&thd.security_ctx, &id);
    if !is_own {
        check_access(thd, SELECT_ACL, CheckDb::Name(b"mysql"), true)?;
    }
    let mut roles: Vec<_> = using.iter().map(|role| account_of(thd, role)).collect();
    if using.is_empty() && is_own {
        roles.clone_from(&thd.security_ctx.active_roles);
    }
    let Some(acl) = acl_read() else {
        return Err(thd.my_error(ER_OPTION_PREVENTS_STATEMENT, &["--skip-grant-tables".into()]));
    };
    if acl.find_user(&id).is_some()
        && let Some(role) = roles
            .iter()
            .find(|role| !using.is_empty() && !acl.is_granted_role(&id, role))
    {
        let args = [&role.user, &role.host, &id.user, &id.host].map(|a| a.into());
        return Err(thd.my_error(ER_ROLE_NOT_GRANTED, &args));
    }
    let quote = |out: &mut Vec<u8>, name: &[u8]| append_identifier(thd, out, name);
    let Some(rows) = ::auth::show_grants(&acl, &id, &roles, true, &quote) else {
        return Err(thd.my_error(ER_NONEXISTING_GRANT, &[(&id.user).into(), (&id.host).into()]));
    };
    drop(acl);
    let title = [b"Grants for ", &id.user[..], b"@", &id.host].concat();
    send_texts(command, &title, 1024, &rows)
}

/// The account with how it is authenticated, and its other properties, as CREATE USER takes them
fn user_text(thd: &Thd, acl: &AclCaches, user: &AclUser, sees_hash: bool) -> [Vec<u8>; 2] {
    let mut out = Vec::new();
    let account = |out: &mut Vec<u8>, id: &AuthId| {
        append_identifier(thd, out, &id.user);
        out.push(b'@');
        append_identifier(thd, out, &id.host);
    };
    let quoted = handler::append_unescaped;
    account(&mut out, &user.id());
    out.extend(b" IDENTIFIED WITH ");
    quoted(&mut out, &user.plugin);
    if !sees_hash && !user.auth_string.is_empty() {
        out.extend(b" AS '<secret>'");
    } else if !user.auth_string.is_empty() {
        out.extend(b" AS ");
        let is_printable = user.auth_string.iter().all(|c| (0x20..0x7F).contains(c));
        if thd.variables.print_identified_with_as_hex && !is_printable {
            out.extend(b"0x");
            out.extend(user.auth_string.iter().flat_map(|b| format!("{b:02X}").into_bytes()));
        } else {
            quoted(&mut out, &user.auth_string);
        }
    }
    let name = std::mem::take(&mut out);
    let default = acl.roles.default_roles(&user.id());
    for (i, role) in default.iter().enumerate() {
        out.extend(if i == 0 { &b" DEFAULT ROLE "[..] } else { b"," });
        account(&mut out, role);
    }
    out.extend(b" REQUIRE ");
    match &user.require {
        Require::None => out.extend(b"NONE"),
        Require::Ssl => out.extend(b"SSL"),
        Require::X509 => out.extend(b"X509"),
        Require::Specified {
            cipher,
            issuer,
            subject,
        } => {
            let all = [("SUBJECT ", subject), ("ISSUER ", issuer), ("CIPHER ", cipher)];
            for (i, (name, value)) in all.into_iter().filter(|(_, v)| !v.is_empty()).enumerate() {
                out.extend(if i > 0 { &b" "[..] } else { b"" });
                out.extend(name.bytes());
                quoted(&mut out, value);
            }
        }
    }
    let limits = [
        ("MAX_QUERIES_PER_HOUR", user.user_resource.questions),
        ("MAX_UPDATES_PER_HOUR", user.user_resource.updates),
        ("MAX_CONNECTIONS_PER_HOUR", user.user_resource.conn_per_hour),
        ("MAX_USER_CONNECTIONS", user.user_resource.user_conn),
    ];
    for (i, (name, limit)) in limits.into_iter().filter(|(_, n)| *n != 0).enumerate() {
        out.extend(format!("{} {name} {limit}", if i == 0 { " WITH" } else { "" }).bytes());
    }
    let or_default = |value: Option<String>| value.unwrap_or_else(|| "DEFAULT".into());
    let expire = match user.password_lifetime {
        _ if user.password_expired => String::new(),
        None => " DEFAULT".into(),
        Some(0) => " NEVER".into(),
        Some(days) => format!(" INTERVAL {days} DAY"),
    };
    let current = or_default(
        user.password_require_current
            .map(|on| if on { "".into() } else { "OPTIONAL".into() }),
    );
    let mut rest = format!(
        " PASSWORD EXPIRE{expire} ACCOUNT {} PASSWORD HISTORY {} PASSWORD REUSE INTERVAL {} PASSWORD REQUIRE CURRENT {current}",
        if user.account_locked { "LOCK" } else { "UNLOCK" },
        or_default(user.password_history_length.map(|n| n.to_string())),
        or_default(user.password_reuse_interval.map(|n| format!("{n} DAY"))),
    );
    rest.truncate(rest.trim_end().len());
    out.extend(rest.bytes());
    let lock = user.password_locked_state;
    if lock.failed_login_attempts != 0 {
        out.extend(format!(" FAILED_LOGIN_ATTEMPTS {}", lock.failed_login_attempts).bytes());
    }
    match lock.password_lock_time_days {
        0 => {}
        -1 => out.extend(b" PASSWORD_LOCK_TIME UNBOUNDED"),
        days => out.extend(format!(" PASSWORD_LOCK_TIME {days}").bytes()),
    }
    [name, out]
}

/// The text of CREATE USER and ALTER USER for the binary log, which never has a password but its hash
pub fn accounts_for_log(thd: &Thd, verb: &str, users: &[LexUser]) -> Option<Vec<u8>> {
    let acl = acl_read();
    let acl = acl.as_ref()?;
    let found = users.iter().filter_map(|u| acl.find_user(&account_of(thd, u)));
    let texts: Vec<[Vec<u8>; 2]> = found.map(|user| user_text(thd, acl, user, true)).collect();
    let options = texts.first()?[1].clone();
    let names = texts
        .into_iter()
        .map(|[name, _]| name)
        .collect::<Vec<_>>()
        .join(&b","[..]);
    Some([verb.as_bytes(), b" ", &names, &options].concat())
}

/// `mysql_show_create_user`
pub fn show_create_user(command: Command, user: &LexUser) -> Result<(), Reported> {
    let thd = &mut *command.thd;
    let id = account_of(thd, user);
    let is_own = is_priv_user(&thd.security_ctx, &id);
    let sees_hash = may_access(thd, SELECT_ACL, CheckDb::Name(b"mysql"), true).is_some();
    if !is_own {
        check_access(thd, SELECT_ACL, CheckDb::Name(b"mysql"), true)?;
    }
    let acl = acl_read();
    let Some((user, acl)) = acl.as_ref().and_then(|acl| Some((acl.find_user(&id)?, acl))) else {
        let mut name = Vec::new();
        log_user(thd, &mut name, &id, Some("User account does not exist"));
        return Err(thd.my_error(ER_CANNOT_USER, &["SHOW CREATE USER".into(), (&name).into()]));
    };
    let [name, options] = user_text(thd, acl, user, sees_hash);
    let out = [b"CREATE USER ", &name[..], &options].concat();
    let title = [b"CREATE USER for ", &id.user[..], b"@", &id.host].concat();
    send_texts(command, &title, 256, &[out])
}

/// The rows of `USER_PRIVILEGES`, `SCHEMA_PRIVILEGES`, `TABLE_PRIVILEGES` and `COLUMN_PRIVILEGES`: everybody's for who may read `mysql`,
/// their own for the others.
pub fn privilege_rows(thd: &Thd, table: &str) -> Option<Vec<Row>> {
    let sees_all = may_access(thd, SELECT_ACL, CheckDb::Name(b"mysql"), true).is_some();
    let acl = acl_read();
    let mut rows = Vec::new();
    let text = |t: &[u8]| Value::Text(t.to_vec());
    let mut add = |id: &AuthId, place: &[&[u8]], access: u64, usage: bool| {
        if !(sees_all || is_priv_user(&thd.security_ctx, id)) {
            return;
        }
        let grantee = [b"'", &id.user[..], b"'@'", &id.host, b"'"].concat();
        let is_grantable = if access & GRANT_ACL != 0 {
            b"YES" as &[u8]
        } else {
            b"NO"
        };
        let mut names: Vec<&str> = acl_names(access & !GRANT_ACL).collect();
        if names.is_empty() && usage {
            names.push("USAGE");
        }
        for name in names {
            let mut row = vec![text(&grantee), text(b"def")];
            row.extend(place.iter().map(|p| text(p)));
            row.extend([text(name.as_bytes()), text(is_grantable)]);
            rows.push(row);
        }
    };
    let empty = AclCaches::default();
    let acl = acl.as_deref().unwrap_or(&empty);
    let mut tables: Vec<_> = acl.tables.values().flatten().collect();
    tables.sort_by(|a, b| (&a.user, &a.db, &a.name).cmp(&(&b.user, &b.db, &b.name)));
    let of_grant = |g: &Grant| AuthId::new(&g.user[..], g.host.name());
    match table {
        "USER_PRIVILEGES" => {
            for user in &acl.users {
                let id = user.id();
                add(&id, &[], user.access, true);
            }
        }
        "SCHEMA_PRIVILEGES" => {
            for db in acl.dbs.iter().filter(|d| d.access != 0) {
                add(&AuthId::new(&db.user[..], db.host.name()), &[&db.db], db.access, true);
            }
        }
        "TABLE_PRIVILEGES" => {
            for g in tables
                .iter()
                .filter(|g| g.privs != 0 && !(g.privs == GRANT_ACL && g.cols != 0))
            {
                add(&of_grant(g), &[&g.db, &g.name], g.privs, true);
            }
        }
        "COLUMN_PRIVILEGES" => {
            for g in tables.iter().filter(|g| g.cols != 0) {
                for (column, rights) in &g.columns {
                    add(
                        &of_grant(g),
                        &[&g.db, &g.name, column],
                        rights | g.privs & GRANT_ACL,
                        false,
                    );
                }
            }
        }
        _ => return None,
    }
    if table == "USER_PRIVILEGES" {
        for (id, all) in &acl.dynamic {
            if sees_all || is_priv_user(&thd.security_ctx, id) {
                let grantee = [b"'", &id.user[..], b"'@'", &id.host, b"'"].concat();
                let row = |(p, g): (&String, &bool)| {
                    vec![
                        text(&grantee),
                        text(b"def"),
                        text(p.as_bytes()),
                        text(if *g { b"YES" } else { b"NO" }),
                    ]
                };
                rows.extend(all.iter().map(row));
            }
        }
    }
    Some(rows)
}
