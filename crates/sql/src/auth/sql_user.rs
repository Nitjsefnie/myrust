// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/auth/sql_user.cc.

//! CREATE USER, ALTER USER, DROP USER, RENAME USER, SET PASSWORD, and CREATE ROLE and DROP ROLE, which are the same.

use super::sql_user_table::*;
use super::user_attributes::{AttributeChange, UserAttributes, change_attributes};
use super::*;
use crate::sql_show::empty_string;
use dd::DictionaryClient;
use parser::{
    LexAlter, OrDefault, PasswordExpire, RequireClause, RequireCurrent, SslType, UserAttribute, UserStatement,
};
use protocol::Protocol;
use protocol::{SEND_EOF, SEND_NUM_ROWS};
use session::GLOBAL;
use session::services::{PASSWORD_VALIDATION, validate_password_policy};

/// The statement, as far as it decides what may be done with a password.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Doing {
    Create,
    Alter,
    SetPassword,
    CreateRole,
}

impl Doing {
    fn name(self) -> &'static str {
        ["CREATE USER", "ALTER USER", "SET PASSWORD", "CREATE ROLE"][self as usize]
    }
}

/// `Pod_user_what_to_update` with the values
#[derive(Default)]
struct UserChange {
    /// Plugin and text.
    auth: Option<(Vec<u8>, Vec<u8>)>,
    /// What was the password is kept as the second one.
    retain_password: bool,
    discard_password: bool,
    /// It has another plugin now, so its old passwords are worth nothing.
    other_plugin: bool,
    require: RequireClause,
    mqh: parser::UserResources,
    alter: LexAlter,
    attribute: UserAttribute,
}

/// `authentication_policy::get_first_factor_default_plugin`
fn default_plugin() -> Vec<u8> {
    let policy = GLOBAL.authentication_policy.get();
    let policy = policy.as_deref().unwrap_or_default();
    let first = policy.split(|c| *c == b',').next().unwrap_or_default().trim_ascii();
    // `*:plugin` and `plugin` name one, `*` leaves it to the server.
    let named = first
        .strip_prefix(b"*")
        .map_or(first, |rest| rest.strip_prefix(b":").unwrap_or_default());
    if named.is_empty() {
        b"caching_sha2_password".to_vec()
    } else {
        named.to_vec()
    }
}

/// `generate_random_password`
fn generate_random_password(thd: &Thd) -> Vec<u8> {
    const LETTERS: &[u8] = b"1234567890abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ,.-;:_+*!%&/(){}[]<>@";
    let length = (thd.variables.generated_random_password_length as usize).min(255);
    let mut bytes = vec![0; length];
    // Without the device there is no password either: the server could not have started.
    let _ = std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes));
    let place = |b: u8| (f64::from(b) * ((LETTERS.len() - 1) as f64 / 255.0)).round() as usize;
    bytes.into_iter().map(|b| LETTERS[place(b)]).collect()
}

/// `is_privileged_user_for_credential_change`. It reads the accounts: asked before `with_grant_tables`, which holds them for writing.
fn is_privileged_user(thd: &Thd) -> bool {
    may_access(thd, UPDATE_ACL, CheckDb::Name(b"mysql"), true).is_some()
        || thd.security_ctx.check_access(CREATE_USER_ACL)
}

fn plugin_of(thd: &mut Thd, name: &[u8]) -> Result<&'static plugins::Plugin, Reported> {
    plugins::find(name).ok_or_else(|| thd.my_error(ER_PLUGIN_IS_NOT_LOADED, &[name.into()]))
}

/// What `set_and_validate_user_attributes` asks of an account for which the statement does nothing: there already, or not there.
/// `is_noop`: CREATE USER IF NOT EXISTS, which takes any password.
fn validate_unused(thd: &mut Thd, user: &LexUser, is_noop: bool) -> Result<(), Reported> {
    let auth = &user.first_factor_auth_info;
    let (by_password, by_text) = (auth.uses_identified_by_clause, auth.uses_authentication_string_clause);
    if is_noop && !by_password && !by_text {
        return Ok(());
    }
    let name = match auth.uses_identified_with_clause {
        true => auth.plugin.to_vec(),
        false => default_plugin(),
    };
    let plugin = plugin_of(thd, &name)?;
    let text = auth.auth.as_ref().map(|a| a.to_vec()).unwrap_or_default();
    if by_text && !(plugin.validate_authentication_string)(&text) {
        return Err(thd.my_error(ER_PASSWORD_FORMAT, &[]));
    }
    if by_password && !is_noop && !auth.has_password_generator {
        validate_password_policy(thd, &text)?;
    }
    Ok(())
}

/// `set_and_validate_user_attributes`: what the clauses about the password come to. `old` is the account, if it is there.
fn validate_attributes(
    thd: &mut Thd,
    tables: &mut GrantTables,
    id: &AuthId,
    user: &LexUser,
    old: Option<&AclUser>,
    doing: Doing,
    is_privileged: bool,
    change: &mut UserChange,
    made_up: &mut MadeUp,
) -> Result<(), Reported> {
    let auth = &user.first_factor_auth_info;
    let by_password = auth.uses_identified_by_clause;
    let by_text = auth.uses_authentication_string_clause;
    if !user.mfa_list.is_empty() {
        return Err(thd.my_error(ER_NOT_SUPPORTED_YET, &["multi-factor authentication".into()]));
    }
    let given = auth.auth.as_ref().map(|a| a.to_vec()).unwrap_or_default();
    let gives_auth = by_password || by_text || auth.uses_identified_with_clause;
    let plugin_name = match old {
        _ if auth.uses_identified_with_clause => auth.plugin.to_vec(),
        Some(old) => old.plugin.clone(),
        None => default_plugin(),
    };
    let expires = change.alter.password_expire;
    let is_expiring =
        matches!(expires, Some(PasswordExpire::Now)) || matches!(expires, Some(PasswordExpire::Interval(n)) if n != 0);
    let known = plugins::find(&plugin_name);
    if is_expiring && !known.is_some_and(|p| p.uses_internal_storage) {
        return Err(thd.my_error(
            ER_PASSWORD_EXPIRATION_NOT_SUPPORTED_BY_AUTH_METHOD,
            &[(&plugin_name).into()],
        ));
    }
    let plugin = plugin_of(thd, &plugin_name)?;
    if let Some(old) = old {
        change.other_plugin = !old.plugin.eq_ignore_ascii_case(&plugin_name);
        // The new plugin does not know the old password.
        if auth.uses_identified_with_clause && !by_password && !by_text && plugin.uses_internal_storage {
            change.alter.password_expire = Some(PasswordExpire::Now);
        }
        if change.other_plugin && user.retain_current_password {
            let args = [(&id.user).into(), (&id.host).into()];
            return Err(thd.my_error(ER_PASSWORD_CANNOT_BE_RETAINED_ON_PLUGIN_CHANGE, &args));
        }
        change.discard_password |= change.other_plugin || user.discard_old_password;
        change.retain_password |= user.retain_current_password;
    }
    let mut text = given;
    if doing != Doing::CreateRole && (by_password || !gives_auth && old.is_none() || text.is_empty() && old.is_none()) {
        let mut password = std::mem::take(&mut text);
        if auth.has_password_generator {
            password = generate_random_password(thd);
            made_up.push((id.clone(), password.clone()));
        }
        let failed = |thd: &mut Thd, reason: Option<&str>| {
            let mut name = Vec::new();
            log_user(thd, &mut name, id, reason);
            thd.my_error(ER_CANNOT_USER, &[doing.name().into(), (&name).into()])
        };
        if !(plugin.is_password)(&password) {
            return Err(failed(thd, None));
        }
        text = (plugin.generate_authentication_string)(thd, &password)?;
        // After the plugin, which may have something to say of itself in the log.
        if !auth.has_password_generator {
            validate_password_policy(thd, &password)?;
        }
        if let Some(old) = old {
            validate_password_require_current(thd, id, user, old, plugin, is_privileged, Some(&password))?;
        }
        verify_password_history(thd, tables, id, old, change, plugin, Some(&password), &text)?;
    } else if by_text {
        if !(plugin.validate_authentication_string)(&text) {
            return Err(thd.my_error(ER_PASSWORD_FORMAT, &[]));
        }
        if let Some(old) = old {
            validate_password_require_current(thd, id, user, old, plugin, is_privileged, None)?;
        }
        verify_password_history(thd, tables, id, old, change, plugin, None, &text)?;
    }
    if let Some(old) = old
        && change.retain_password
    {
        let args = [(&id.user).into(), (&id.host).into()];
        if old.auth_string.is_empty() {
            return Err(thd.my_error(ER_SECOND_PASSWORD_CANNOT_BE_EMPTY, &args));
        }
        if gives_auth && text.is_empty() {
            return Err(thd.my_error(ER_CURRENT_PASSWORD_CANNOT_BE_RETAINED, &args));
        }
    }
    if gives_auth || old.is_none() {
        change.auth = Some((plugin.name.as_bytes().to_vec(), text));
    }
    Ok(())
}

/// `validate_password_require_current`
fn validate_password_require_current(
    thd: &mut Thd,
    id: &AuthId,
    user: &LexUser,
    old: &AclUser,
    plugin: &plugins::Plugin,
    is_privileged: bool,
    new: Option<&[u8]>,
) -> Result<(), Reported> {
    if let Some(current) = &user.current_auth {
        let ctx = &thd.security_ctx;
        if ctx.user != id.user || !AclHost::new(&id.host).is(&ctx.priv_host) {
            return Err(thd.my_error(ER_CURRENT_PASSWORD_NOT_REQUIRED, &[]));
        }
        let fits = match old.auth_string.is_empty() {
            true => current.is_empty(),
            false => (plugin.compare_password_with_hash)(&old.auth_string, current),
        };
        if !fits {
            return Err(thd.my_error(ER_INCORRECT_CURRENT_PASSWORD, &[]));
        }
        let differs = PASSWORD_VALIDATION
            .first()
            .and_then(|service| service.changed_characters);
        if let (Some(differs), Some(new)) = (differs, new)
            && let Err((wanted, changed)) = differs(current, new)
        {
            let args = [wanted.into(), changed.into()];
            return Err(thd.my_error(ER_VALIDATE_PASSWORD_INSUFFICIENT_CHANGED_CHARACTERS, &args));
        }
    } else if !is_privileged
        && old
            .password_require_current
            .unwrap_or(GLOBAL.password_require_current.get())
    {
        return Err(thd.my_error(ER_MISSING_CURRENT_PASSWORD, &[]));
    }
    Ok(())
}

/// `auth_verify_password_history`: the password is none of the last ones; then it is one of them itself.
fn verify_password_history(
    thd: &mut Thd,
    tables: &mut GrantTables,
    id: &AuthId,
    old: Option<&AclUser>,
    change: &UserChange,
    plugin: &plugins::Plugin,
    password: Option<&[u8]>,
    text: &[u8],
) -> Result<(), Reported> {
    let wanted = |given: Option<OrDefault<u32>>, own: Option<u32>, global: u64| match given {
        Some(OrDefault::Value(n)) => u64::from(n),
        Some(OrDefault::Default) => global,
        None => own.map_or(global, u64::from),
    };
    let history = wanted(
        change.alter.password_history_length,
        old.and_then(|o| o.password_history_length),
        GLOBAL.password_history.get().into(),
    );
    let interval = wanted(
        change.alter.password_reuse_interval,
        old.and_then(|o| o.password_reuse_interval),
        GLOBAL.password_reuse_interval.get().into(),
    ) as i64;
    if text.is_empty() && password.is_none_or(<[u8]>::is_empty) {
        return Ok(());
    }
    let table = tables.get(AclTable::PasswordHistory);
    let day = |year, month, day| mysys::my_time::calc_daynr(year, month, day);
    let now = thd.time_zone().gmt_sec_to_TIME(thd.query_start_timeval_trunc(6).tv_sec);
    let today = day(now.year, now.month, now.day);
    let (mut count, mut too_old, mut is_used) = (0, Vec::new(), false);
    // The newest comes first.
    for_each_row(thd, table, Some(&[(0, &id.host), (1, &id.user)]), |thd, row| {
        count += 1;
        let changed = row.share.fields[2].val_date(thd, &row.record[0], Default::default())?;
        let Some(changed) = changed else { return Ok(()) };
        let age = today - day(changed.year(), changed.month(), changed.day());
        if !change.other_plugin && (count <= history || age < interval) {
            let hash = get_field(thd, row, 3)?;
            is_used |= password.is_some_and(|p| !p.is_empty() && (plugin.compare_password_with_hash)(&hash, p));
        }
        if count >= history && (interval == 0 || age > interval) || change.other_plugin {
            row.position();
            too_old.push(row.position.clone());
        }
        Ok(())
    })?;
    if is_used {
        let args = [(&id.user).into(), (&id.host).into()];
        return Err(thd.my_error(ER_CREDENTIALS_CONTRADICT_TO_HISTORY, &args));
    }
    delete_rows(thd, table, &too_old)?;
    if (history != 0 || interval != 0) && !text.is_empty() {
        insert_password_history(thd, table, id, text)?;
    }
    Ok(())
}

/// `Acl_table_user_writer::driver`: the row of `mysql.user`, made or changed.
fn replace_user_table(
    thd: &mut Thd,
    tables: &mut GrantTables,
    id: &AuthId,
    change: &UserChange,
) -> Result<(), Reported> {
    let table = tables.get(AclTable::User);
    modify_row(thd, table, &[(0, &id.host), (1, &id.user)], |thd, row, exists| {
        let put = |thd: &mut Thd, row: &mut handler::Table, name: &str, value: &[u8]| {
            let field = column(row, name);
            put_field(thd, row, field, value);
        };
        let number = |thd: &mut Thd, row: &mut handler::Table, name: &str, value: Option<u64>| {
            let field = column(row, name);
            put_number(thd, row, field, value);
        };
        let second_password = match () {
            () if change.retain_password => Some(get_field(thd, row, column(row, "authentication_string"))?),
            () if change.discard_password => Some(Vec::new()),
            () => None,
        };
        let attributes = AttributeChange {
            second_password: second_password.as_deref(),
            failed_login_attempts: change.alter.failed_login_attempts,
            password_lock_time: change.alter.password_lock_time,
            restrictions: None,
        };
        if second_password.is_some()
            || attributes.failed_login_attempts.is_some()
            || attributes.password_lock_time.is_some()
        {
            change_attributes(thd, row, &attributes)?;
        }
        if change.attribute != UserAttribute::None {
            let mut attributes = UserAttributes::read(thd, row)?;
            attributes.replace_metadata(thd, &change.attribute)?;
            attributes.write(thd, row)?;
        }
        if let Some((plugin, text)) = &change.auth {
            put(thd, row, "plugin", plugin);
            put(thd, row, "authentication_string", text);
            let changed = column(row, "password_last_changed");
            put_now(thd, row, changed);
            put(thd, row, "password_expired", b"N");
        }
        let kind: Option<&[u8]> = match change.require.ssl_type {
            SslType::NotSpecified => None,
            SslType::None => Some(b""),
            SslType::Any => Some(b"ANY"),
            SslType::X509 => Some(b"X509"),
            SslType::Specified => Some(b"SPECIFIED"),
        };
        if let Some(kind) = kind {
            put(thd, row, "ssl_type", kind);
            let require = &change.require;
            for (name, value) in [
                ("ssl_cipher", &require.ssl_cipher),
                ("x509_issuer", &require.x509_issuer),
                ("x509_subject", &require.x509_subject),
            ] {
                put(thd, row, name, value.as_ref().map_or(b"", |v| &v[..]));
            }
        }
        for (name, value) in [
            ("max_questions", change.mqh.questions),
            ("max_updates", change.mqh.updates),
            ("max_connections", change.mqh.conn_per_hour),
            ("max_user_connections", change.mqh.user_conn),
        ] {
            if let Some(value) = value {
                number(thd, row, name, Some(value.into()));
            }
        }
        let alter = &change.alter;
        match alter.password_expire {
            None => {}
            Some(PasswordExpire::Now) => put(thd, row, "password_expired", b"Y"),
            Some(PasswordExpire::Interval(days)) => number(thd, row, "password_lifetime", Some(days.into())),
            Some(PasswordExpire::Never) => number(thd, row, "password_lifetime", Some(0)),
            Some(PasswordExpire::Default) => number(thd, row, "password_lifetime", None),
        }
        if let Some(locked) = alter.account_locked {
            put(thd, row, "account_locked", if locked { b"Y" } else { b"N" });
        }
        for (name, value) in [
            ("Password_reuse_history", alter.password_history_length),
            ("Password_reuse_time", alter.password_reuse_interval),
        ] {
            match value {
                None => {}
                Some(OrDefault::Default) => number(thd, row, name, None),
                Some(OrDefault::Value(n)) => number(thd, row, name, Some(n.into())),
            }
        }
        match alter.update_password_require_current {
            None => {}
            Some(RequireCurrent::Default) => number(thd, row, "Password_require_current", None),
            Some(RequireCurrent::Yes) => put(thd, row, "Password_require_current", b"Y"),
            Some(RequireCurrent::No) => put(thd, row, "Password_require_current", b"N"),
        }
        Ok(if exists { RowChange::Update } else { RowChange::Write })
    })
}

/// `check_orphaned_definers`: an account that stands in an object is changed only by who may leave it without a definer.
fn check_orphaned_definers(thd: &mut Thd, ids: &[AuthId], what: &str) -> Result<(), Reported> {
    for id in ids {
        let name = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        let found = DictionaryClient::is_user_definer(thd, &name(&id.user), &name(&id.host))?;
        let objects = ["an event", "a view", "a stored routine", "a trigger"];
        for object in objects.into_iter().zip(found).filter(|o| o.1).map(|o| o.0) {
            let mut account = Vec::new();
            log_user(thd, &mut account, id, None);
            if !thd.security_ctx.has_global_grant("ALLOW_NONEXISTENT_DEFINER") {
                let args = [what.into(), (&account).into(), object.into()];
                return Err(thd.my_error(ER_CANNOT_USER_REFERENCED_AS_DEFINER, &args));
            }
            let args = [(&account).into(), object.into()];
            thd.push_warning(Severity::Warning, ER_USER_REFERENCED_AS_DEFINER, &args);
        }
    }
    Ok(())
}

/// ER_CANNOT_USER with all accounts for which it did not work
fn cannot_user(thd: &mut Thd, what: &str, wrong: &[u8]) -> Reported {
    thd.my_error(ER_CANNOT_USER, &[what.into(), wrong.into()])
}

/// `mysql_create_user`
pub fn create_user(thd: &mut Thd, stmt: UserStatement) -> Result<MadeUp, Reported> {
    may_change_accounts(thd, INSERT_ACL)?;
    create(thd, stmt, Doing::Create)
}

/// `Sql_cmd_create_role::execute`: a role is an account that nobody can use, until it gets a password.
pub fn create_role(thd: &mut Thd, roles: Vec<LexUser>, if_not_exists: bool) -> Result<MadeUp, Reported> {
    check_global_access(thd, CREATE_ROLE_ACL | CREATE_USER_ACL)?;
    let stmt = UserStatement {
        if_exists: if_not_exists,
        users: roles,
        alter_password: LexAlter {
            account_locked: Some(true),
            password_expire: Some(PasswordExpire::Now),
            ..LexAlter::default()
        },
        ..UserStatement::default()
    };
    create(thd, stmt, Doing::CreateRole)
}

fn create(thd: &mut Thd, stmt: UserStatement, doing: Doing) -> Result<MadeUp, Reported> {
    let ids: Vec<_> = stmt.users.iter().map(|u| account_of(thd, u)).collect();
    check_orphaned_definers(thd, &ids, doing.name())?;
    let default_roles: Vec<_> = stmt.default_roles.iter().map(|role| account_of(thd, role)).collect();
    let may_grant = sql_role::has_grant_role_privilege(thd, &default_roles);
    with_grant_tables(thd, |thd, tables, acl| {
        check_system_user_privilege(thd, acl, &ids)?;
        let (mut wrong, mut made_up) = (Vec::new(), Vec::new());
        let mut is_anonymous_user = false;
        for (user, id) in stmt.users.iter().zip(&ids) {
            if id.user.is_empty() && stmt.alter_password.password_expire.is_some() {
                is_anonymous_user = true;
                continue;
            }
            if acl.find_user(id).is_some() || tables.has_account(thd, id)? {
                validate_unused(thd, user, stmt.if_exists)?;
                if stmt.if_exists {
                    let mut name = Vec::new();
                    log_user(thd, &mut name, id, None);
                    thd.push_warning(Severity::Note, ER_USER_ALREADY_EXISTS, &[(&name).into()]);
                } else {
                    log_user(thd, &mut wrong, id, Some("User account already exists"));
                }
                continue;
            }
            let mut change = UserChange {
                require: stmt.require.clone(),
                mqh: stmt.mqh,
                alter: stmt.alter_password,
                attribute: stmt.attribute.clone(),
                ..UserChange::default()
            };
            validate_attributes(thd, tables, id, user, None, doing, true, &mut change, &mut made_up)?;
            // An error of the statement does not depend on whether a login would fail, so NULL stands for what was not said.
            replace_user_table(thd, tables, id, &change)?;
            tables.refresh(thd, acl, std::slice::from_ref(id))?;
            if !default_roles.is_empty() {
                sql_role::default_roles_of_new_user(thd, tables, acl, id, &default_roles, may_grant)?;
            }
        }
        if is_anonymous_user {
            return Err(cannot_user(thd, doing.name(), b"anonymous user"));
        }
        if !wrong.is_empty() {
            return Err(cannot_user(thd, doing.name(), &wrong));
        }
        Ok(made_up)
    })
}

/// `mysql_alter_user`
pub fn alter_user(thd: &mut Thd, stmt: UserStatement) -> Result<MadeUp, Reported> {
    let ids: Vec<_> = stmt.users.iter().map(|u| account_of(thd, u)).collect();
    // Everybody may change their own password, and nothing else of themselves.
    let is_own = |(user, id): (&LexUser, &AuthId)| {
        let ctx = &thd.security_ctx;
        let own = ctx.user == id.user && AclHost::new(&id.host).is(&ctx.priv_host) || user.is_current_user();
        own && user.first_factor_auth_info.uses_identified_by_clause && !user.retain_current_password
    };
    let nothing_else = stmt.require.ssl_type == SslType::NotSpecified
        && stmt.mqh == Default::default()
        && stmt.alter_password == LexAlter::default()
        && stmt.attribute == UserAttribute::None;
    if !(nothing_else && stmt.users.iter().zip(&ids).all(is_own)) {
        if thd.security_ctx.password_expired {
            return Err(thd.my_error(ER_MUST_CHANGE_PASSWORD, &[]));
        }
        let own = |id: &AuthId| is_priv_user(&thd.security_ctx, id);
        let second_only = stmt
            .users
            .iter()
            .all(|u| u.retain_current_password || u.discard_old_password);
        let by_password_admin = second_only
            && nothing_else
            && ids.iter().all(own)
            && thd.security_ctx.has_global_grant("APPLICATION_PASSWORD_ADMIN");
        if !by_password_admin {
            may_change_accounts(thd, UPDATE_ACL)?;
        }
    }
    let is_privileged = is_privileged_user(thd);
    let mut audit_users = Vec::new();
    let made_up = with_grant_tables(thd, |thd, tables, acl| {
        check_system_user_privilege(thd, acl, &ids)?;
        let (mut wrong, mut made_up) = (Vec::new(), Vec::new());
        for (user, id) in stmt.users.iter().zip(&ids) {
            let Some(old) = acl.find_user(id).cloned() else {
                validate_unused(thd, user, false)?;
                if stmt.if_exists {
                    let mut name = Vec::new();
                    log_user(thd, &mut name, id, None);
                    thd.push_warning(Severity::Note, ER_USER_DOES_NOT_EXIST, &[(&name).into()]);
                } else {
                    log_user(thd, &mut wrong, id, Some("User account does not exist"));
                }
                continue;
            };
            let mut change = UserChange {
                require: stmt.require.clone(),
                mqh: stmt.mqh,
                alter: stmt.alter_password,
                attribute: stmt.attribute.clone(),
                ..UserChange::default()
            };
            validate_attributes(
                thd,
                tables,
                id,
                user,
                Some(&old),
                Doing::Alter,
                is_privileged,
                &mut change,
                &mut made_up,
            )?;
            if id.user.is_empty() && change.alter.password_expire == Some(PasswordExpire::Now) {
                return Err(thd.my_error(ER_PASSWORD_EXPIRE_ANONYMOUS_USER, &[]));
            }
            change.discard_password &= !old.second_auth_string.is_empty();
            let id = old.id();
            if change.auth.is_some() {
                audit_users.push(id.clone());
            }
            if change.other_plugin {
                let key = [(0, &id.host[..]), (1, &id.user)];
                delete_rows_of(thd, tables.get(AclTable::PasswordHistory), &key)?;
            }
            replace_user_table(thd, tables, &id, &change)?;
            tables.refresh(thd, acl, std::slice::from_ref(&id))?;
            let alter = &change.alter;
            let sets_lock = alter.failed_login_attempts.is_some() || alter.password_lock_time.is_some();
            if (sets_lock || alter.account_locked == Some(false))
                && let Some(user) = acl.find_user_mut(&id)
            {
                user.password_locked_state.reset();
            }
            if is_priv_user(&thd.security_ctx, &id) {
                let expires = change.alter.password_expire == Some(PasswordExpire::Now);
                if expires || change.auth.is_some() {
                    thd.security_ctx.password_expired = expires;
                }
            }
        }
        if !wrong.is_empty() {
            return Err(cannot_user(thd, "ALTER USER", &wrong));
        }
        Ok(made_up)
    })?;
    audit_users
        .iter()
        .for_each(|id| plugins::forget_password(Some((&id.user, &id.host))));
    Ok(made_up)
}

/// `mysql_drop_user`
pub fn drop_user(thd: &mut Thd, users: &[LexUser], if_exists: bool, is_role: bool) -> Result<MadeUp, Reported> {
    let mut only_locked = false;
    if is_role {
        check_global_access(thd, DROP_ROLE_ACL | CREATE_USER_ACL)?;
        // Who may drop roles only may drop none that somebody can log in with.
        only_locked = !thd.security_ctx.check_access(CREATE_USER_ACL);
    } else {
        may_change_accounts(thd, DELETE_ACL)?;
    }
    let ids: Vec<_> = users.iter().map(|u| account_of(thd, u)).collect();
    check_orphaned_definers(thd, &ids, if is_role { "DROP ROLE" } else { "DROP USER" })?;
    with_grant_tables(thd, |thd, tables, acl| {
        check_system_user_privilege(thd, acl, &ids)?;
        let mandatory = acl.mandatory_roles();
        if let Some(role) = ids.iter().find(|id| mandatory.contains(id)) {
            return Err(thd.my_error(ER_MANDATORY_ROLE, &[(&role.auth_str()).into()]));
        }
        let mut wrong = Vec::new();
        for id in &ids {
            let user = acl.find_user(id);
            if only_locked && user.is_some_and(|user| !user.account_locked) {
                return Err(thd.my_error(ER_SPECIFIC_ACCESS_DENIED_ERROR, &["CREATE USER".into()]));
            }
            // Of a user that is none there may still be privileges.
            let id = user.map_or_else(|| id.clone(), |user| user.id());
            if !tables.move_account(thd, &id, None)? {
                if if_exists {
                    let mut name = Vec::new();
                    log_user(thd, &mut name, &id, None);
                    thd.push_warning(Severity::Note, ER_USER_DOES_NOT_EXIST, &[(&name).into()]);
                } else {
                    log_user(thd, &mut wrong, &id, Some("User account does not exist"));
                }
                continue;
            }
            tables.refresh(thd, acl, std::slice::from_ref(&id))?;
        }
        if !wrong.is_empty() {
            return Err(cannot_user(
                thd,
                if is_role { "DROP ROLE" } else { "DROP USER" },
                &wrong,
            ));
        }
        Ok(())
    })?;
    ids.iter()
        .for_each(|id| plugins::forget_password(Some((&id.user, &id.host))));
    Ok(Vec::new())
}

/// `mysql_rename_user`
pub fn rename_user(thd: &mut Thd, pairs: &[(LexUser, LexUser)]) -> Result<MadeUp, Reported> {
    may_change_accounts(thd, UPDATE_ACL)?;
    let pairs: Vec<_> = pairs
        .iter()
        .map(|(a, b)| (account_of(thd, a), account_of(thd, b)))
        .collect();
    let both: Vec<_> = pairs.iter().flat_map(|(from, to)| [from.clone(), to.clone()]).collect();
    check_orphaned_definers(thd, &both, "RENAME USER")?;
    with_grant_tables(thd, |thd, tables, acl| {
        for (from, to) in &pairs {
            check_system_user_privilege(thd, acl, &[from.clone(), to.clone()])?;
            if [from, to].iter().any(|id| acl.roles.is_granted_to_anybody(id)) {
                return Err(thd.my_error(ER_RENAME_ROLE, &[]));
            }
        }
        let mut wrong = Vec::new();
        for (from, to) in &pairs {
            if to.user.is_empty() && acl.roles.of(from).next().is_some() {
                let reason = "User account is renamed to anonymous user, but roles are granted to it";
                log_user(thd, &mut wrong, from, Some(reason));
                continue;
            }
            let is_taken = acl.find_user(to).is_some() || tables.has_account(thd, to)?;
            let from = acl.find_user(from).map_or_else(|| from.clone(), |user| user.id());
            if is_taken || !tables.move_account(thd, &from, Some(to))? {
                log_user(thd, &mut wrong, &from, None);
                continue;
            }
            tables.refresh(thd, acl, &[from.clone(), to.clone()])?;
            if is_priv_user(&thd.security_ctx, &from) {
                (thd.security_ctx.priv_user, thd.security_ctx.priv_host) = (to.user.clone(), to.host.clone());
            }
        }
        if !wrong.is_empty() {
            return Err(cannot_user(thd, "RENAME USER", &wrong));
        }
        Ok(())
    })?;
    pairs
        .iter()
        .for_each(|(from, _)| plugins::forget_password(Some((&from.user, &from.host))));
    Ok(Vec::new())
}

/// `change_password`: SET PASSWORD. `None` for the password: one is made up.
pub fn change_password(
    thd: &mut Thd,
    user: Option<&LexUser>,
    password: Option<&[u8]>,
    current_password: Option<&[u8]>,
    retain_current_password: bool,
) -> Result<MadeUp, Reported> {
    let id = user.map_or_else(|| thd.security_ctx.priv_id(), |u| account_of(thd, u));
    if !is_initialized() {
        return Err(thd.my_error(ER_OPTION_PREVENTS_STATEMENT, &["--skip-grant-tables".into()]));
    }
    // check_change_password
    let ctx = &thd.security_ctx;
    let is_own = ctx.user == id.user && AclHost::new(&id.host).is(&ctx.priv_host);
    if !is_own {
        if ctx.password_expired {
            return Err(thd.my_error(ER_MUST_CHANGE_PASSWORD, &[]));
        }
        check_access(thd, UPDATE_ACL, CheckDb::Name(b"mysql"), true)?;
    }
    if retain_current_password
        && !is_privileged_user(thd)
        && !thd.security_ctx.has_global_grant("APPLICATION_PASSWORD_ADMIN")
    {
        let names = "CREATE USER or APPLICATION_PASSWORD_ADMIN";
        return Err(thd.my_error(ER_SPECIFIC_ACCESS_DENIED_ERROR, &[names.into()]));
    }
    if thd.security_ctx.priv_user.is_empty() && !thd.security_ctx.skip_grants {
        return Err(thd.my_error(ER_PASSWORD_ANONYMOUS_USER, &[]));
    }
    let mut lex_user = LexUser {
        user: Some(id.user[..].into()),
        host: Some(id.host[..].into()),
        current_auth: current_password.map(|p| p.into()),
        retain_current_password,
        ..LexUser::default()
    };
    let auth = &mut lex_user.first_factor_auth_info;
    auth.auth = password.map(|p| p.into());
    (auth.uses_identified_by_clause, auth.has_password_generator) = (true, password.is_none());
    let is_privileged = is_privileged_user(thd);
    let made_up = with_grant_tables(thd, |thd, tables, acl| {
        if !is_own {
            check_system_user_privilege(thd, acl, std::slice::from_ref(&id))?;
        }
        let Some(old) = acl.find_user(&id).cloned() else {
            return Err(thd.my_error(ER_PASSWORD_NO_MATCH, &[]));
        };
        let (mut change, mut made_up) = (UserChange::default(), Vec::new());
        validate_attributes(
            thd,
            tables,
            &id,
            &lex_user,
            Some(&old),
            Doing::SetPassword,
            is_privileged,
            &mut change,
            &mut made_up,
        )?;
        change.discard_password = false;
        let id = old.id();
        replace_user_table(thd, tables, &id, &change)?;
        tables.refresh(thd, acl, std::slice::from_ref(&id))?;
        Ok(made_up)
    })?;
    if is_own {
        thd.security_ctx.password_expired = false;
    }
    plugins::forget_password(Some((&id.user, &id.host)));
    crate::statement_log::write_set_password(thd, &id, retain_current_password)?;
    Ok(made_up)
}

/// `send_password_result_set`
pub fn send_password_result_set(thd: &mut Thd, protocol: &mut Protocol, made_up: &MadeUp) -> Result<(), Reported> {
    let mut factor = empty_string(b"auth_factor", 12);
    (factor.0.field_type, factor.0.length, factor.0.decimals) = (handler::FieldType::Longlong, 13, 0);
    factor.0.flags |= handler::UNSIGNED_FLAG | handler::BINARY_FLAG;
    factor.1 = strings::my_charset_bin;
    let columns = [
        empty_string(b"user", 4),
        empty_string(b"host", 4),
        empty_string(b"generated password", 18),
        factor,
    ];
    protocol.send_result_metadata(thd, columns.into_iter(), SEND_NUM_ROWS | SEND_EOF)?;
    for (id, password) in made_up {
        protocol.start_row();
        for text in [&id.user, &id.host, password] {
            protocol.store_string(text, strings::my_charset_utf8mb3_general_ci);
        }
        protocol.store_longlong(1, true, 0);
        protocol.end_row(thd)?;
    }
    thd.my_eof();
    Ok(())
}
