// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/auth/sql_user_table.cc, sql/auth/acl_table_user.cc, sql/auth/role_tables.cc,
// sql/auth/dynamic_privilege_table.cc, sql/auth/sql_auth_cache.cc (acl_load, grant_load).

//! The tables of `mysql` that hold the accounts and privileges: how they are opened, and how their rows become `AclCaches`.
//!
//! A statement changes rows only; what is in memory is then read again from the rows of the accounts it touched. MySQL changes both.

use super::user_attributes::UserAttributes;
use crate::locked_tables::{LockedTables, close_locked_tables, open_and_lock_tables};
use crate::table::TableName;
use auth::*;
use error_log::{WARNING_LEVEL, log_err, my_strerror};
use errors::*;
use handler::*;
use session::auth_acls::*;
use session::security_ctx::{AuthId, Restrictions};
use session::{Reported, Severity, SqlMode, Thd, sql_mode::MODE_PAD_CHAR_TO_FULL_LENGTH};
use strings::my_charset_utf8mb3_general_ci as system_charset_info;

/// `ACL_TABLES`, in the order in which they are opened
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AclTable {
    User,
    Db,
    TablesPriv,
    ColumnsPriv,
    ProcsPriv,
    ProxiesPriv,
    RoleEdges,
    DefaultRoles,
    GlobalGrants,
    PasswordHistory,
}
use AclTable::*;

/// With the number of their columns
pub(crate) fn is_acl_table(name: &str) -> bool {
    ACL_TABLES.iter().any(|(_, table, _)| *table == name)
}

const ACL_TABLES: [(AclTable, &str, usize); 10] = [
    (User, "user", 51),
    (Db, "db", 22),
    (TablesPriv, "tables_priv", 8),
    (ColumnsPriv, "columns_priv", 7),
    (ProcsPriv, "procs_priv", 8),
    (ProxiesPriv, "proxies_priv", 7),
    (RoleEdges, "role_edges", 5),
    (DefaultRoles, "default_roles", 4),
    (GlobalGrants, "global_grants", 4),
    (PasswordHistory, "password_history", 4),
];

/// All of them, open and locked.
pub struct GrantTables {
    tables: LockedTables,
    sql_mode: SqlMode,
}

/// What a statement does with a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowChange {
    Nothing,
    Write,
    Update,
    Delete,
}

/// `acl_print_ha_error`
fn acl_print_ha_error(thd: &mut Thd, error: HaError) -> Reported {
    let text = my_strerror(&std::io::Error::from_raw_os_error(error.0));
    thd.my_error(ER_ACL_OPERATION_FAILED, &[error.0.into(), (&text).into()])
}

/// The text in a column of the row that was read; NULL is empty.
pub fn get_field(thd: &mut Thd, table: &Table, field: usize) -> Result<Vec<u8>, Reported> {
    let (field, row) = (&table.share.fields[field], &table.record[0]);
    if field.is_null(row) {
        return Ok(Vec::new());
    }
    let mut buffer = strings::SqlString::default();
    field.val_str_into(thd, row, &mut buffer)?;
    Ok(buffer.into_vec())
}

/// `None` for NULL
pub fn get_number(thd: &mut Thd, table: &Table, field: usize) -> Result<Option<u64>, Reported> {
    let (field, row) = (&table.share.fields[field], &table.record[0]);
    match field.is_null(row) {
        true => Ok(None),
        false => field.val_int(thd, row).map(|v| Some(v as u64)),
    }
}

pub fn put_field(thd: &mut Thd, table: &mut Table, field: usize, value: &[u8]) {
    let field = &table.share.fields[field];
    field.set_notnull(&mut table.record[0]);
    let _ = field.store_str(thd, &mut table.record[0], value, system_charset_info);
}

/// NULL for `None`
pub fn put_number(thd: &mut Thd, table: &mut Table, field: usize, value: Option<u64>) {
    let field = &table.share.fields[field];
    let row = &mut table.record[0];
    let Some(value) = value else {
        return field.set_null(thd, row);
    };
    field.set_notnull(row);
    let _ = field.store_int(thd, row, value as i64, true);
}

/// The time of the statement
pub fn put_now(thd: &mut Thd, table: &mut Table, field: usize) {
    let field = &table.share.fields[field];
    field.set_notnull(&mut table.record[0]);
    field.store_now(thd, &mut table.record[0]);
}

/// The place of a column; the tables may have been made by another version.
pub fn column(table: &Table, name: &str) -> usize {
    let found = table
        .share
        .fields
        .iter()
        .position(|f| f.field_name.eq_ignore_ascii_case(name));
    found.unwrap_or_else(|| panic!("mysql.{} has a column {name}", table.share.table_name))
}

/// The columns from `first` on that are `ENUM('N','Y')`: `get_access`
fn privilege_columns(table: &Table, first: usize) -> impl Iterator<Item = usize> {
    let is_flag = |f: &Field| f.typelib().is_some_and(|t| t.names.len() == 2);
    let last = table.share.fields[first..].iter().take_while(|f| is_flag(f)).count();
    first..first + last
}

fn get_access(thd: &mut Thd, table: &Table, first: usize) -> Result<u64, Reported> {
    let mut access = 0;
    for (bit, field) in privilege_columns(table, first).enumerate() {
        if get_field(thd, table, field)?
            .first()
            .is_some_and(|c| c.eq_ignore_ascii_case(&b'Y'))
        {
            access |= 1 << bit;
        }
    }
    Ok(access)
}

/// `Y` or `N` for each of the privileges in the columns from `first` on.
fn put_access(thd: &mut Thd, table: &mut Table, first: usize, access: u64, revoke: bool) {
    let columns: Vec<_> = privilege_columns(table, first).enumerate().collect();
    for (_, field) in columns.into_iter().filter(|(bit, _)| access >> bit & 1 != 0) {
        put_field(thd, table, field, if revoke { b"N" } else { b"Y" });
    }
}

/// The rows of a table that `each` is to see: all of them, or those that begin with a key.
pub fn for_each_row(
    thd: &mut Thd,
    table: &mut Table,
    prefix: Option<&[(usize, &[u8])]>,
    mut each: impl FnMut(&mut Thd, &mut Table) -> Result<(), Reported>,
) -> Result<(), Reported> {
    let mut run = |thd: &mut Thd, table: &mut Table| {
        let mut key = Vec::new();
        let mut read = match prefix {
            None => {
                let begun = table.ha_rnd_init(thd, true);
                begun.and_then(|()| table.ha_rnd_next(thd))
            }
            Some(prefix) => {
                key = key_of(thd, table, prefix);
                let range = range_of(&key, prefix.len());
                let begun = table.ha_index_init(thd, 0, true);
                begun.and_then(|()| table.ha_index_read(thd, range))
            }
        };
        loop {
            match read {
                Ok(()) => each(thd, table)?,
                Err(HaError::END_OF_FILE | HaError::KEY_NOT_FOUND) => return Ok(()),
                Err(HaError::RECORD_DELETED) => {}
                Err(error) => return Err(acl_print_ha_error(thd, error)),
            }
            read = match prefix {
                None => table.ha_rnd_next(thd),
                Some(_) => table.ha_index_next_same(thd, &key),
            };
        }
    };
    let result = run(thd, table);
    let _ = table.ha_index_or_rnd_end();
    result
}

fn key_of(thd: &mut Thd, table: &mut Table, parts: &[(usize, &[u8])]) -> Vec<u8> {
    for (field, value) in parts {
        put_field(thd, table, *field, value);
    }
    let share = table.share.clone();
    let index = &share.keys[0];
    let length = index.key_part[..parts.len()]
        .iter()
        .map(|p| u32::from(p.store_length))
        .sum();
    let mut key = vec![0; length as usize];
    key_copy(&mut key, &table.record[0], &share.fields, index, length);
    key
}

fn range_of(key: &[u8], parts: usize) -> KeyRange<'_> {
    KeyRange {
        key,
        keypart_map: (1 << parts) - 1,
        flag: RkeyFunction::ReadKeyExact,
    }
}

/// Finds the row of a whole primary key, in the order of its parts; without one it has the default values and the key. `change` says what is to
/// be done with it: the start and the end of every `replace_…_table`.
pub fn modify_row(
    thd: &mut Thd,
    table: &mut Table,
    key: &[(usize, &[u8])],
    change: impl FnOnce(&mut Thd, &mut Table, bool) -> Result<RowChange, Reported>,
) -> Result<(), Reported> {
    table.restore_default_values();
    let image = key_of(thd, table, key);
    let exists = match table.ha_index_read_idx(thd, 0, 0, range_of(&image, key.len())) {
        Ok(()) => true,
        Err(HaError::KEY_NOT_FOUND | HaError::END_OF_FILE) => false,
        Err(error) => return Err(acl_print_ha_error(thd, error)),
    };
    if exists {
        table.store_record();
    } else {
        table.restore_default_values();
        key.iter()
            .for_each(|(field, value)| put_field(thd, table, *field, value));
    }
    let done = match change(thd, table, exists)? {
        RowChange::Nothing => Ok(()),
        RowChange::Write => table.ha_write_row(thd),
        RowChange::Update => table.ha_update_row(thd),
        RowChange::Delete => table.ha_delete_row(thd, 0),
    };
    match done {
        Ok(()) | Err(HaError::RECORD_IS_THE_SAME) => Ok(()),
        Err(error) => Err(acl_print_ha_error(thd, error)),
    }
}

/// Where the host and the user stand, in the order of the key.
fn account_columns(table: AclTable) -> [usize; 2] {
    match table {
        User | ProxiesPriv | DefaultRoles | RoleEdges | PasswordHistory => [0, 1],
        Db | TablesPriv | ColumnsPriv | ProcsPriv => [0, 2],
        // The user comes first in it.
        GlobalGrants => [1, 0],
    }
}

/// The beginning of the key of the rows of an account
fn account_key(table: AclTable, id: &AuthId) -> [(usize, &[u8]); 2] {
    let [host, user] = account_columns(table);
    let key = [(host, &id.host[..]), (user, &id.user[..])];
    if table == GlobalGrants { [key[1], key[0]] } else { key }
}

impl GrantTables {
    /// `open_grant_tables`, or with `write` false what `acl_reload` opens
    pub fn open(thd: &mut Thd, write: bool) -> Result<GrantTables, Reported> {
        if write && !is_initialized() {
            return Err(thd.my_error(ER_OPTION_PREVENTS_STATEMENT, &["--skip-grant-tables".into()]));
        }
        let names = ACL_TABLES.map(|(_, name, _)| name);
        let names = names.map(|name| TableName {
            db: "mysql".into(),
            table_name: name.into(),
        });
        let tables = open_and_lock_tables(thd, &names, write)?;
        let sql_mode = thd.variables.sql_mode;
        thd.variables.sql_mode &= !MODE_PAD_CHAR_TO_FULL_LENGTH;
        let mut tables = GrantTables { tables, sql_mode };
        if write && let Err(reported) = tables.check_intact(thd, true) {
            tables.close(thd);
            return Err(reported);
        }
        Ok(tables)
    }

    /// `Acl_table_intact::check`: a table that an older server made, or somebody changed, is told of in a warning; to who wants to
    /// change it, as an error.
    pub fn check_intact(&mut self, thd: &mut Thd, write: bool) -> Result<bool, Reported> {
        let mut is_intact = true;
        for (table, name, expected) in ACL_TABLES {
            let found = self.tables[table as usize].share.fields.len();
            if found < expected {
                let args = [
                    "mysql".into(),
                    name.into(),
                    (expected as u64).into(),
                    (found as u64).into(),
                ];
                if write {
                    return Err(thd.my_error(ER_COL_COUNT_DOESNT_MATCH_CORRUPTED_V2, &args));
                }
                thd.push_warning(Severity::Warning, ER_COL_COUNT_DOESNT_MATCH_CORRUPTED_V2, &args);
                is_intact = false;
            }
        }
        Ok(is_intact)
    }

    pub fn close(self, thd: &mut Thd) {
        thd.variables.sql_mode = self.sql_mode;
        close_locked_tables(thd, self.tables);
    }

    pub fn get(&mut self, table: AclTable) -> &mut Table {
        &mut self.tables[table as usize]
    }

    /// `acl_load`, `grant_load`, `populate_roles_caches`: all accounts.
    pub fn load(&mut self, thd: &mut Thd) -> Result<AclCaches, Reported> {
        let mut acl = AclCaches::default();
        for (table, ..) in ACL_TABLES {
            for_each_row(thd, &mut self.tables[table as usize], None, |thd, row| {
                add_row(thd, &mut acl, table, row)
            })?;
        }
        Ok(acl)
    }

    /// What is in memory of these accounts is read again.
    pub fn refresh(&mut self, thd: &mut Thd, acl: &mut AclCaches, ids: &[AuthId]) -> Result<(), Reported> {
        // The times of the rows are no part of what the statement does.
        let zone_used = thd.time_zone_used;
        let done = self.read_again(thd, acl, ids);
        thd.time_zone_used = zone_used;
        done
    }

    fn read_again(&mut self, thd: &mut Thd, acl: &mut AclCaches, ids: &[AuthId]) -> Result<(), Reported> {
        for id in ids {
            let old = acl.find_user(id).cloned();
            forget_account(acl, id);
            for (table, ..) in ACL_TABLES {
                let row = &mut self.tables[table as usize];
                if table == RoleEdges {
                    // The account may be either of the two.
                    for_each_row(thd, row, None, |thd, row| {
                        let [from, to] = edge(thd, row)?;
                        if from == *id || to == *id {
                            add_row(thd, acl, table, row)
                        } else {
                            Ok(())
                        }
                    })?;
                    continue;
                }
                for_each_row(thd, row, Some(&account_key(table, id)), |thd, row| {
                    add_row(thd, acl, table, row)
                })?;
            }
            if let (Some(old), Some(user)) = (old, acl.find_user_mut(id)) {
                let (was, is) = (old.password_locked_state, &mut user.password_locked_state);
                let same = was.failed_login_attempts == is.failed_login_attempts
                    && was.password_lock_time_days == is.password_lock_time_days;
                if same && was.is_active() {
                    *is = was;
                }
            }
        }
        acl.sort();
        Ok(())
    }

    /// Whether the account has a row, which somebody may have written without FLUSH PRIVILEGES.
    pub fn has_account(&mut self, thd: &mut Thd, id: &AuthId) -> Result<bool, Reported> {
        let mut is_found = false;
        let table = &mut self.tables[User as usize];
        for_each_row(thd, table, Some(&account_key(User, id)), |_, _| {
            is_found = true;
            Ok(())
        })?;
        Ok(is_found)
    }

    /// `handle_grant_table`: the rows of an account are deleted, or with `to` become those of another. Returns whether there were any.
    pub fn move_account(&mut self, thd: &mut Thd, id: &AuthId, to: Option<&AuthId>) -> Result<bool, Reported> {
        let mut is_found = false;
        for (which, ..) in ACL_TABLES {
            let columns: &[[usize; 2]] = match which {
                RoleEdges | DefaultRoles => &[[0, 1], [2, 3]],
                other => &[account_columns(other)],
            };
            // The rows are changed after they have been read: a changed key would be met again.
            let table = &mut self.tables[which as usize];
            let mut found = Vec::new();
            for_each_row(thd, table, None, |thd, row| {
                for [host, user] in columns {
                    if get_field(thd, row, *user)? == id.user
                        && system_charset_info.strcasecmp(&get_field(thd, row, *host)?, &id.host) == 0
                    {
                        row.position();
                        found.push(row.position.clone());
                        break;
                    }
                }
                Ok(())
            })?;
            is_found |= !found.is_empty();
            let result = move_rows(thd, table, &found, columns, id, to);
            let _ = table.ha_index_or_rnd_end();
            result.map_err(|error| acl_print_ha_error(thd, error))?;
        }
        Ok(is_found)
    }
}

/// The rows at these places go.
pub fn delete_rows(thd: &mut Thd, table: &mut Table, rows: &[Vec<u8>]) -> Result<(), Reported> {
    let result = move_rows(thd, table, rows, &[], &AuthId::default(), None);
    let _ = table.ha_index_or_rnd_end();
    result.map_err(|error| acl_print_ha_error(thd, error))
}

/// The rows go whose key begins so.
pub fn delete_rows_of(thd: &mut Thd, table: &mut Table, prefix: &[(usize, &[u8])]) -> Result<(), Reported> {
    let mut found = Vec::new();
    for_each_row(thd, table, Some(prefix), |_, row| {
        row.position();
        found.push(row.position.clone());
        Ok(())
    })?;
    delete_rows(thd, table, &found)
}

/// A password that must not come back soon.
pub fn insert_password_history(thd: &mut Thd, table: &mut Table, id: &AuthId, text: &[u8]) -> Result<(), Reported> {
    table.restore_default_values();
    put_field(thd, table, 0, &id.host);
    put_field(thd, table, 1, &id.user);
    put_now(thd, table, 2);
    put_field(thd, table, 3, text);
    table.ha_write_row(thd).map_err(|error| acl_print_ha_error(thd, error))
}

fn move_rows(
    thd: &mut Thd,
    table: &mut Table,
    rows: &[Vec<u8>],
    columns: &[[usize; 2]],
    id: &AuthId,
    to: Option<&AuthId>,
) -> HaResult<()> {
    if rows.is_empty() {
        return Ok(());
    }
    table.ha_rnd_init(thd, false)?;
    for row in rows {
        table.ha_rnd_pos(thd, 0, row)?;
        let Some(to) = to else {
            table.ha_delete_row(thd, 0)?;
            continue;
        };
        table.store_record();
        for [host, user] in columns {
            let own = |thd: &mut Thd, table: &Table| {
                Ok::<_, Reported>(get_field(thd, table, *user)? == id.user && get_field(thd, table, *host)? == id.host)
            };
            if own(thd, table).unwrap_or(false) {
                put_field(thd, table, *host, &to.host);
                put_field(thd, table, *user, &to.user);
            }
        }
        match table.ha_update_row(thd) {
            Ok(()) | Err(HaError::RECORD_IS_THE_SAME) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Everything of an account goes from memory.
fn forget_account(acl: &mut AclCaches, id: &AuthId) {
    let mine = |user: &[u8], host: &AclHost| user == id.user && host.is(&id.host);
    acl.users.retain(|u| !mine(&u.user, &u.host));
    acl.dbs.retain(|d| !mine(&d.user, &d.host));
    acl.proxies.retain(|p| !mine(&p.user, &p.host));
    for grants in [
        &mut acl.tables,
        &mut acl.functions,
        &mut acl.procedures,
        &mut acl.libraries,
    ] {
        grants.retain(|_, all| {
            all.retain(|g| !mine(&g.user, &g.host));
            !all.is_empty()
        });
    }
    acl.dynamic.remove(id);
    acl.restrictions.remove(id);
    acl.roles.granted.remove(id);
    acl.roles.granted.values_mut().for_each(|roles| {
        roles.remove(id);
    });
    acl.roles.default.remove(id);
}

/// A row of `role_edges`: the role, and who has it.
fn edge(thd: &mut Thd, table: &Table) -> Result<[AuthId; 2], Reported> {
    let mut id = |host: usize| {
        Ok(AuthId::new(
            get_field(thd, table, host + 1)?,
            get_field(thd, table, host)?,
        ))
    };
    Ok([id(0)?, id(2)?])
}

/// A row that was read takes its place in memory.
fn add_row(thd: &mut Thd, acl: &mut AclCaches, which: AclTable, table: &mut Table) -> Result<(), Reported> {
    let [host_column, user_column] = account_columns(which);
    let (host, user) = (get_field(thd, table, host_column)?, get_field(thd, table, user_column)?);
    let id = AuthId::new(&user[..], &host[..]);
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    match which {
        User => {
            if let Some((user, restrictions)) = read_user(thd, table, id)? {
                if !restrictions.is_empty() {
                    acl.restrictions.insert(user.id(), restrictions);
                }
                acl.users.push(user);
            }
        }
        Db => {
            let db = get_field(thd, table, 1)?;
            if db.is_empty() {
                log_err!(WARNING_LEVEL, ER_AUTHCACHE_DB_IGNORED_EMPTY_NAME);
                return Ok(());
            }
            let access = fix_rights_for_db(get_access(thd, table, 3)?);
            acl.dbs.push(AclDb {
                user,
                host: AclHost::new(&host),
                db: lower_case_table_name(&db).into_owned(),
                access,
            });
        }
        TablesPriv => {
            let (db, name) = (get_field(thd, table, 1)?, get_field(thd, table, 3)?);
            let privs = fix_rights_for_table(get_number(thd, table, 6)?.unwrap_or(0));
            let cols = fix_rights_for_column(get_number(thd, table, 7)?.unwrap_or(0));
            let host = AclHost::new(&host);
            acl.tables
                .entry((user.clone(), db.clone(), name.clone()))
                .or_default()
                .push(Grant {
                    user,
                    host,
                    db,
                    name,
                    privs,
                    cols,
                    ..Grant::default()
                });
        }
        ColumnsPriv => {
            let (db, name) = (get_field(thd, table, 1)?, get_field(thd, table, 3)?);
            let column = get_field(thd, table, 4)?;
            let rights = fix_rights_for_column(get_number(thd, table, 6)?.unwrap_or(0));
            let grants = acl.tables.get_mut(&(user, db, name));
            // Without a row in `tables_priv` it does not count.
            if let Some(grant) = grants.and_then(|all| all.iter_mut().find(|g| g.host.is(&host))) {
                grant.columns.insert(column, rights);
            }
        }
        ProcsPriv => {
            let (db, name) = (get_field(thd, table, 1)?, routine_name(&get_field(thd, table, 3)?));
            let kind = match get_number(thd, table, 4)?.unwrap_or(0) {
                1 => RoutineType::Function,
                2 => RoutineType::Procedure,
                3 => RoutineType::Library,
                _ => {
                    log_err!(
                        WARNING_LEVEL,
                        ER_AUTHCACHE_PROCS_PRIV_ENTRY_IGNORED_BAD_ROUTINE_TYPE,
                        &text(&name)
                    );
                    return Ok(());
                }
            };
            let privs = fix_rights_for_procedure(get_number(thd, table, 6)?.unwrap_or(0));
            if privs != 0 {
                let host = AclHost::new(&host);
                let grants = acl.routines_mut(kind).entry((user.clone(), db.clone(), name.clone()));
                grants.or_default().push(Grant {
                    user,
                    host,
                    db,
                    name,
                    privs,
                    ..Grant::default()
                });
            }
        }
        ProxiesPriv => acl.proxies.push(AclProxyUser {
            user,
            host: AclHost::new(&host),
            proxied_host: AclHost::new(&get_field(thd, table, 2)?),
            proxied_user: get_field(thd, table, 3)?,
            with_grant: get_number(thd, table, 4)?.unwrap_or(0) != 0,
        }),
        RoleEdges => {
            let ids = edge(thd, table)?;
            if ids.iter().any(|id| id.user.is_empty()) {
                log_err!(WARNING_LEVEL, ER_AUTHCACHE_ROLE_EDGES_IGNORED_EMPTY_NAME);
                return Ok(());
            }
            if let Some(unknown) = ids.iter().find(|id| acl.find_user(id).is_none()) {
                let name = text(&unknown.auth_str());
                log_err!(WARNING_LEVEL, ER_AUTHCACHE_ROLE_EDGES_UNKNOWN_AUTHORIZATION_ID, &name);
                return Ok(());
            }
            let with_admin = get_field(thd, table, 4)? == b"Y";
            acl.grant_role(&ids[0], &ids[1], with_admin);
        }
        DefaultRoles => {
            let role = AuthId::new(get_field(thd, table, 3)?, get_field(thd, table, 2)?);
            if id.user.is_empty() || role.user.is_empty() {
                log_err!(WARNING_LEVEL, ER_AUTHCACHE_DEFAULT_ROLES_IGNORED_EMPTY_NAME);
                return Ok(());
            }
            if let Some(unknown) = [&id, &role].into_iter().find(|id| acl.find_user(id).is_none()) {
                let name = text(&unknown.auth_str());
                log_err!(
                    WARNING_LEVEL,
                    ER_AUTHCACHE_DEFAULT_ROLES_UNKNOWN_AUTHORIZATION_ID,
                    &name
                );
                return Ok(());
            }
            acl.roles.default.entry(id).or_default().push(role);
        }
        GlobalGrants => {
            let privilege = text(&get_field(thd, table, 2)?).to_ascii_uppercase();
            if privilege.is_empty() {
                log_err!(WARNING_LEVEL, ER_EMPTY_PRIVILEGE_NAME_IGNORED);
                return Ok(());
            }
            let with_grant = get_field(thd, table, 3)? == b"Y";
            // One that no plugin has defined is defined by its being granted.
            if !DYNAMIC_PRIVILEGES.read().contains(&privilege) {
                DYNAMIC_PRIVILEGES.write().insert(privilege.clone());
            }
            acl.dynamic.entry(id).or_default().insert(privilege, with_grant);
        }
        PasswordHistory => {}
    }
    Ok(())
}

/// `Acl_table_user_reader::read_row`. `None`: the row is no account.
fn read_user(thd: &mut Thd, table: &Table, id: AuthId) -> Result<Option<(AclUser, Restrictions)>, Reported> {
    let name = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let by_name = |thd: &mut Thd, name: &str| get_field(thd, table, column(table, name));
    let is_yes = |value: Vec<u8>| value.first().is_some_and(|c| c.eq_ignore_ascii_case(&b'Y'));
    let mut access = get_access(thd, table, 2)? & GLOBAL_ACLS;
    for (privilege, acl) in [("Create_role_priv", CREATE_ROLE_ACL), ("Drop_role_priv", DROP_ROLE_ACL)] {
        if is_yes(by_name(thd, privilege)?) {
            access |= acl;
        }
    }
    let plugin = by_name(thd, "plugin")?;
    let auth_string = by_name(thd, "authentication_string")?;
    if plugin.is_empty() {
        log_err!(
            WARNING_LEVEL,
            ER_AUTHCACHE_USER_IGNORED_NEEDS_PLUGIN,
            &name(&id.user),
            &name(&id.host)
        );
        return Ok(None);
    }
    if plugins::find(&plugin).is_some_and(|p| !(p.validate_authentication_string)(&auth_string)) {
        let code = ER_AUTHCACHE_USER_IGNORED_INVALID_PASSWORD;
        log_err!(WARNING_LEVEL, code, &name(&id.user), &name(&id.host));
        return Ok(None);
    }
    let require = match &by_name(thd, "ssl_type")?[..] {
        b"" => Require::None,
        b"ANY" => Require::Ssl,
        b"X509" => Require::X509,
        _ => Require::Specified {
            cipher: by_name(thd, "ssl_cipher")?,
            issuer: by_name(thd, "x509_issuer")?,
            subject: by_name(thd, "x509_subject")?,
        },
    };
    let number = |thd: &mut Thd, name: &str| get_number(thd, table, column(table, name));
    let user_resource = UserResources {
        questions: number(thd, "max_questions")?.unwrap_or(0) as u32,
        updates: number(thd, "max_updates")?.unwrap_or(0) as u32,
        conn_per_hour: number(thd, "max_connections")?.unwrap_or(0) as u32,
        user_conn: number(thd, "max_user_connections")?.unwrap_or(0) as u32,
    };
    let changed = &table.share.fields[column(table, "password_last_changed")];
    let password_last_changed = match changed.is_null(&table.record[0]) {
        true => None,
        false => changed.val_datetime(thd, &table.record[0], Default::default())?,
    };
    let require_current = &table.share.fields[column(table, "Password_require_current")];
    let password_require_current = match require_current.is_null(&table.record[0]) {
        true => None,
        false => Some(is_yes(by_name(thd, "Password_require_current")?)),
    };
    let attributes = (UserAttributes::read(thd, table).ok()).and_then(|attributes| {
        let second = attributes.second_password().ok()?.to_vec();
        let (days, attempts) = attributes.password_lock().ok()?;
        Some((
            second,
            PasswordLockedState::new(days, attempts),
            attributes.restrictions().ok()?,
            attributes.metadata(),
        ))
    });
    let Some((second_auth_string, password_locked_state, mut restrictions, metadata)) = attributes else {
        thd.da().reset_status();
        let code = ER_WARNING_AUTHCACHE_INVALID_USER_ATTRIBUTES;
        log_err!(WARNING_LEVEL, code, &name(&id.user), &name(&id.host));
        return Ok(None);
    };
    let masks = [
        (DB_OP_ACLS, ER_WARN_INCORRECT_PRIVILEGE_FOR_DB_RESTRICTIONS),
        (access, ER_WARN_INVALID_DB_RESTRICTIONS),
    ];
    for (allowed, code) in masks {
        restrictions.retain(|db, mask| {
            if *mask & !allowed != 0 {
                let wrong = acl_names(*mask & !allowed).collect::<Vec<_>>().join(", ");
                let db = if db.is_empty() { b"<invalid_database>" } else { &db[..] };
                log_err!(WARNING_LEVEL, code, &name(&id.auth_str()), &wrong, &name(db));
                *mask &= allowed;
            }
            *mask != 0
        });
    }
    let user = AclUser {
        host: AclHost::new(&id.host),
        access,
        user_resource,
        require,
        plugin,
        auth_string,
        password_expired: is_yes(by_name(thd, "password_expired")?),
        password_last_changed,
        password_lifetime: number(thd, "password_lifetime")?.map(|days| days as u16),
        account_locked: is_yes(by_name(thd, "account_locked")?),
        password_history_length: number(thd, "Password_reuse_history")?.map(|n| n as u32),
        password_reuse_interval: number(thd, "Password_reuse_time")?.map(|n| n as u32),
        password_require_current,
        second_auth_string,
        password_locked_state,
        metadata,
        is_role: false,
        user: id.user,
    };
    Ok(Some((user, restrictions)))
}

/// `Acl_table_user_writer::update_privileges`
pub fn put_global_access(thd: &mut Thd, table: &mut Table, rights: u64, revoke: bool) {
    put_access(thd, table, 2, rights, revoke);
    for (name, acl) in [("Create_role_priv", CREATE_ROLE_ACL), ("Drop_role_priv", DROP_ROLE_ACL)] {
        if rights & acl != 0 {
            let field = column(table, name);
            put_field(thd, table, field, if revoke { b"N" } else { b"Y" });
        }
    }
}

/// The privileges in a row of `mysql.db`
pub fn get_db_access(thd: &mut Thd, table: &Table) -> Result<u64, Reported> {
    get_access(thd, table, 3)
}

pub fn put_db_access(thd: &mut Thd, table: &mut Table, rights: u64, revoke: bool) {
    put_access(thd, table, 3, rights, revoke);
}

/// `get_grantor`
pub fn grantor(thd: &Thd) -> Vec<u8> {
    let ctx = &thd.security_ctx;
    let (user, host) = match &thd.invoker {
        Some([user, host]) if thd.is_slave_thread() => (&user[..], &host[..]),
        _ => (&ctx.user[..], ctx.host_or_ip()),
    };
    [user, b"@", host].concat()
}
