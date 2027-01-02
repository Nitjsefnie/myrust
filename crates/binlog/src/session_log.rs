// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/binlog.cc (THD::binlog_…, binlog_hton), sql/log_event.cc (Rows_log_event, Query_log_event), sql/rpl_record.cc (pack_row),
// sql/handler.cc (binlog_log_row, write_locked_table_maps).

//! What a session does for the log while its statements run: the rows they change, their texts, and the end of the transaction.

use crate::binlog::{ToCommit, is_open, max_committed_timestamp, next_file_id, ordered_commit};
use crate::binlog_cache::{CacheData, CacheError, Limits, PendingRows, Position};
use crate::rpl_filter::db_ok;
use crate::rpl_gtid_state::{ends_in_log, save_owned_gtid, update_on_end};
use crate::table_map::{FieldImage, TableMapCache};
use crate::write_set::{Dependencies, WriteSet};
use binlog_event::control_events::{XaPrepareEvent, Xid};
use binlog_event::gtid::OwnedGtid;
use binlog_event::rows_event::*;
use binlog_event::statement_events::*;
use binlog_event::*;
use errors::*;
use handler::*;
use session::query_options::*;
use session::{GLOBAL, Reported, Slot, Sqlcom, Thd};
use std::sync::{Arc, LazyLock, OnceLock};

/// What a session has for the log: `binlog_cache_mngr`, and of `THD` what is the log's
#[derive(Default)]
pub struct SessionLog {
    stmt: CacheData,
    trx: CacheData,
    /// `is_current_stmt_binlog_format_row`
    pub row_format: bool,
    /// `binlog_local_stmt_filter`: the statement changes only tables that are in no log.
    pub local_stmt_filter: bool,
    /// The tables that the statement may change, with whether they have transactions: each gets its map before the first row.
    write_tables: Vec<(Arc<TableShare>, bool)>,
    /// Whether a table with transactions is among those that the statement may change, temporary ones too; `None`: it changes none.
    changes_trans: Option<bool>,
    /// `binlog_table_maps`: they stand in the cache.
    maps_written: bool,
    /// `binlog_accessed_db_names`, in order
    pub accessed_dbs: Vec<Vec<u8>>,
    /// `store_commit_parent`: what was committed when the last statement of the transaction ended
    commit_parent: Option<i64>,
    /// Savepoints of the transaction, by the engines' name for them, with how much the write set had
    savepoints: Vec<(String, Position, usize)>,
    /// What the rows are known by that the transaction has changed
    write_set: WriteSet,
    /// The transaction has changed rows of a table without transactions.
    changes_non_transactional: bool,
    /// The XA transaction of the session, as the log names it
    xa: Option<Xid>,
    /// What was seen in the statement, for its text: `INSERT_ID`, `LAST_INSERT_ID`, the seeds of `RAND`, user variables
    pub context: StatementContext,
    maps: TableMapCache,
    /// The image of a row is made here.
    row: Vec<u8>,
}

impl Slot for SessionLog {}

/// `add_to_binlog_accessed_dbs`
pub fn add_to_accessed_dbs(thd: &mut Thd, db: &[u8]) {
    let dbs = &mut thd.slot::<SessionLog>().accessed_dbs;
    // The last name stands first.
    if let Err(at) = dbs.binary_search_by(|d| db.cmp(d)) {
        dbs.insert(at, db.to_vec());
    }
}

/// What the events before the text of a statement say
#[derive(Default)]
pub struct StatementContext {
    pub insert_id: Option<u64>,
    pub last_insert_id: Option<u64>,
    pub rand_seeds: Option<[u64; 2]>,
    pub user_vars: Vec<UserVarEvent>,
}

/// Whether the session's statements come into the log
pub fn logs(thd: &Thd) -> bool {
    thd.variables.option_bits & OPTION_BIN_LOG != 0 && is_open()
}

/// `is_current_stmt_binlog_format_row`, of a statement that is logged
pub fn logs_rows(thd: &mut Thd) -> bool {
    logs(thd) && thd.slot::<SessionLog>().row_format
}

/// `BINLOG_FORMAT_ROW`
pub const BINLOG_FORMAT_ROW: u64 = 2;

/// `mark_columns_per_binlog_row_image`, when it is decided what the log gets. A session that has turned the log off marks them as well.
pub fn mark_row_image(thd: &mut Thd, table: &mut Table) {
    let by_row = match logs(thd) {
        true => logs_rows(thd),
        false => is_open() && thd.variables.binlog_format == BINLOG_FORMAT_ROW,
    };
    if by_row && !table.no_replicate {
        table.mark_columns_per_binlog_row_image(thd.variables.binlog_row_image);
    }
}

/// `stmt_cache_size`, …: the statement's cache comes first.
fn limits(trx: bool) -> Limits {
    match trx {
        true => Limits {
            cache_size: GLOBAL.binlog_cache_size.get(),
            max_cache_size: GLOBAL.max_binlog_cache_size.get(),
        },
        false => Limits {
            cache_size: GLOBAL.binlog_stmt_cache_size.get(),
            max_cache_size: GLOBAL.max_binlog_stmt_cache_size.get(),
        },
    }
}

/// `report_cache_write_error`
fn cache_failed(thd: &mut Thd, trx: bool, e: CacheError) -> Reported {
    match e {
        CacheError::Full if trx => thd.my_error(ER_TRANS_CACHE_FULL, &[]),
        CacheError::Full => thd.my_error(ER_STMT_CACHE_FULL, &[]),
        CacheError::Io(e) => {
            let text = error_log::my_strerror(&e);
            let args = ["binlog".into(), e.raw_os_error().unwrap_or(0).into(), (&text).into()];
            thd.my_error(ER_ERROR_ON_WRITE, &args)
        }
    }
}

/// `binlog_hton`: the log as one that takes part in the transaction. What is written of it is written in `commit` and `rollback` below.
#[derive(Debug)]
struct BinlogHton;

static HTON: LazyLock<Arc<dyn Handlerton>> = LazyLock::new(|| Arc::new(BinlogHton));

impl Handlerton for BinlogHton {
    fn name(&self) -> &'static str {
        "binlog"
    }
    fn comment(&self) -> &'static str {
        "This is a pseudo storage engine to represent the binlog in a transaction"
    }
    fn db_type(&self) -> u8 {
        // DB_TYPE_BINLOG
        8
    }
    fn create_handler(&self, _: bool) -> Box<dyn Handler> {
        unreachable!("it has no tables")
    }
    fn create_table(
        &self,
        _: &mut Thd,
        _: &str,
        _: &Arc<TableShare>,
        _: &HaCreateInfo,
        _: &mut dyn std::any::Any,
    ) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn delete_table(&self, _: &mut Thd, _: &str, _: &dyn std::any::Any) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    fn rename_table(
        &self,
        _: &mut Thd,
        _: &str,
        _: &str,
        _: &dyn std::any::Any,
        _: &mut dyn std::any::Any,
    ) -> HaResult<()> {
        Err(HaError::WRONG_COMMAND)
    }
    /// `binlog_rollback`: the log came into the transaction after the savepoint. Else the coordinator calls [`rollback`] itself.
    fn rollback(&self, thd: &mut Thd, all: bool) -> HaResult<()> {
        if thd.sql_command != Sqlcom::RollbackToSavepoint {
            return Ok(());
        }
        rollback(thd, all).map_err(|_| HaError::INTERNAL_ERROR)
    }
    /// `binlog_savepoint_set`: the statement itself stands in the log, since what comes after it may have to stay.
    fn savepoint_set(&self, thd: &mut Thd, name: &str) -> HaResult<()> {
        let mut query = b"SAVEPOINT ".to_vec();
        query.extend(quoted(name));
        write_query(thd, &query, true, true, 0).map_err(|_| HaError::INTERNAL_ERROR)?;
        let log = thd.slot::<SessionLog>();
        let pos = log.trx.position();
        log.savepoints.retain(|(n, ..)| n != name);
        log.savepoints.push((name.to_owned(), pos, log.write_set.hashes.len()));
        Ok(())
    }
    /// `binlog_savepoint_rollback`
    fn savepoint_rollback(&self, thd: &mut Thd, name: &str) -> HaResult<()> {
        if thd.slot::<SessionLog>().trx.cannot_rollback {
            let mut query = b"ROLLBACK TO ".to_vec();
            query.extend(quoted(name));
            return write_query(thd, &query, true, true, 0).map_err(|_| HaError::INTERNAL_ERROR);
        }
        let log = thd.slot::<SessionLog>();
        if let Some(i) = log.savepoints.iter().position(|(n, ..)| n == name) {
            log.savepoints.truncate(i + 1);
            log.trx.restore(log.savepoints[i].1);
            log.write_set.hashes.truncate(log.savepoints[i].2);
        }
        log.maps_written = false;
        Ok(())
    }
    fn savepoint_rollback_can_release_mdl(&self, thd: &mut Thd) -> bool {
        !thd.slot::<SessionLog>().trx.cannot_rollback
    }
}

/// The name of a savepoint as the statement has it, without what tells the levels of functions apart
fn quoted(name: &str) -> Vec<u8> {
    let name = name.split('\0').next().unwrap_or(name);
    format!("`{}`", name.replace('`', "``")).into_bytes()
}

fn header_of(thd: &Thd, type_code: LogEventType, flags: u16) -> Header {
    let when = (thd.start_time / 1_000_000) as u32;
    Header::new(type_code, when, thd.server_id, flags)
}

/// `mts_accessed_dbs`: the databases of the statement, or that they are not known
fn updated_db_names(thd: &mut Thd) -> Option<Option<Vec<Vec<u8>>>> {
    /// `MAX_DBS_IN_EVENT_MTS`
    const MAX_DBS: usize = 254;
    let dbs = &thd.slot::<SessionLog>().accessed_dbs;
    let is_known = dbs.len() <= MAX_DBS && !(dbs.len() == 1 && dbs[0].is_empty());
    (!dbs.is_empty()).then(|| is_known.then(|| dbs.clone()))
}

/// What a `Query_log_event` tells of the session: its constructor
fn query_event(thd: &mut Thd, query: &[u8], error_code: u16) -> QueryEvent {
    let dbs = updated_db_names(thd);
    let v = &thd.variables;
    const OPTIONS_WRITTEN_TO_BIN_LOG: u64 =
        OPTION_AUTO_IS_NULL | OPTION_NO_FOREIGN_KEY_CHECKS | OPTION_RELAXED_UNIQUE_CHECKS;
    let number = |c: session::charset::CollationId| c.0;
    let status = StatusVars {
        flags2: Some((v.option_bits & OPTIONS_WRITTEN_TO_BIN_LOG) as u32),
        sql_mode: Some(v.sql_mode),
        catalog: b"std".to_vec(),
        auto_increment: Some([v.auto_increment_increment as u16, v.auto_increment_offset as u16]),
        charset: Some([
            number(v.character_set_client),
            number(v.collation_connection),
            number(v.collation_server),
        ]),
        time_zone: match (thd.time_zone_used, &v.time_zone) {
            (true, Some(zone)) => zone.to_vec(),
            _ => Vec::new(),
        },
        lc_time_names: v.lc_time_names as u16,
        default_collation_for_utf8mb4: number(v.default_collation_for_utf8mb4),
        table_map_for_update: thd.table_map_for_update,
        microseconds: thd.query_start_usec_used.then_some((thd.start_time % 1_000_000) as u32),
        updated_db_names: dbs,
        ..StatusVars::default()
    };
    QueryEvent {
        thread_id: v.pseudo_thread_id,
        exec_time: (session::my_micro_time() / 1_000_000).saturating_sub(thd.start_time / 1_000_000) as u32,
        error_code,
        status,
        db: thd.db().map_or(Vec::new(), |db| db.to_vec()),
        query: query.to_vec(),
        load: None,
    }
}

/// `binlog_start_trans_and_stmt`: the log takes part in the statement, and its events begin with `BEGIN`.
fn start(thd: &mut Thd, trx: bool, begin: bool) -> Result<(), Reported> {
    let multi = thd.in_multi_stmt_transaction_mode();
    let log = thd.slot::<SessionLog>();
    if log.trx.prev_position.is_none() {
        log.trx.prev_position = Some(log.trx.position());
        if multi {
            trans_register_ha(thd, true, &HTON);
        }
        trans_register_ha(thd, false, &HTON);
        mark_trx_read_write(thd, &HTON);
    }
    let log = thd.slot::<SessionLog>();
    let cache = if trx { &log.trx } else { &log.stmt };
    if !begin || !cache.is_empty() {
        return Ok(());
    }
    let begin = match thd.slot::<SessionLog>().xa.as_ref().filter(|_| trx) {
        Some(xid) => format!("XA START {xid}").into_bytes(),
        None => b"BEGIN".to_vec(),
    };
    let event = query_event(thd, &begin, 0);
    put_query(thd, trx, &event, LOG_EVENT_SUPPRESS_USE_F)
}

fn put_query(thd: &mut Thd, trx: bool, event: &QueryEvent, flags: u16) -> Result<(), Reported> {
    let specific = if thd.thread_specific_used {
        LOG_EVENT_THREAD_SPECIFIC_F
    } else {
        0
    };
    let header = header_of(thd, event.type_code(), flags | specific);
    put(thd, trx, &header, |out| event.write_body(out))?;
    // The text stands for a change that no rollback takes back.
    let stays = thd.cannot_safely_rollback_stmt || thd.temp_tables_stmt != 0;
    thd.slot::<SessionLog>().trx.cannot_rollback |= trx && stays;
    Ok(())
}

fn put(thd: &mut Thd, trx: bool, header: &Header, body: impl FnOnce(&mut Vec<u8>)) -> Result<(), Reported> {
    let log = thd.slot::<SessionLog>();
    let cache = if trx { &mut log.trx } else { &mut log.stmt };
    let written = cache.write_event(limits(trx), header, body);
    written.map_err(|e| cache_failed(thd, trx, e))
}

/// `write_event` of a statement's text that belongs to a transaction
pub fn write_query(
    thd: &mut Thd,
    query: &[u8],
    trx: bool,
    suppress_use: bool,
    error_code: u16,
) -> Result<(), Reported> {
    write_query_of(thd, query, trx, suppress_use, error_code, None)
}

/// `log_loaded_block`: the file that LOAD DATA reads stands before its text. Gives the file's number.
pub fn write_loaded_file(thd: &mut Thd, data: &[u8], trx: bool) -> Result<u32, Reported> {
    /// `read_buff_size`
    const BLOCK: usize = 128 << 10;
    start(thd, trx, true)?;
    let file_id = next_file_id();
    let most = BLOCK.min(thd.variables.max_allowed_packet as usize);
    for (i, block) in data.chunks(most).enumerate() {
        let type_code = match i {
            0 => LogEventType::BEGIN_LOAD_QUERY_EVENT,
            _ => LogEventType::APPEND_BLOCK_EVENT,
        };
        let header = header_of(thd, type_code, 0);
        put(thd, trx, &header, |out| {
            out.extend(file_id.to_le_bytes());
            out.extend_from_slice(block);
        })?;
    }
    Ok(file_id)
}

/// `Delete_file_log_event`: nothing came of it.
pub fn write_delete_file(thd: &mut Thd, file_id: u32, trx: bool) -> Result<(), Reported> {
    let header = header_of(thd, LogEventType::DELETE_FILE_EVENT, 0);
    put(thd, trx, &header, |out| out.extend(file_id.to_le_bytes()))
}

/// `write_query`, and with `load` the text of a LOAD DATA whose file stands in the log
pub fn write_query_of(
    thd: &mut Thd,
    query: &[u8],
    trx: bool,
    suppress_use: bool,
    error_code: u16,
    load: Option<LoadQuery>,
) -> Result<(), Reported> {
    if !logs(thd) {
        return Ok(());
    }
    flush_pending(thd, false)?;
    start(thd, trx, true)?;
    let mut event = query_event(thd, query, error_code);
    event.load = load;
    let context = std::mem::take(&mut thd.slot::<SessionLog>().context);
    event.status.enable_cascade_triggers =
        may_cascade(thd.sql_command).then_some(thd.variables.enable_cascade_triggers);
    let intvar = |type_: u8, val: Option<u64>| val.map(|val| IntvarEvent { type_, val });
    let header = header_of(thd, LogEventType::INTVAR_EVENT, 0);
    for e in [
        intvar(LAST_INSERT_ID_EVENT, context.last_insert_id),
        intvar(INSERT_ID_EVENT, context.insert_id),
    ]
    .into_iter()
    .flatten()
    {
        put(thd, trx, &header, |out| e.write_body(out))?;
    }
    if let Some(seeds) = context.rand_seeds {
        let header = header_of(thd, LogEventType::RAND_EVENT, 0);
        put(thd, trx, &header, |out| {
            seeds.iter().for_each(|s| out.extend(s.to_le_bytes()))
        })?;
    }
    let header = header_of(thd, LogEventType::USER_VAR_EVENT, 0);
    for var in context.user_vars {
        put(thd, trx, &header, |out| var.write_body(out))?;
    }
    let log = thd.slot::<SessionLog>();
    let cache = if trx { &mut log.trx } else { &mut log.stmt };
    cache.with_sbr |= !suppress_use;
    put_query(
        thd,
        trx,
        &event,
        if suppress_use { LOG_EVENT_SUPPRESS_USE_F } else { 0 },
    )
}

/// What a DDL statement's event has beside its text
#[derive(Default)]
pub struct DdlEvent {
    pub suppress_use: bool,
    /// The statement is about this database, whatever the current one is.
    pub db: Option<Vec<u8>>,
    /// The statement is one of the dictionary's transaction, and of engines that take part in it.
    pub atomic: bool,
    pub explicit_defaults_ts: bool,
    pub require_primary_key: bool,
    pub table_encryption: bool,
    pub cascade_triggers: bool,
    pub thread_specific: bool,
    /// `binlog_invoker`: the replica has to know who gives the rights.
    pub names_invoker: bool,
    /// The rows of the new table come behind it, in the same transaction.
    pub begins: bool,
}

/// `write_bin_log`, of a statement that is a transaction of its own: it stands in the log without `BEGIN`.
pub fn write_ddl(thd: &mut Thd, query: &[u8], ddl: &DdlEvent, error_code: u16) -> Result<(), Reported> {
    if !logs(thd) || !db_ok(ddl.db.as_deref().or(thd.db().map(|db| &db[..]))) {
        return Ok(());
    }
    thd.thread_specific_used |= ddl.thread_specific;
    start(thd, ddl.atomic, ddl.begins)?;
    let ends_itself = ddl.atomic && !ddl.begins;
    let mut event = query_event(thd, query, error_code);
    if let Some(db) = &ddl.db {
        event.db.clone_from(db);
    }
    let v = &thd.variables;
    let status = &mut event.status;
    status.explicit_defaults_ts = ddl.explicit_defaults_ts.then_some(v.explicit_defaults_for_timestamp);
    status.sql_require_primary_key = ddl.require_primary_key.then_some(v.sql_require_primary_key);
    status.default_table_encryption = ddl.table_encryption.then_some(v.default_table_encryption);
    status.enable_cascade_triggers = ddl.cascade_triggers.then_some(v.enable_cascade_triggers);
    status.ddl_xid = ends_itself.then_some(thd.query_id);
    thd.slot::<SessionLog>().context = StatementContext::default();
    if ddl.names_invoker {
        let (user, host) = thd.default_definer();
        status.invoker = Some([user.to_vec(), host.to_vec()]);
    }
    let flags = if ddl.suppress_use { LOG_EVENT_SUPPRESS_USE_F } else { 0 };
    put_query(thd, ddl.atomic, &event, flags)?;
    let trx = &mut thd.slot::<SessionLog>().trx;
    trx.with_xid |= ends_itself;
    trx.with_sbr |= ddl.begins;
    Ok(())
}

/// `trans_has_updated_trans_table`
pub fn has_updated_trans_table(thd: &mut Thd) -> bool {
    !thd.slot::<SessionLog>().trx.is_empty()
}

/// Whether the statement changes a table with transactions; `None` when it changes none that the log knows.
pub fn changes_transactional_table(thd: &mut Thd) -> Option<bool> {
    let log = thd.slot::<SessionLog>();
    log.changes_trans.filter(|_| !log.local_stmt_filter)
}

/// The first AUTO_INCREMENT that the statement has made; 0 is none.
pub fn note_insert_id(thd: &mut Thd, id: u64) {
    thd.slot::<SessionLog>().context.insert_id = (id != 0).then_some(id);
}

/// The statement has asked for `LAST_INSERT_ID()` of the one before.
pub fn note_last_insert_id(thd: &mut Thd) {
    if !logs(thd) {
        return;
    }
    let id = thd.first_successful_insert_id_in_prev_stmt;
    thd.slot::<SessionLog>().context.last_insert_id.get_or_insert(id);
}

/// The statement calls `RAND()`, which goes on from there.
pub fn note_rand(thd: &mut Thd, seeds: [u32; 2]) {
    if logs(thd) {
        let noted = &mut thd.slot::<SessionLog>().context.rand_seeds;
        noted.get_or_insert(seeds.map(u64::from));
    }
}

/// `is_update_query`, of the statements that may read a user variable and come into the log
pub fn may_need_user_vars(thd: &Thd) -> bool {
    use Sqlcom::*;
    let changes = matches!(
        thd.sql_command,
        Insert
            | InsertSelect
            | Replace
            | ReplaceSelect
            | Update
            | UpdateMulti
            | Delete
            | DeleteMulti
            | Load
            | CreateTable
            | Call
    );
    logs(thd) && (changes || thd.in_sub_stmt != 0)
}

/// `get_var_with_binlog`: the statement reads a user variable, which the log tells before its text.
pub fn note_user_var(thd: &mut Thd, event: UserVarEvent) {
    let vars = &mut thd.slot::<SessionLog>().context.user_vars;
    if !vars.iter().any(|v| v.name == event.name) {
        vars.push(event);
    }
}

/// When the tables of a statement are locked: those whose rows it may change in the log, and `changes_trans`
pub fn set_write_tables(thd: &mut Thd, tables: Vec<(Arc<TableShare>, bool)>, changes_trans: Option<bool>) {
    let log = thd.slot::<SessionLog>();
    (log.write_tables, log.changes_trans) = (tables, changes_trans);
}

/// A statement that is rows already, as a replica gets it: they come into this server's log as rows.
pub fn log_rows_of(thd: &mut Thd, tables: Vec<(Arc<TableShare>, bool)>) {
    let log = thd.slot::<SessionLog>();
    log.write_tables = tables;
    (log.row_format, log.local_stmt_filter) = (true, false);
}

/// `binlog_log_row`: a row was written, changed or deleted. `before` and `after` are places in `table.record`.
fn log_row(thd: &mut Thd, table: &Table, before: Option<usize>, after: Option<usize>) -> Result<(), Reported> {
    if !logs(thd) {
        return Ok(());
    }
    let mut log = thd.take_slot_box::<SessionLog>();
    let result = match log.row_format && db_ok(Some(table.share.db.as_bytes())) {
        true => {
            // The rows of a new table come after the statement that makes it, which stands in the other cache when its engine has no transactions.
            let has_transactions = table.state.cached_table_flags & HA_NO_TRANSACTIONS == 0;
            let trx = has_transactions || thd.sql_command == Sqlcom::CreateTable;
            log.log_row(thd, table, trx, before, after)
        }
        false => Ok(()),
    };
    thd.put_slot_box(log);
    result
}

impl SessionLog {
    /// The transaction is over.
    fn forget_rows(&mut self) {
        self.write_set.clear();
        self.changes_non_transactional = false;
    }

    fn cache(&mut self, trx: bool) -> &mut CacheData {
        if trx { &mut self.trx } else { &mut self.stmt }
    }

    /// `write_locked_table_maps`
    fn write_maps(&mut self, thd: &mut Thd, table: &Table, trx: bool) -> Result<(), Reported> {
        self.maps_written = true;
        let mut tables = std::mem::take(&mut self.write_tables);
        if !tables.iter().any(|(share, _)| Arc::ptr_eq(share, &table.share)) {
            tables.push((table.share.clone(), trx));
        }
        let mut told = !thd.variables.binlog_rows_query_log_events;
        // A table whose rows are left out is not named either: the replica may not have it.
        for (share, trx) in tables.iter().filter(|(share, _)| db_ok(Some(share.db.as_bytes()))) {
            self.start_rows(thd, *trx)?;
            if !std::mem::replace(&mut told, true)
                && let Some(query) = thd.query().cloned()
            {
                let header = header_of(thd, LogEventType::ROWS_QUERY_LOG_EVENT, LOG_EVENT_IGNORABLE_F);
                self.put(thd, *trx, &header, |out| {
                    out.push(0);
                    out.extend_from_slice(&query);
                })?;
            }
            let header = header_of(thd, LogEventType::TABLE_MAP_EVENT, 0);
            let maps = &mut self.maps;
            let cache = if *trx { &mut self.trx } else { &mut self.stmt };
            let written = cache.write_event(limits(*trx), &header, |out| maps.write(share, out));
            written.map_err(|e| cache_failed(thd, *trx, e))?;
        }
        self.write_tables = tables;
        Ok(())
    }

    fn put(
        &mut self,
        thd: &mut Thd,
        trx: bool,
        header: &Header,
        body: impl FnOnce(&mut Vec<u8>),
    ) -> Result<(), Reported> {
        let written = self.cache(trx).write_event(limits(trx), header, body);
        written.map_err(|e| cache_failed(thd, trx, e))
    }

    /// `start`, while the slot is taken
    fn start_rows(&mut self, thd: &mut Thd, trx: bool) -> Result<(), Reported> {
        if self.trx.prev_position.is_none() || self.cache(trx).is_empty() {
            thd.put_slot(std::mem::take(self));
            let started = start(thd, trx, true);
            *self = thd.take_slot::<SessionLog>();
            started?;
        }
        Ok(())
    }

    fn log_row(
        &mut self,
        thd: &mut Thd,
        table: &Table,
        trx: bool,
        before: Option<usize>,
        after: Option<usize>,
    ) -> Result<(), Reported> {
        self.changes_non_transactional |= !trx;
        for record in [after, before].into_iter().flatten() {
            self.write_set.add_row(thd, table, &table.record[record]);
        }
        if !self.maps_written {
            self.write_maps(thd, table, trx)?;
        }
        let type_code = match (before, after) {
            (None, _) => LogEventType::WRITE_ROWS_EVENT,
            (_, None) => LogEventType::DELETE_ROWS_EVENT,
            _ => LogEventType::UPDATE_ROWS_EVENT,
        };
        let image = FieldImage::of(thd.variables.binlog_row_image);
        let most = GLOBAL.binlog_row_event_max_size.get() as usize;
        let pack = |columns: [&[u8]; 2], row: &mut Vec<u8>| {
            for (record, columns) in [(before, columns[0]), (after, columns[1])] {
                if let Some(record) = record {
                    crate::table_map::pack_row(&table.share, &table.record[record], columns, row);
                }
            }
        };
        let same = |p: &PendingRows| p.head.table_id == table.share.table_map_id && p.head.type_code == type_code;
        let mut row = std::mem::take(&mut self.row);
        row.clear();
        let pending = self.cache(trx).pending.as_mut().filter(|p| same(p));
        let (fits, columns) = match pending {
            // Whole rows of one table have the same columns each time: they are written where they belong.
            Some(p) if image == FieldImage::Full => {
                let before = p.event.len();
                pack([&p.head.columns_before, &p.head.columns_after], &mut p.event);
                if p.event.len() - LOG_EVENT_HEADER_LEN <= most {
                    self.row = row;
                    return Ok(());
                }
                row.extend_from_slice(&p.event[before..]);
                p.event.truncate(before);
                (false, None)
            }
            pending => {
                let columns = image.columns(table, before.is_some(), after.is_some());
                pack([&columns.0, &columns.1], &mut row);
                let fits = pending.is_some_and(|p| {
                    p.head.columns_before == columns.0
                        && p.head.columns_after == columns.1
                        && p.event.len() - LOG_EVENT_HEADER_LEN + row.len() <= most
                });
                (fits, Some(columns))
            }
        };
        if !fits {
            let (columns_before, columns_after) =
                columns.unwrap_or_else(|| image.columns(table, before.is_some(), after.is_some()));
            let width = self.maps.width(&table.share);
            let flushed = self.cache(trx).flush_pending_event(limits(trx), false);
            flushed.map_err(|e| cache_failed(thd, trx, e))?;
            let option = |bit: u64, flag: u16| if thd.variables.option_bits & bit != 0 { flag } else { 0 };
            let flags = option(OPTION_NO_FOREIGN_KEY_CHECKS, NO_FOREIGN_KEY_CHECKS_F)
                | option(OPTION_RELAXED_UNIQUE_CHECKS, RELAXED_UNIQUE_CHECKS_F)
                | if GLOBAL.innodb_native_foreign_keys.get() {
                    0
                } else {
                    USE_SQL_FOREIGN_KEY_F
                };
            let head = RowsEvent {
                type_code,
                table_id: table.share.table_map_id,
                flags,
                extra_row_info: Vec::new(),
                width,
                columns_before,
                columns_after,
                rows: Vec::new(),
            };
            let header = header_of(thd, type_code, 0);
            let cache = self.cache(trx);
            let mut event = cache.take_spare();
            write_event(&mut event, &header, |out| head.write_head(out));
            cache.with_rbr = true;
            cache.pending = Some(PendingRows { event, head });
        }
        if let Some(pending) = &mut self.cache(trx).pending {
            pending.event.extend_from_slice(&row);
        }
        self.row = row;
        Ok(())
    }
}

/// `binlog_flush_pending_rows_event`, of both caches
fn flush_pending(thd: &mut Thd, stmt_end: bool) -> Result<(), Reported> {
    for trx in [false, true] {
        let log = thd.slot::<SessionLog>();
        let flushed = log.cache(trx).flush_pending_event(limits(trx), stmt_end);
        flushed.map_err(|e| cache_failed(thd, trx, e))?;
    }
    Ok(())
}

/// A statement that has changed rows is at its end: `binlog_query` of `ROW_QUERY_TYPE`.
pub fn statement_ends(thd: &mut Thd) -> Result<(), Reported> {
    let log = thd.slot::<SessionLog>();
    log.maps_written = false;
    log.write_tables.clear();
    log.changes_trans = None;
    (log.row_format, log.local_stmt_filter) = (false, false);
    log.context = StatementContext::default();
    if log.stmt.pending.is_some() || log.trx.pending.is_some() {
        flush_pending(thd, true)?;
    }
    Ok(())
}

/// `clear_binlog_accessed_db_names`, after the statement is committed
pub fn forget_accessed_dbs(thd: &mut Thd) {
    thd.slot::<SessionLog>().accessed_dbs.clear();
}

/// `is_enable_cascade_triggers_needed`
fn may_cascade(command: Sqlcom) -> bool {
    use Sqlcom::*;
    matches!(
        command,
        Insert | Delete | DeleteMulti | Update | UpdateMulti | Replace | ReplaceSelect
    )
}

/// `ending_trans`: the end of the statement is the end of the transaction.
fn ending_trans(thd: &Thd, all: bool) -> bool {
    all || !thd.in_multi_stmt_transaction_mode()
}

/// `MYSQL_BIN_LOG::commit`: writes what the statement, or with `all` the transaction, has for the log, and commits in the engines. `two_phases`: an engine
/// has prepared the transaction under the number `xid`.
pub fn commit(
    thd: &mut Thd,
    all: bool,
    two_phases: Option<u64>,
    in_engines: impl FnOnce(&mut Thd) -> Result<(), Reported>,
) -> Result<(), Reported> {
    let ends = ending_trans(thd, all);
    let log = thd.slot::<SessionLog>();
    if !all {
        log.commit_parent = Some(max_committed_timestamp());
    }
    let (stmt, trx) = (!log.stmt.is_empty(), !log.trx.is_empty() && ends);
    if !stmt && !trx {
        log.trx.prev_position = None;
        if ends {
            log.forget_rows();
        }
        return in_engines(thd);
    }
    if stmt {
        finalize(thd, false, None)?;
    }
    if trx {
        let cache = &thd.slot::<SessionLog>().trx;
        let (ddl, has_statements) = (cache.with_xid, cache.with_sbr);
        let end = match two_phases {
            _ if ddl => None,
            Some(xid) => Some(End::Xid(xid)),
            // A new table without rows: the dictionary is what changes.
            None if has_statements && thd.sql_command == Sqlcom::CreateTable => Some(End::Xid(thd.query_id)),
            None => Some(End::Query(b"COMMIT")),
        };
        finalize(thd, true, end)?;
    }
    let done = write_out(thd, trx, in_engines);
    if ends {
        thd.slot::<SessionLog>().forget_rows();
    }
    done
}

/// XA START, and the end of such a transaction
pub fn set_xa(thd: &mut Thd, xid: Option<Xid>) {
    thd.slot::<SessionLog>().xa = xid;
}

/// XA PREPARE, or with `one_phase` the commit without it, of what the session has for the log
pub fn commit_xa(
    thd: &mut Thd,
    xid: Xid,
    one_phase: bool,
    in_engines: impl FnOnce(&mut Thd) -> Result<(), Reported>,
) -> Result<(), Reported> {
    if !logs(thd) || thd.slot::<SessionLog>().trx.is_empty() {
        return in_engines(thd);
    }
    let end = query_event(thd, format!("XA END {xid}").as_bytes(), 0);
    flush_pending(thd, true)?;
    put_query(thd, true, &end, LOG_EVENT_SUPPRESS_USE_F)?;
    finalize(thd, true, Some(End::Xa(XaPrepareEvent { one_phase, xid })))?;
    write_out(thd, true, in_engines)
}

/// XA COMMIT and XA ROLLBACK of a prepared transaction
pub fn second_phase_xa(
    thd: &mut Thd,
    query: &str,
    in_engines: impl FnOnce(&mut Thd) -> Result<(), Reported>,
) -> Result<(), Reported> {
    if !logs(thd) {
        return in_engines(thd);
    }
    let event = query_event(thd, query.as_bytes(), 0);
    put_query(thd, false, &event, LOG_EVENT_SUPPRESS_USE_F)?;
    finalize(thd, false, None)?;
    write_out(thd, false, in_engines)
}

/// The event that ends a transaction
enum End {
    Xa(XaPrepareEvent),
    Xid(u64),
    Query(&'static [u8]),
}

/// `binlog_cache_data::finalize`
fn finalize(thd: &mut Thd, trx: bool, end: Option<End>) -> Result<(), Reported> {
    let log = thd.slot::<SessionLog>();
    let ends_itself = log.cache(trx).with_xid || !trx && !log.stmt.with_rbr && log.stmt.events == 1;
    let flushed = log.cache(trx).flush_pending_event(limits(trx), true);
    flushed.map_err(|e| cache_failed(thd, trx, e))?;
    let end = end.or((!ends_itself).then_some(End::Query(b"COMMIT")));
    match end {
        Some(End::Xid(xid)) => {
            let header = header_of(thd, LogEventType::XID_EVENT, 0);
            put(thd, trx, &header, |out| out.extend(xid.to_le_bytes()))?;
        }
        Some(End::Xa(e)) => {
            let header = header_of(thd, LogEventType::XA_PREPARE_LOG_EVENT, 0);
            put(thd, trx, &header, |out| e.write_body(out))?;
        }
        Some(End::Query(query)) => {
            let event = query_event(thd, query, 0);
            put_query(thd, trx, &event, LOG_EVENT_SUPPRESS_USE_F)?;
        }
        None => {}
    }
    let log = thd.slot::<SessionLog>();
    // `shall_compress`
    let has_rows_only = !log.cache(trx).with_sbr && log.cache(trx).with_rbr && !log.changes_non_transactional;
    if has_rows_only && thd.variables.binlog_transaction_compression && !thd.cannot_safely_rollback_stmt {
        let header = header_of(thd, LogEventType::TRANSACTION_PAYLOAD_EVENT, 0);
        let compressed = thd.slot::<SessionLog>().cache(trx).compress(limits(trx), &header);
        compressed.map_err(|e| cache_failed(thd, trx, e))?;
    }
    thd.slot::<SessionLog>().cache(trx).finalized = true;
    Ok(())
}

/// `is_trx_unsafe_for_parallel_slave`. What ALTER TABLE does to the partitions themselves is one, too; a replica waits there anyhow.
fn is_unsafe_for_parallel_replica(command: Sqlcom) -> bool {
    use Sqlcom::*;
    matches!(command, Analyze | Repair | Optimize | CreateDb | AlterDb | DropDb)
}

/// `ordered_commit` with the caches of the session
fn write_out(
    thd: &mut Thd,
    with_trx: bool,
    in_engines: impl FnOnce(&mut Thd) -> Result<(), Reported>,
) -> Result<(), Reported> {
    const BINLOG_FORMAT_ROW: u64 = 2;
    let command = thd.sql_command;
    let has_statements = command == Sqlcom::CreateTable || thd.variables.binlog_format != BINLOG_FORMAT_ROW;
    let log = thd.slot::<SessionLog>();
    // BEGIN and its end
    let is_empty = log.stmt.is_empty() && log.trx.events == 2;
    let dependencies = Dependencies {
        last_committed: log.commit_parent.unwrap_or_else(max_committed_timestamp),
        write_set: match with_trx {
            true => std::mem::take(&mut log.write_set),
            // The transaction goes on, and has changed these rows, too.
            false => log.write_set.clone(),
        },
        blocks: is_unsafe_for_parallel_replica(command),
        has_statements,
        is_empty,
    };
    if with_trx {
        log.commit_parent = None;
    }
    let stmt = std::mem::take(&mut log.stmt);
    let trx = if with_trx {
        std::mem::take(&mut log.trx)
    } else {
        CacheData::default()
    };
    for (cache, uses, disk) in [(&stmt, 2, 3), (&trx, 0, 1)] {
        if cache.finalized {
            count_use(uses);
            if cache.storage.uses_disk() {
                count_use(disk);
            }
        }
    }
    let to_commit = ToCommit {
        caches: [stmt, trx],
        dependencies,
    };
    let ([stmt, trx], write_set, result) = ordered_commit(thd, to_commit, in_engines);
    let log = thd.slot::<SessionLog>();
    log.stmt = stmt;
    if with_trx {
        (log.trx, log.write_set) = (trx, write_set);
        log.savepoints.clear();
    } else {
        log.trx.prev_position = None;
    }
    result
}

/// `gtid_end_transaction`: a statement that ends a transaction has had nothing for the log. A GTID that was given for it stands there all the same.
pub fn gtid_end_transaction(thd: &mut Thd) -> Result<(), Reported> {
    if !matches!(thd.owned_gtid, OwnedGtid::Gtid(_)) {
        update_on_end(thd, true);
        return Ok(());
    }
    if !ends_in_log(thd) {
        let saved = save_owned_gtid(thd);
        update_on_end(thd, saved.is_ok());
        return saved;
    }
    if !logs(thd) {
        return Ok(());
    }
    let begin = query_event(thd, b"BEGIN", 0);
    put_query(thd, true, &begin, LOG_EVENT_SUPPRESS_USE_F)?;
    finalize(thd, true, Some(End::Query(b"COMMIT")))?;
    write_out(thd, true, |_| Ok(()))
}

/// `Binlog_cache_use` and its kind
fn count_use(which: usize) {
    let s = &session::status_vars::GLOBAL_STATUS;
    let counters = [
        &s.binlog_cache_use,
        &s.binlog_cache_disk_use,
        &s.binlog_stmt_cache_use,
        &s.binlog_stmt_cache_disk_use,
    ];
    counters[which].add(1);
}

/// `MYSQL_BIN_LOG::rollback`: the engines have rolled back. What tables without transactions keep is written all the same.
pub fn rollback(thd: &mut Thd, all: bool) -> Result<(), Reported> {
    let ends = ending_trans(thd, all);
    let (temp_tables, unsafe_stmt) = (thd.temp_tables_stmt, thd.cannot_safely_rollback_stmt);
    let is_statement_format = thd.variables.binlog_format == 1;
    let log = thd.slot::<SessionLog>();
    if log.stmt.is_empty() && log.trx.is_empty() {
        log.trx.prev_position = None;
        return Ok(());
    }
    if thd.sql_command == Sqlcom::CreateTable {
        // The table is gone, and the statement that made it stands in the cache of what stays.
        thd.slot::<SessionLog>().stmt.reset();
    }
    let log = thd.slot::<SessionLog>();
    let mut logged = false;
    if !log.stmt.is_empty() {
        finalize(thd, false, None)?;
        logged = true;
    }
    let log = thd.slot::<SessionLog>();
    let mut with_trx = false;
    if ends {
        if log.trx.cannot_rollback && !log.trx.is_empty() {
            finalize(thd, true, Some(End::Query(b"ROLLBACK")))?;
            (logged, with_trx) = (true, true);
        } else {
            let (is_used, uses_disk) = (!log.trx.is_empty(), log.trx.storage.uses_disk());
            log.trx.reset();
            log.savepoints.clear();
            log.forget_rows();
            log.commit_parent = None;
            if is_used {
                count_use(0);
                if uses_disk {
                    count_use(1);
                }
            }
        }
    } else {
        // A temporary table that was made or dropped, or a table without transactions: the text of the statement stays.
        let stays = temp_tables != 0 || unsafe_stmt && is_statement_format;
        if let Some(pos) = log.trx.prev_position.filter(|_| !stays) {
            log.trx.restore(pos);
        }
        log.trx.prev_position = None;
    }
    log_maps_gone(thd);
    match logged {
        true => write_out(thd, with_trx, |_| Ok(())),
        false => Ok(()),
    }
}

fn log_maps_gone(thd: &mut Thd) {
    thd.slot::<SessionLog>().maps_written = false;
}

/// Writes what stands beside the transaction, in the middle of a statement.
pub fn commit_statement_cache(thd: &mut Thd) -> Result<(), Reported> {
    if thd.slot::<SessionLog>().stmt.is_empty() {
        return Ok(());
    }
    finalize(thd, false, None)?;
    write_out(thd, false, |_| Ok(()))
}

/// The session ends: `binlog_close_connection`.
pub fn close_connection(thd: &mut Thd) {
    thd.take_slot::<SessionLog>();
}

/// Once, at the start
pub fn init() {
    static DONE: OnceLock<()> = OnceLock::new();
    DONE.get_or_init(|| {
        let _ = handler::BINLOG_LOG_ROW.set(log_row);
    });
}
