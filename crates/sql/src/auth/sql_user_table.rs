// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/auth/sql_user_table.cc, sql/auth/acl_table_user.cc, sql/auth/role_tables.cc,
// sql/auth/dynamic_privilege_table.cc, sql/auth/sql_auth_cache.cc (acl_load, grant_load).

//! The tables of `mysql` that hold the accounts and privileges: how they are opened, and how their rows become `AclCaches`.
//!
//! A statement changes rows only; what is in memory is then read again from the rows of the accounts it touched. MySQL changes both.

use crate::mdl::MdlType;
use crate::sql_base::{OpenedTable, close_table, open_table};
use crate::table::TableName;
use auth::*;
use error_log::{WARNING_LEVEL, log_err, my_strerror};
use errors::*;
use handler::*;
use session::auth_acls::*;
use session::security_ctx::AuthId;
use session::{Reported, SqlMode, Thd, sql_mode::MODE_PAD_CHAR_TO_FULL_LENGTH};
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

const ACL_TABLES: [(AclTable, &str); 10] = [
    (User, "user"),
    (Db, "db"),
    (TablesPriv, "tables_priv"),
    (ColumnsPriv, "columns_priv"),
    (ProcsPriv, "procs_priv"),
    (ProxiesPriv, "proxies_priv"),
    (RoleEdges, "role_edges"),
    (DefaultRoles, "default_roles"),
    (GlobalGrants, "global_grants"),
    (PasswordHistory, "password_history"),
];

/// In the boxes in which the cache of open tables has them, so that none is copied.
#[allow(clippy::vec_box)]
pub type OpenSystemTables = Vec<Box<Table>>;

/// All of them, open and locked.
pub struct GrantTables {
    tables: OpenSystemTables,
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

/// Opens and locks tables of the server for itself: `open_and_lock_tables`. One that is missing is an error.
pub fn open_system_tables(thd: &mut Thd, names: &[&str], write: bool) -> Result<OpenSystemTables, Reported> {
    let (mdl_type, lock, how) = match write {
        true => (MdlType::SharedWrite, ThrLockType::Write, ExternalLock::Write),
        false => (MdlType::SharedReadOnly, ThrLockType::Read, ExternalLock::Read),
    };
    let mut tables = Vec::with_capacity(names.len());
    let mut opened = Ok(());
    for name in names {
        let name = TableName {
            db: "mysql".into(),
            table_name: name.to_string(),
        };
        match open_table(thd, &name, mdl_type) {
            Ok(OpenedTable::Table(table)) => tables.push(table),
            Ok(OpenedTable::View(_)) => {
                let args = [(&name.db).into(), (&name.table_name).into(), "BASE TABLE".into()];
                opened = Err(thd.my_error(ER_WRONG_OBJECT, &args));
            }
            Err(e) => opened = Err(e),
        }
        if opened.is_err() {
            break;
        }
    }
    let opened = opened.and_then(|()| lock_all(thd, &mut tables, lock, how));
    match opened {
        Ok(()) => Ok(tables),
        Err(e) => {
            close_system_tables(thd, tables);
            Err(e)
        }
    }
}

fn lock_all(thd: &mut Thd, tables: &mut [Box<Table>], lock: ThrLockType, how: ExternalLock) -> Result<(), Reported> {
    for table in tables.iter_mut() {
        table.lock_type = lock;
        // An engine that locks rows hears what is wanted before the statement begins (`get_lock_data`).
        table.file.store_lock(thd, lock);
        if let Err(error) = table.ha_external_lock(thd, how) {
            return Err(table.print_error(thd, error));
        }
        table.use_all_columns();
    }
    let mut data: Vec<_> = tables
        .iter_mut()
        .filter_map(|t| t.file.store_lock(thd, ThrLockType::Ignore))
        .collect();
    // `MYSQL_LOCK_IGNORE_TIMEOUT`
    match thr_multi_lock(thd, &mut data, u64::MAX) {
        ThrLockResult::Success => Ok(()),
        _ => {
            data.iter_mut().for_each(|d| d.lock_type = ThrLockType::Unlock);
            thd.check_killed()?;
            Err(thd.my_error(ER_LOCK_ABORTED, &[]))
        }
    }
}

pub fn close_system_tables(thd: &mut Thd, tables: OpenSystemTables) {
    for mut table in tables {
        let _ = table.ha_index_or_rnd_end();
        if table.state.lock_type != ExternalLock::Unlock {
            if let Some(lock) = table.file.store_lock(thd, ThrLockType::Ignore) {
                lock.unlock();
            }
            let _ = table.ha_external_lock(thd, ExternalLock::Unlock);
        }
        close_table(thd, table);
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
        let names = ACL_TABLES.map(|(_, name)| name);
        let tables = open_system_tables(thd, &names, write)?;
        let sql_mode = thd.variables.sql_mode;
        thd.variables.sql_mode &= !MODE_PAD_CHAR_TO_FULL_LENGTH;
        Ok(GrantTables { tables, sql_mode })
    }

    pub fn close(self, thd: &mut Thd) {
        thd.variables.sql_mode = self.sql_mode;
        close_system_tables(thd, self.tables);
    }

    pub fn get(&mut self, table: AclTable) -> &mut Table {
        &mut self.tables[table as usize]
    }

    /// `acl_load`, `grant_load`, `populate_roles_caches`: all accounts.
    pub fn load(&mut self, thd: &mut Thd) -> Result<AclCaches, Reported> {
        let mut acl = AclCaches::default();
        for (table, _) in ACL_TABLES {
            for_each_row(thd, &mut self.tables[table as usize], None, |thd, row| {
                add_row(thd, &mut acl, table, row)
            })?;
        }
        Ok(acl)
    }

    /// What is in memory of these accounts is read again.
    pub fn refresh(&mut self, thd: &mut Thd, acl: &mut AclCaches, ids: &[AuthId]) -> Result<(), Reported> {
        for id in ids {
            let old = acl.find_user(id).cloned();
            forget_account(acl, id);
            for (table, _) in ACL_TABLES {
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
                if same && was.is_active() && !(old.account_locked && !user.account_locked) {
                    *is = was;
                }
            }
        }
        acl.sort();
        Ok(())
    }

    /// `handle_grant_table`: the rows of an account are deleted, or with `to` become those of another.
    pub fn move_account(&mut self, thd: &mut Thd, id: &AuthId, to: Option<&AuthId>) -> Result<(), Reported> {
        for (which, _) in ACL_TABLES {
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
            let result = move_rows(thd, table, &found, columns, id, to);
            let _ = table.ha_index_or_rnd_end();
            result.map_err(|error| acl_print_ha_error(thd, error))?;
        }
        Ok(())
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
            if let Some(user) = read_user(thd, table, id)? {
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
fn read_user(thd: &mut Thd, table: &Table, id: AuthId) -> Result<Option<AclUser>, Reported> {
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
    let has_attributes = !table.share.fields[column(table, "User_attributes")].is_null(&table.record[0]);
    if has_attributes {
        // shortcut: a second password, exceptions and locks by failed logins need crate `json`; until it is there they do not count.
        log_err!(
            WARNING_LEVEL,
            ER_WARNING_AUTHCACHE_INVALID_USER_ATTRIBUTES,
            &name(&id.user),
            &name(&id.host)
        );
    }
    Ok(Some(AclUser {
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
        user: id.user,
        ..AclUser::default()
    }))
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
    [&ctx.user[..], b"@", ctx.host_or_ip()].concat()
}
