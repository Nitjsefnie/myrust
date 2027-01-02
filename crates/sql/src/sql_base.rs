// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_base.cc.

//! The tables that sessions have open: the descriptions of tables in use and the openings that wait for the next statement
//! (sql/table_cache.h), and the temporary tables of each session.

use crate::handler::table_storage_engine;
use crate::lock::{lock_table_names, table_lock};
use crate::mdl::{DEADLOCK_WEIGHT_DDL, DEADLOCK_WEIGHT_DML, MdlContext, MdlDuration, MdlType};
use crate::sql_foreign_key_constraint::fill_foreign_keys;
use crate::sql_handler::mysql_ha_flush;
use crate::sql_table::build_table_filename;
use crate::system_tables;
use crate::table::{TableName, same_ident, same_name};
use crate::table_generators::{open_generators, set_base_columns};
use dd::cache::name_for_key;
use dd::dd_table_share::{OpenAs, open_table_def};
use dd::{AbstractTable, DictionaryClient, Kind, TableHidden, View};
use error_log::{ERROR_LEVEL, log_err};
use errors::{
    ER_BAD_DB_ERROR, ER_CANT_EXECUTE_IN_READ_ONLY_TRANSACTION, ER_CANT_REOPEN_TABLE, ER_LOCK_DEADLOCK,
    ER_NO_SUCH_TABLE, ER_UNKNOWN_TABLE,
};
use handler::{HA_OPEN_FOR_REPAIR, ShareUse, Table, TableCategory, TableShare, TmpTableType};
use parking_lot::Mutex;
use session::{GLOBAL, Reported, Slot, Thd};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, LazyLock};

/// A table that a statement has opened.
pub enum OpenedTable {
    Table(Box<Table>),
    View(Arc<View>),
}

/// A description, and its openings that nobody uses.
struct CachedShare {
    share: Arc<TableShare>,
    /// In the boxes in which statements have them, so that none is copied.
    #[allow(clippy::vec_box)]
    free: Vec<Box<Table>>,
    used: u64,
}

type ShareKey = (Vec<u8>, Vec<u8>);

/// `table_def_cache`, `Table_cache_manager`
#[derive(Default)]
struct Definitions {
    shares: HashMap<ShareKey, CachedShare>,
    /// `has_old_version`: taken out while somebody had the table open.
    old: Vec<(ShareKey, Arc<TableShare>)>,
}

impl Definitions {
    fn remove(&mut self, key: &ShareKey) -> Option<CachedShare> {
        let cached = self.shares.remove(key)?;
        if cached.share.users.count() != 0 {
            self.old.push((key.clone(), cached.share.clone()));
        }
        Some(cached)
    }

    /// One that is still in use.
    fn old_version(&mut self, is_it: impl Fn(&ShareKey) -> bool) -> Option<Arc<TableShare>> {
        self.old.retain(|(_, share)| share.users.count() != 0);
        self.old
            .iter()
            .find(|(key, _)| is_it(key))
            .map(|(_, share)| share.clone())
    }
}

static DEFINITIONS: LazyLock<Mutex<Definitions>> = LazyLock::new(Mutex::default);
/// How many openings are free, of all tables.
static FREE_TABLES: AtomicUsize = AtomicUsize::new(0);

fn share_key(db: &str, table_name: &str) -> ShareKey {
    let name = |name| name_for_key(Kind::AbstractTable, name);
    (name(db), name(table_name))
}

/// `tdc_remove_table`: the next one that opens the table reads its description again. The caller has the exclusive lock on the name.
pub fn tdc_remove_table(db: &str, table_name: &str) {
    let cached = DEFINITIONS.lock().remove(&share_key(db, table_name));
    cached.into_iter().for_each(close_free);
}

fn close_free(mut cached: CachedShare) {
    FREE_TABLES.fetch_sub(cached.free.len(), Relaxed);
    for table in &mut cached.free {
        let _ = table.close();
    }
}

/// `!TABLE_SHARE::has_old_version`
pub fn is_current(share: &Arc<TableShare>) -> bool {
    let definitions = DEFINITIONS.lock();
    let cached = definitions.shares.get(&share_key(&share.db, &share.table_name));
    cached.is_some_and(|c| Arc::ptr_eq(&c.share, share))
}

/// `close_cached_tables`: closes these tables, or all, and waits until the other sessions have done so too.
pub fn close_cached_tables(thd: &mut Thd, names: Option<&[TableName]>) -> Result<(), Reported> {
    let names: Option<Vec<_>> = names.map(|names| names.iter().map(|n| share_key(&n.db, &n.table_name)).collect());
    let cached: Vec<CachedShare> = {
        let mut definitions = DEFINITIONS.lock();
        let all = || definitions.shares.keys().cloned().collect();
        let keys = names.clone().unwrap_or_else(all);
        keys.iter().filter_map(|key| definitions.remove(key)).collect()
    };
    cached.into_iter().for_each(close_free);
    let is_it = |key: &ShareKey| names.as_ref().is_none_or(|names| names.contains(key));
    loop {
        // Another session that flushes may wait for what a HANDLER has open here.
        mysql_ha_flush(thd);
        let Some(share) = DEFINITIONS.lock().old_version(is_it) else {
            return Ok(());
        };
        if !wait_for_old_version(thd, &share, DEADLOCK_WEIGHT_DDL)? {
            return Err(thd.my_error(ER_LOCK_DEADLOCK, &[]));
        }
    }
}

fn wait_for_old_version(thd: &mut Thd, share: &Arc<TableShare>, weight: u32) -> Result<bool, Reported> {
    let name = table_lock(&share.db, &share.table_name, MdlType::Shared, MdlDuration::Statement).key;
    MdlContext::wait_for_old_version(thd, name, share, weight)
}

/// `tdc_wait_for_old_version`
fn tdc_wait_for_old_version(thd: &mut Thd, key: &ShareKey) -> Result<(), Reported> {
    loop {
        let old = DEFINITIONS.lock().old_version(|of| of == key);
        // The new version does as well for who has the old one open already, or would wait in a circle: nobody has changed the table.
        let Some(share) = old.filter(|share| !share.users.threads().contains(&thd.shared.thread_id)) else {
            return Ok(());
        };
        if !wait_for_old_version(thd, &share, DEADLOCK_WEIGHT_DML)? {
            return Ok(());
        }
    }
}

/// `Open_table_definitions`, `Open_tables` that wait
pub fn cached_tables() -> (usize, usize) {
    (DEFINITIONS.lock().shares.len(), FREE_TABLES.load(Relaxed))
}

/// `list_open_tables`: the tables that are described here, with how many have each open.
pub fn list_open_tables() -> Vec<(String, String, u64)> {
    let definitions = DEFINITIONS.lock();
    let row = |share: &Arc<TableShare>| {
        let used = share.users.count() as u64;
        (share.db.clone(), share.table_name.clone(), used)
    };
    let old = definitions.old.iter().map(|(_, share)| share);
    let all = definitions.shares.values().map(|c| &c.share);
    all.chain(old.filter(|share| share.users.count() != 0))
        .map(row)
        .collect()
}

/// `get_table_category`
pub fn get_table_category(db: &str, table_name: &str) -> TableCategory {
    let is = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    if is(db, dd::bootstrapper::INFORMATION_SCHEMA_NAME) {
        return TableCategory::Information;
    }
    if is(db, dd::bootstrapper::PERFORMANCE_SCHEMA_DB_NAME) {
        return TableCategory::Performance;
    }
    if db != dd::bootstrapper::MYSQL_SCHEMA_NAME {
        return TableCategory::User;
    }
    if system_tables::is_dd_table(db, table_name) {
        return TableCategory::Dictionary;
    }
    match table_name.to_ascii_lowercase().as_str() {
        "general_log" | "slow_log" => TableCategory::Log,
        "slave_relay_log_info" | "slave_master_info" | "slave_worker_info" => TableCategory::RplInfo,
        "gtid_executed" => TableCategory::Gtid,
        "user" | "db" | "tables_priv" | "columns_priv" | "procs_priv" | "proxies_priv" | "role_edges"
        | "default_roles" | "global_grants" | "password_history" => TableCategory::AclTable,
        name if name == "proc"
            || ["help", "time", "event"]
                .iter()
                .any(|of| name.len() > 4 && name.starts_with(of)) =>
        {
            TableCategory::System
        }
        _ => TableCategory::User,
    }
}

/// `mysql.general_log` and `mysql.slow_log`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogTable {
    General,
    Slow,
}

impl LogTable {
    /// `is_log_table_enabled`
    pub fn is_enabled(self) -> bool {
        const LOG_TABLE: u64 = 1 << 2;
        let is_on = match self {
            LogTable::General => GLOBAL.general_log.get(),
            LogTable::Slow => GLOBAL.slow_query_log.get(),
        };
        is_on && GLOBAL.log_output.get() & LOG_TABLE != 0
    }
}

/// `check_if_log_table`
pub fn log_table(name: &TableName) -> Option<LogTable> {
    if !same_ident(&name.db, dd::bootstrapper::MYSQL_SCHEMA_NAME) {
        return None;
    }
    let is = |log: &str| same_ident(&name.table_name, log);
    (is("general_log").then_some(LogTable::General)).or(is("slow_log").then_some(LogTable::Slow))
}

/// `open_table`: the session's temporary table of the name, or the table or view of the dictionary with a lock on its name until the
/// transaction ends (`SharedRead` to read rows, `SharedWrite` to change them, `Shared` for the description alone). It is given back
/// by `close_table`.
pub fn open_table(thd: &mut Thd, name: &TableName, type_: MdlType) -> Result<OpenedTable, Reported> {
    open_table_with(thd, name, type_, 0)
}

/// The same with flags for the engine (`HA_OPEN_FOR_REPAIR`).
pub fn open_table_with(thd: &mut Thd, name: &TableName, type_: MdlType, flags: u32) -> Result<OpenedTable, Reported> {
    if let Some(place) = find_temporary_table(thd, &name.db, &name.table_name) {
        thd.thread_specific_used = true;
        return match thd.slot::<TemporaryTables>().tables[place].table.take() {
            Some(table) => Ok(OpenedTable::Table(Box::new(table))),
            None => Err(thd.my_error(ER_CANT_REOPEN_TABLE, &[(&name.table_name).into()])),
        };
    }
    open_base_table_with(thd, name, type_, flags)
}

/// `open_table` with `OT_BASE_ONLY`: a view does not see temporary tables.
pub fn open_base_table(thd: &mut Thd, name: &TableName, type_: MdlType) -> Result<OpenedTable, Reported> {
    open_base_table_with(thd, name, type_, 0)
}

fn open_base_table_with(thd: &mut Thd, name: &TableName, type_: MdlType, flags: u32) -> Result<OpenedTable, Reported> {
    // What SHOW reads of a temporary table is for SHOW alone.
    if name.db == dd::bootstrapper::INFORMATION_SCHEMA_NAME
        && name.table_name.starts_with("TMP_TABLE_")
        && thd.slot::<system_tables::TableStatistics>().temporary.is_none()
    {
        return Err(thd.my_error(ER_UNKNOWN_TABLE, &[(&name.table_name).into(), (&name.db).into()]));
    }
    // `is_write_lock_request`
    if type_ >= MdlType::SharedWrite && type_ != MdlType::SharedReadOnly {
        if thd.tx_read_only {
            return Err(thd.my_error(ER_CANT_EXECUTE_IN_READ_ONLY_TRANSACTION, &[]));
        }
        crate::global_read_lock::acquire_protection(thd)?;
    }
    let lock = table_lock(&name.db, &name.table_name, type_, MdlDuration::Transaction);
    MdlContext::acquire_lock(thd, &lock)?;
    // `MYSQL_OPEN_IGNORE_FLUSH`, for who only wants the description
    open_locked_table(thd, name, flags, type_ == MdlType::SharedHighPrio)
}

/// `open_log_table`: neither a global read lock nor a FLUSH that waits keeps the logs from their tables.
pub fn open_log_table(thd: &mut Thd, name: &TableName) -> Result<OpenedTable, Reported> {
    let type_ = MdlType::SharedWrite;
    let lock = table_lock(&name.db, &name.table_name, type_, MdlDuration::Transaction);
    MdlContext::acquire_lock(thd, &lock)?;
    open_locked_table(thd, name, 0, true)
}

/// The rest of `open_table`, when the lock on the name is there
fn open_locked_table(thd: &mut Thd, name: &TableName, flags: u32, ignore_flush: bool) -> Result<OpenedTable, Reported> {
    let key = share_key(&name.db, &name.table_name);
    let mut found = None;
    let mut definitions = DEFINITIONS.lock();
    if !definitions.old.is_empty() && !ignore_flush {
        drop(definitions);
        tdc_wait_for_old_version(thd, &key)?;
        definitions = DEFINITIONS.lock();
    }
    if let Some(cached) = definitions.shares.get_mut(&key) {
        cached.used = next_number();
        let in_use = ShareUse::new(cached.share.clone(), thd.shared.thread_id);
        if let Some(mut table) = cached.free.pop() {
            table.in_use = Some(in_use);
            FREE_TABLES.fetch_sub(1, Relaxed);
            thd.shared.status.table_open_cache_hits.add(1);
            if let Some(handle) = table.psi.handle() {
                handle.bind();
            }
            return Ok(OpenedTable::Table(table));
        }
        found = Some(in_use);
    }
    drop(definitions);
    let in_use = match found {
        Some(in_use) => in_use,
        None => match get_table_share(thd, name)? {
            Ok(in_use) => in_use,
            Err(view) => return Ok(OpenedTable::View(view)),
        },
    };
    thd.shared.status.table_open_cache_misses.add(1);
    let mut crashed = false;
    let opened = Table::open_or_crashed(thd, in_use.share().clone(), flags, &mut crashed);
    let mut table = match opened {
        Err(_) if crashed => {
            drop(in_use);
            auto_repair_table(thd, name)?;
            return open_locked_table(thd, name, flags, ignore_flush);
        }
        opened => opened?,
    };
    table.in_use = Some(in_use);
    open_generators(thd, &mut table)?;
    Ok(OpenedTable::Table(Box::new(table)))
}

/// `recover_from_failed_open` (`OT_REPAIR`), `auto_repair_table`: the engine repairs the table while nobody else has it.
fn auto_repair_table(thd: &mut Thd, name: &TableName) -> Result<(), Reported> {
    thd.da().reset_status();
    let savepoint = MdlContext::mdl_savepoint(thd);
    let repaired = lock_table_names(thd, std::slice::from_ref(name), false, true).and_then(|()| {
        // Before the lock was there somebody may have put a view in its place: the open that follows sees what it is now.
        let share = match get_table_share(thd, name)? {
            Ok(in_use) => in_use.share().clone(),
            Err(_) => return Ok(()),
        };
        let opened = Table::open(thd, share, HA_OPEN_FOR_REPAIR);
        let is_good = opened.is_ok_and(|mut table| {
            let (file, mut cx, _) = table.parts(thd);
            let is_good = !file.is_crashed() || file.check_and_repair(&mut cx);
            let _ = table.close();
            is_good
        });
        thd.da().reset_status();
        tdc_remove_table(&name.db, &name.table_name);
        if is_good {
            return Ok(());
        }
        log_err!(
            ERROR_LEVEL,
            errors::ER_FAILED_TO_REPAIR_TABLE,
            &name.db[..],
            &name.table_name[..]
        );
        Err(thd.my_error(errors::ER_NOT_KEYFILE, &[(&name.table_name).into()]))
    });
    MdlContext::rollback_to_savepoint(thd, savepoint);
    repaired
}

fn next_number() -> u64 {
    static NUMBER: AtomicU64 = AtomicU64::new(1);
    NUMBER.fetch_add(1, Relaxed)
}

/// `get_table_share`: reads the description, and keeps it for the others.
fn get_table_share(thd: &mut Thd, name: &TableName) -> Result<Result<ShareUse, Arc<View>>, Reported> {
    let computed = system_tables::find(&name.db, &name.table_name).map(AbstractTable::Table);
    let found = match computed {
        Some(table) => Some(table),
        None => DictionaryClient::acquire_abstract_table(thd, &name.db, &name.table_name)?,
    };
    let def = match found {
        Some(AbstractTable::View(view)) => return Ok(Err(view)),
        Some(AbstractTable::Table(def)) if def.hidden != TableHidden::HiddenSe => def,
        _ => {
            if name.db == dd::bootstrapper::INFORMATION_SCHEMA_NAME {
                let args = [(&name.table_name).into(), (&name.db).into()];
                return Err(thd.my_error(ER_UNKNOWN_TABLE, &args));
            }
            if DictionaryClient::acquire_schema(thd, &name.db)?.is_none() {
                return Err(thd.my_error(ER_BAD_DB_ERROR, &[(&name.db).into()]));
            }
            let args = [(&name.db).into(), (&name.table_name).into()];
            return Err(thd.my_error(ER_NO_SUCH_TABLE, &args));
        }
    };
    let hton = table_storage_engine(thd, &def)?;
    let number = next_number();
    let path = build_table_filename(&name.db, &name.table_name, "", 0);
    let how = OpenAs {
        db: &name.db,
        table_name: &name.table_name,
        path: &path,
        category: get_table_category(&name.db, &name.table_name),
        tmp_table: TmpTableType::NoTmpTable,
        table_map_id: number,
    };
    let share = open_table_def(thd, &def, &how, hton)?;
    let mut share = set_base_columns(thd, share)?;
    fill_foreign_keys(thd, &mut share, None)?;
    let share = Arc::new(share);
    let shares = &mut DEFINITIONS.lock().shares;
    if shares.len() >= GLOBAL.table_definition_cache.get() as usize {
        // The one that nobody has used for the longest time.
        let unused = shares.iter().filter(|(_, c)| c.share.users.count() == 0);
        let oldest = unused.min_by_key(|(_, c)| c.used).map(|(key, _)| key.clone());
        oldest
            .and_then(|key| shares.remove(&key))
            .into_iter()
            .for_each(close_free);
    }
    // Two sessions may have read it at the same time; one description serves both.
    let cached = shares
        .entry(share_key(&name.db, &name.table_name))
        .or_insert(CachedShare {
            share,
            free: Vec::new(),
            used: number,
        });
    Ok(Ok(ShareUse::new(cached.share.clone(), thd.shared.thread_id)))
}

/// `close_thread_table`, `release_table`: the statement is done with the table.
pub fn close_table(thd: &mut Thd, mut table: Box<Table>) {
    let _ = table.ha_reset();
    table.reset();
    let share = table.share.clone();
    let mut temporary = thd.slot::<TemporaryTables>().tables.iter_mut();
    if let Some(own) = temporary.find(|t| Arc::ptr_eq(&t.share, &share)) {
        own.table = Some(*table);
        return;
    }
    if FREE_TABLES.load(Relaxed) >= GLOBAL.table_open_cache.get() as usize {
        thd.shared.status.table_open_cache_overflows.add(1);
    } else if let Some(cached) = DEFINITIONS
        .lock()
        .shares
        .get_mut(&share_key(&share.db, &share.table_name))
        && Arc::ptr_eq(&cached.share, &share)
    {
        FREE_TABLES.fetch_add(1, Relaxed);
        if let Some(handle) = table.psi.handle() {
            handle.unbind();
        }
        table.in_use = None;
        cached.free.push(table);
        return;
    }
    let _ = table.close();
}

/// A temporary table of a session: it is open as long as it exists, and one statement uses it at a time.
pub struct TemporaryTable {
    pub share: Arc<TableShare>,
    /// The object that is in no dictionary (`TABLE_SHARE::tmp_table_def`).
    pub tmp_table_def: dd::Table,
    /// `None` while a statement has it.
    pub table: Option<Table>,
    /// `should_binlog_drop_if_temp`: the statement that made it stands in the log.
    pub binlog_drop: bool,
}

/// `THD::temporary_tables`, the newest first.
#[derive(Default)]
pub struct TemporaryTables {
    pub tables: Vec<TemporaryTable>,
    /// `THD::tmp_table`: counts them, for their files.
    pub number: u32,
}

impl Slot for TemporaryTables {}

/// `find_temporary_table`: the place in the list.
pub fn find_temporary_table(thd: &mut Thd, db: &str, table_name: &str) -> Option<usize> {
    let tables = &thd.slot::<TemporaryTables>().tables;
    let same = |t: &TemporaryTable| same_name(&t.share.db, db) && same_name(&t.share.table_name, table_name);
    tables.iter().position(same)
}
