// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_class.h, sql/sql_class.cc.

use crate::command::EnumServerCommand;
use crate::query_options::{OPTION_BEGIN, OPTION_NOT_AUTOCOMMIT, OPTION_SQL_NOTES};
use crate::security_ctx::{SKIP_GRANTS_HOST, SecurityContext};
use crate::sql_command::Sqlcom;
use crate::sql_error::*;
use crate::sql_mode::{MODE_STRICT_ALL_TABLES, MODE_STRICT_TRANS_TABLES};
use crate::stages::Stage;
use crate::status_vars::SessionStatus;
use crate::system_variables::SystemVariables;
use crate::thd_manager::CONNECTION_EVENTS_LOOP_ABORTED;
use binlog_event::gtid::{GtidSpecification, OwnedGtid};
use errors::Arg;
use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// `THD::killed_state`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum KilledState {
    NotKilled = 0,
    KillConnection = 1,
    KillQuery = 2,
    KillTimeout = 3,
}

/// `enum_check_fields`: what a value that a field cannot hold as it is does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CheckFields {
    #[default]
    Ignore,
    Warn,
    /// As `Warn`, but NULL for a NOT NULL column is an error.
    ErrorForNull,
}

/// `enum_thread_type`: whose the session is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThreadType {
    #[default]
    NonSystem,
    SlaveIo,
    SlaveSql,
    NdbclusterBinlog,
    EventScheduler,
    EventWorker,
    InfoRepository,
    SlaveWorker,
    CompressGtidTable,
    Background,
    DdInitialize,
    DdRestart,
    ServerInitialize,
    InitFile,
    ServerUpgrade,
}

type Callback = Arc<dyn Fn() + Send + Sync>;

/// What a connection with TLS has agreed on
#[derive(Clone, Debug)]
pub struct SslInfo {
    pub version: String,
    /// By OpenSSL's name
    pub cipher: String,
    /// A session from before was taken up again.
    pub is_reused: bool,
    /// Issuer and subject of the client's certificate, which was checked
    pub peer: Option<(String, String)>,
}

/// `LOCK_thd_data` and what it protects.
#[derive(Clone, Default)]
pub struct ThdData {
    pub db: Option<Arc<[u8]>>,
    pub query: Option<Arc<[u8]>>,
    pub user: Vec<u8>,
    pub host: Vec<u8>,
    pub ip: Vec<u8>,
    pub peer_port: u16,
    /// `is_a_srv_session`: a plugin has opened it.
    pub is_srv_session: bool,
    /// A session of a plugin whose client uses TLS, which the server itself knows nothing of.
    pub plugin_has_tls: bool,
    /// How the packets of the connection are compressed: algorithm and level.
    pub compression: Option<(&'static str, u32)>,
    pub priv_user: Vec<u8>,
    pub priv_host: Vec<u8>,
    /// The global privileges, which decide who may kill the session.
    pub master_access: u64,
    /// Has the dynamic privilege SYSTEM_USER, CONNECTION_ADMIN.
    pub system_user: bool,
    pub connection_admin: bool,
    /// `active_vio`: closes the connection to the client in both directions, so that a read or write on it ends.
    pub active_vio: Option<Callback>,
    /// Asks whether the client is still there; `None` for a session without one.
    pub is_connected: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// `current_cond`: wakes the session where it waits; see `ThdShared::enter_cond`.
    pub current_cond: Option<Callback>,
    /// The TLS of the connection, if it has one
    pub ssl: Option<SslInfo>,
    /// `kill_immunizer`: while it is `Some`, a kill is remembered here and does nothing yet.
    pub kill_immunizer: Option<Option<KilledState>>,
}

impl ThdData {
    /// The name that the process list shows. Who has logged in without one has an account with a host.
    pub fn user_name(&self) -> &[u8] {
        match self.user.is_empty() && self.priv_host.is_empty() {
            true => b"unauthenticated user",
            false => &self.user,
        }
    }

    /// `host_or_ip` of its account, as far as it is known by name
    pub fn host_or_ip(&self) -> &[u8] {
        match self.priv_host == SKIP_GRANTS_HOST {
            true => b"",
            false => &self.host,
        }
    }
}

/// What other threads see of a session.
pub struct ThdShared {
    pub thread_id: u32,
    pub status: SessionStatus,
    killed: AtomicU8,
    command: AtomicU8,
    stage: AtomicU16,
    /// `NET::reading_or_writing`: 1 and 2.
    pub rw_status: AtomicU8,
    /// `m_server_idle`: it waits for a command.
    pub server_idle: AtomicBool,
    /// `start_time`, in microseconds since 1970.
    start_time: AtomicU64,
    /// No connection of a client (`system_thread`).
    pub system_thread: bool,
    pub data: Mutex<ThdData>,
}

impl ThdShared {
    pub fn new(thread_id: u32) -> ThdShared {
        ThdShared {
            thread_id,
            status: SessionStatus::new(),
            killed: AtomicU8::new(0),
            command: AtomicU8::new(EnumServerCommand::Connect as u8),
            stage: AtomicU16::new(Stage::NONE.0),
            rw_status: AtomicU8::new(0),
            server_idle: AtomicBool::new(false),
            start_time: AtomicU64::new(0),
            system_thread: false,
            data: Mutex::default(),
        }
    }

    /// The session of a thread of the server.
    pub fn new_system(thread_id: u32) -> ThdShared {
        ThdShared {
            system_thread: true,
            command: AtomicU8::new(EnumServerCommand::Sleep as u8),
            ..ThdShared::new(thread_id)
        }
    }

    pub fn killed(&self) -> KilledState {
        match self.killed.load(Relaxed) {
            0 => KilledState::NotKilled,
            1 => KilledState::KillConnection,
            2 => KilledState::KillQuery,
            _ => KilledState::KillTimeout,
        }
    }

    pub fn set_killed(&self, state: KilledState) {
        self.killed.store(state as u8, Relaxed);
    }

    pub fn command(&self) -> EnumServerCommand {
        EnumServerCommand::from_byte(self.command.load(Relaxed))
    }

    pub fn set_command(&self, command: EnumServerCommand) {
        self.command.store(command as u8, Relaxed);
    }

    /// `proc_info`
    pub fn stage(&self) -> Stage {
        Stage(self.stage.load(Relaxed))
    }

    /// `thread_state_info`. Of a statement that no stage is known of, the one that takes its time
    pub fn state_info(&self) -> Option<&'static str> {
        let is_busy = matches!(
            self.command(),
            EnumServerCommand::Query | EnumServerCommand::StmtExecute
        );
        let executing = crate::stages::stage_executing.name();
        self.stage().name().or(executing.filter(|_| is_busy))
    }

    pub fn start_time(&self) -> u64 {
        self.start_time.load(Relaxed)
    }

    pub fn data(&self) -> MutexGuard<'_, ThdData> {
        self.data.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `THD::awake`: kills the session or its statement, and wakes it where it waits.
    pub fn awake(&self, state: KilledState) {
        let mut data = self.data();
        if let Some(saved) = &mut data.kill_immunizer {
            *saved = Some(state);
            return;
        }
        if !(self.server_idle.load(Relaxed) && state == KilledState::KillQuery) {
            self.set_killed(state);
        }
        if state == KilledState::KillConnection
            && let Some(shutdown) = data.active_vio.take()
        {
            shutdown();
        }
        let wake = data.current_cond.clone();
        drop(data);
        if state == KilledState::KillTimeout {
            self.status.max_execution_time_exceeded.add(1);
        }
        if let Some(wake) = wake {
            wake();
        }
    }

    /// `Set_kill_conn`: the server stops. Who is at work ends when its client has the answer, who waits for a statement at once.
    pub fn wind_up(&self) {
        if self.command() == EnumServerCommand::Sleep {
            return self.disconnect();
        }
        let mut data = self.data();
        match &mut data.kill_immunizer {
            Some(saved) => *saved = Some(KilledState::KillConnection),
            None => self.set_killed(KilledState::KillConnection),
        }
        let wake = data.current_cond.clone().filter(|_| data.kill_immunizer.is_none());
        drop(data);
        if let Some(wake) = wake {
            wake();
        }
    }

    /// `THD::disconnect`, when the server stops.
    pub fn disconnect(&self) {
        let mut data = self.data();
        match &mut data.kill_immunizer {
            Some(saved) => *saved = Some(KilledState::KillConnection),
            None => {
                self.set_killed(KilledState::KillConnection);
                if let Some(shutdown) = data.active_vio.take() {
                    shutdown();
                }
            }
        }
    }

    /// `ENTER_COND`: until `exit_cond`, a kill calls `wake`, which has to take the lock the session waits with and to
    /// notify its condition variable. Ask `killed` under that lock before each wait.
    pub fn enter_cond(&self, wake: impl Fn() + Send + Sync + 'static) {
        self.data().current_cond = Some(Arc::new(wake));
    }

    pub fn ssl(&self) -> Option<SslInfo> {
        self.data().ssl.clone()
    }

    pub fn exit_cond(&self) {
        self.data().current_cond = None;
    }
}

/// `Internal_error_handler`: sees a condition before the diagnostics area does, may change its severity, and swallows it by returning `true`.
pub trait InternalErrorHandler {
    /// It is asked about the statement with IGNORE only, not about those of a trigger that it fires.
    fn is_for_ignore(&self) -> bool {
        false
    }
    fn handle_condition(&mut self, condition: &mut SqlCondition) -> bool;
    fn as_any(self: Box<Self>) -> Box<dyn Any>;
}

/// A part of a session that belongs to a higher crate (open tables, transaction, prepared statements), found by its type.
pub trait Slot: Any + Default {}

/// `rli_fake`: BINLOG has described a log to the session.
#[derive(Default)]
pub struct ReplaysLog(pub bool);

impl Slot for ReplaysLog {}

/// A type's number is a hash already.
#[derive(Default)]
struct TypeIdHasher(u64);

impl Hasher for TypeIdHasher {
    fn write(&mut self, bytes: &[u8]) {
        bytes
            .iter()
            .for_each(|b| self.0 = self.0.rotate_left(8) ^ u64::from(*b));
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = n;
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

/// Bits of [`Thd::temp_tables_stmt`]
pub const CREATED_TEMP_TABLE: u8 = 1;
pub const DROPPED_TEMP_TABLE: u8 = 2;

/// The context before [`Thd::set_security_ctx`]; `None`: that of the login, which the session keeps
#[must_use]
pub struct SavedSecurityContext(Option<SecurityContext>);

/// `THD`
pub struct Thd {
    pub variables: SystemVariables,
    pub shared: Arc<ThdShared>,
    /// The last one is the current one: a handler of a stored program works in one of its own.
    da: Vec<DiagnosticsArea>,
    handlers: Vec<Box<dyn InternalErrorHandler>>,
    /// The parts of higher crates; `None` while one is taken out
    slots: HashMap<TypeId, Option<Box<dyn Any>>, BuildHasherDefault<TypeIdHasher>>,
    /// `lc_messages`, as the short name of `errors::LANGUAGES`.
    pub message_language: &'static str,
    pub security_ctx: SecurityContext,
    /// `m_main_security_ctx`, while `security_ctx` is that of a definer
    main_security_ctx: Option<Box<SecurityContext>>,
    pub system_thread: ThreadType,
    /// The `SERVER_STATUS_…` bits of the next OK or EOF packet.
    pub server_status: u32,
    /// In a stored function or a trigger when it is not 0.
    pub in_sub_stmt: u32,
    /// `sp_runtime_ctx`: the variables of the stored program that runs; `item` knows their type.
    pub sp_runtime_ctx: Option<Rc<dyn Any>>,
    /// The client was told the columns of a result set, and not its end.
    pub result_set_started: bool,
    /// The statement stands in a stored program (`thd->lex->sphead`).
    pub in_stored_program: bool,
    pub query_id: u64,
    /// When the statement began, and the time `SET timestamp` asks for, in microseconds since 1970; 0 is not set.
    pub start_time: u64,
    pub user_time: u64,
    /// When the statement began by the clock of the machine, whatever `SET timestamp` says.
    pub start_utime: u64,
    /// The current database and the text of the statement; other sessions see them too, so `set_db` and `set_query` do.
    db: Option<Arc<[u8]>>,
    query: Option<Arc<[u8]>>,
    /// `is_fatal_error`: the statement cannot go on, and no handler of a stored program catches the error.
    pub is_fatal_error: bool,
    /// The client came in by the admin interface (`--admin-address`).
    pub is_admin_connection: bool,
    /// `is_classic_protocol()`: not a session of a plugin that has a protocol of its own
    pub is_classic_protocol: bool,
    /// `m_invoker_user`, `m_invoker_host`: who ran the statement at the source
    pub invoker: Option<[Vec<u8>; 2]>,
    /// `ROW_COUNT()`
    pub row_count_func: i64,
    /// `current_found_rows`, and `previous_found_rows`, which FOUND_ROWS() shows: of the statement before.
    pub current_found_rows: u64,
    pub previous_found_rows: u64,
    pub first_successful_insert_id_in_prev_stmt: u64,
    /// The first AUTO_INCREMENT that this statement has made; `cleanup_after_query` makes it the one of the statement before.
    pub first_successful_insert_id_in_cur_stmt: u64,
    /// The statement has called `LAST_INSERT_ID(value)`.
    pub arg_of_last_insert_id_function: bool,
    /// `SET insert_id`: the first value the next AUTO_INCREMENT gives; 0 is not set.
    pub forced_insert_id: u64,
    /// `SET rand_seed1`, `rand_seed2`
    pub rand_seeds: [u32; 2],
    /// Of the transaction that runs or comes next: the variables of the session, or what `SET TRANSACTION` said for one transaction.
    pub tx_isolation: u64,
    pub tx_read_only: bool,
    /// `lex->sql_command` of the statement that runs.
    pub sql_command: Sqlcom,
    /// `m_statement_psi`
    pub statement_psi: crate::StatementPsi,
    /// `m_transaction_psi`
    pub transaction_psi: Option<Box<psi::TransactionLocker>>,
    /// `m_sent_row_count`, `m_examined_row_count`: they only grow.
    pub sent_row_count: u64,
    pub examined_row_count: u64,
    /// The two when the statement began
    row_counts_before: (u64, u64),
    /// What the slow log is told of this statement at all: not when it is one of administration, or stands in a procedure.
    pub enable_slow_log: bool,
    /// `copy_status_var_ptr`, for `log_slow_extra`
    status_before: Option<Box<[u64; SlowLogStart::NAMES.len()]>>,
    /// `rewritten_query()`: the statement without the password in it
    pub rewritten_query: Option<Arc<[u8]>>,
    /// The variables that the statement has set, for the session tracker of the OK packet, which empties the list.
    pub changed_sysvars: Vec<&'static str>,
    pub check_for_truncated_fields: CheckFields,
    /// Counts what `Warnings:` of `Records: 3  Duplicates: 0  Warnings: 1` tells.
    pub num_truncated_fields: u64,
    /// `lex->is_ignore()`: INSERT IGNORE and its kind.
    pub is_ignore: bool,
    /// It was resolved before, by PREPARE or when its program was made, and what its text was warned of has been said then.
    pub is_resolved_again: bool,
    /// The statement is INSERT or REPLACE, of values or of a query (`lex->sql_command`).
    pub is_insert: bool,
    /// `thd_in_lock_tables`: LOCK TABLES is running.
    pub in_lock_tables: bool,
    /// `locked_tables_mode`: LTM_LOCK_TABLES, LTM_PRELOCKED
    pub under_lock_tables: bool,
    pub prelocked: bool,
    /// `get_transaction()->cannot_safely_rollback(STMT)`: the statement has changed a table without transactions.
    pub cannot_safely_rollback_stmt: bool,
    /// `mark_created_temp_table`, `mark_dropped_temp_table`: what the statement has done that no rollback undoes
    pub temp_tables_stmt: u8,
    /// `Strict_error_handler`: strict mode makes errors of the warnings about values while it is set. It works behind all handlers.
    pub strict_error_handler: bool,
    /// The statement has asked for the time zone, and for more of the time than seconds: the binary log tells them to the replica.
    pub time_zone_used: bool,
    pub query_start_usec_used: bool,
    /// The statement has to do with what only this session has: temporary tables, its number.
    pub thread_specific_used: bool,
    /// The tables that an UPDATE changes, as bits by their place: a replica decides by it what it filters.
    pub table_map_for_update: u64,
    /// `m_skip_readonly_check`: the server writes its own tables, whatever `read_only` says.
    pub skip_readonly_check: bool,
    /// `MYSQL_OPEN_IGNORE_GLOBAL_READ_LOCK`, for the tables of the server itself and the commit
    pub ignore_global_read_lock: bool,
    /// The `CLIENT_…` flags of the connection; 0 without one.
    pub client_capabilities: u32,
    /// `variables.gtid_next` as the text there says it, but for the end of a transaction with an assigned one.
    pub gtid_next: GtidSpecification,
    pub owned_gtid: OwnedGtid,
    /// The server where the changes of the session come from: this one, or the source of a replica
    pub server_id: u32,
    /// `m_connection_attributes`: names and values, each with its length before it.
    pub connection_attributes: Vec<u8>,
}

/// `SERVER_STATUS_…` of `include/mysql_com.h`
pub const SERVER_STATUS_IN_TRANS: u32 = 1;
pub const SERVER_STATUS_AUTOCOMMIT: u32 = 2;
pub const SERVER_MORE_RESULTS_EXISTS: u32 = 8;
pub const SERVER_QUERY_NO_GOOD_INDEX_USED: u32 = 16;
pub const SERVER_QUERY_NO_INDEX_USED: u32 = 32;
pub const SERVER_STATUS_CURSOR_EXISTS: u32 = 64;
pub const SERVER_STATUS_LAST_ROW_SENT: u32 = 128;
pub const SERVER_STATUS_DB_DROPPED: u32 = 256;
pub const SERVER_STATUS_NO_BACKSLASH_ESCAPES: u32 = 512;
pub const SERVER_STATUS_METADATA_CHANGED: u32 = 1024;
pub const SERVER_QUERY_WAS_SLOW: u32 = 2048;
pub const SERVER_PS_OUT_PARAMS: u32 = 4096;
pub const SERVER_STATUS_IN_TRANS_READONLY: u32 = 8192;
pub const SERVER_SESSION_STATE_CHANGED: u32 = 1 << 14;
/// `next_query_id`
pub fn next_query_id() -> u64 {
    static GLOBAL_QUERY_ID: AtomicU64 = AtomicU64::new(1);
    GLOBAL_QUERY_ID.fetch_add(1, Relaxed)
}

/// What a new statement forgets.
pub const SERVER_STATUS_CLEAR_SET: u32 = SERVER_QUERY_NO_GOOD_INDEX_USED
    | SERVER_QUERY_NO_INDEX_USED
    | SERVER_MORE_RESULTS_EXISTS
    | SERVER_STATUS_METADATA_CHANGED
    | SERVER_QUERY_WAS_SLOW
    | SERVER_STATUS_DB_DROPPED
    | SERVER_STATUS_CURSOR_EXISTS
    | SERVER_STATUS_LAST_ROW_SENT
    | SERVER_SESSION_STATE_CHANGED;

/// The longest message, as `MYSQL_ERRMSG_SIZE` allows with its terminating zero.
pub const MYSQL_ERRMSG_SIZE: usize = 512;

pub fn message(code: u32, language: &str, args: &[Arg]) -> Vec<u8> {
    let mut text = errors::format(errors::text_in(code, language), args);
    text.truncate(MYSQL_ERRMSG_SIZE - 1);
    text
}

/// The counters whose change by a statement the slow log tells with `log_slow_extra`
pub struct SlowLogStart;

macro_rules! slow_log_counters {
    ($($field:ident $name:literal),* $(,)?) => {
        impl SlowLogStart {
            pub const NAMES: &[&str] = &[$($name),*];

            fn of(thd: &Thd) -> [u64; Self::NAMES.len()] {
                [$(thd.shared.status.$field.get()),*]
            }
        }
    };
}

slow_log_counters! {
    bytes_received "Bytes_received", bytes_sent "Bytes_sent", ha_read_first_count "Read_first",
    ha_read_last_count "Read_last", ha_read_key_count "Read_key", ha_read_next_count "Read_next",
    ha_read_prev_count "Read_prev", ha_read_rnd_count "Read_rnd", ha_read_rnd_next_count "Read_rnd_next",
    filesort_merge_passes "Sort_merge_passes", filesort_range_count "Sort_range_count", filesort_rows "Sort_rows",
    filesort_scan_count "Sort_scan_count", created_tmp_disk_tables "Created_tmp_disk_tables",
    created_tmp_tables "Created_tmp_tables", count_hit_tmp_table_size "Count_hit_tmp_table_size",
}

/// `my_micro_time`: microseconds since 1970.
pub fn my_micro_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

fn message_language(variables: &SystemVariables) -> &'static str {
    let locale = crate::sql_locale::my_locale_by_number(variables.lc_messages);
    locale.map_or("eng", |l| l.language())
}

impl Thd {
    /// `THD::init`, the variables of the session: those of the server as they are now.
    pub fn init_variables(&mut self) {
        self.variables = SystemVariables::default();
        self.message_language = message_language(&self.variables);
    }

    pub fn new(thread_id: u32) -> Thd {
        Thd::from_shared(Arc::new(ThdShared::new(thread_id)))
    }

    /// A session whose shared part is known to others already.
    pub fn from_shared(shared: Arc<ThdShared>) -> Thd {
        error_log::set_thread_id(shared.thread_id);
        let variables = SystemVariables::default();
        Thd {
            message_language: message_language(&variables),
            shared,
            da: vec![DiagnosticsArea::default()],
            handlers: Vec::new(),
            slots: HashMap::default(),
            security_ctx: SecurityContext::default(),
            main_security_ctx: None,
            system_thread: ThreadType::NonSystem,
            server_status: SERVER_STATUS_AUTOCOMMIT,
            in_sub_stmt: 0,
            sp_runtime_ctx: None,
            result_set_started: false,
            in_stored_program: false,
            query_id: 0,
            start_time: 0,
            user_time: 0,
            start_utime: 0,
            db: None,
            query: None,
            is_fatal_error: false,
            is_admin_connection: false,
            is_classic_protocol: true,
            invoker: None,
            row_count_func: 0,
            current_found_rows: 0,
            previous_found_rows: 0,
            first_successful_insert_id_in_prev_stmt: 0,
            first_successful_insert_id_in_cur_stmt: 0,
            arg_of_last_insert_id_function: false,
            forced_insert_id: 0,
            rand_seeds: [0; 2],
            tx_isolation: variables.transaction_isolation,
            tx_read_only: variables.transaction_read_only,
            statement_psi: crate::StatementPsi::default(),
            transaction_psi: None,
            sent_row_count: 0,
            examined_row_count: 0,
            row_counts_before: (0, 0),
            enable_slow_log: false,
            status_before: None,
            rewritten_query: None,
            sql_command: Sqlcom::EmptyQuery,
            changed_sysvars: Vec::new(),
            check_for_truncated_fields: CheckFields::Ignore,
            num_truncated_fields: 0,
            is_ignore: false,
            is_resolved_again: false,
            is_insert: false,
            in_lock_tables: false,
            under_lock_tables: false,
            prelocked: false,
            cannot_safely_rollback_stmt: false,
            temp_tables_stmt: 0,
            strict_error_handler: false,
            skip_readonly_check: false,
            ignore_global_read_lock: false,
            time_zone_used: false,
            query_start_usec_used: false,
            thread_specific_used: false,
            table_map_for_update: 0,
            client_capabilities: 0,
            gtid_next: GtidSpecification::default(),
            owned_gtid: OwnedGtid::None,
            server_id: crate::GLOBAL.server_id.get() as u32,
            connection_attributes: Vec::new(),
            variables,
        }
    }

    pub fn is_dd_system_thread(&self) -> bool {
        matches!(self.system_thread, ThreadType::DdInitialize | ThreadType::DdRestart)
    }

    /// The statement comes from the server itself or from `--init-file`: nobody reads its answer.
    pub fn is_bootstrap_system_thread(&self) -> bool {
        self.is_dd_system_thread() || matches!(self.system_thread, ThreadType::ServerInitialize | ThreadType::InitFile)
    }

    /// `trans_reset_one_shot_chistics`: what `SET TRANSACTION` said is over.
    pub fn trans_reset_one_shot_chistics(&mut self) {
        self.tx_isolation = self.variables.transaction_isolation;
        self.tx_read_only = self.variables.transaction_read_only;
    }

    /// `in_multi_stmt_transaction_mode`
    pub fn in_multi_stmt_transaction_mode(&self) -> bool {
        self.variables.option_bits & (OPTION_NOT_AUTOCOMMIT | OPTION_BEGIN) != 0
    }

    /// `in_active_multi_stmt_transaction`
    pub fn in_active_multi_stmt_transaction(&self) -> bool {
        self.server_status & SERVER_STATUS_IN_TRANS != 0
    }

    /// `get_stmt_da`
    pub fn da(&mut self) -> &mut DiagnosticsArea {
        self.da.last_mut().expect("a session has a diagnostics area")
    }

    pub fn push_diagnostics_area(&mut self, da: DiagnosticsArea) {
        self.da.push(da);
    }

    pub fn pop_diagnostics_area(&mut self) -> DiagnosticsArea {
        assert!(self.da.len() > 1);
        self.da.pop().expect("checked")
    }

    /// `push_diagnostics_area(da, copy_conditions)`, with the conditions of the one that is current now.
    pub fn push_copied_diagnostics_area(&mut self) {
        let max = self.variables.max_error_count;
        let from = self.da();
        let mut da = DiagnosticsArea {
            saved_counts: from.saved_counts,
            ..Default::default()
        };
        da.copy_conditions_from(from, false, max);
        self.da.push(da);
    }

    /// How many diagnostics areas lie on each other.
    pub fn da_depth(&self) -> usize {
        self.da.len()
    }

    /// `get_stacked_da`: the one below the current one, or itself.
    pub fn stacked_da(&mut self) -> &mut DiagnosticsArea {
        let place = self.da.len().saturating_sub(2);
        &mut self.da[place]
    }

    pub fn push_internal_handler(&mut self, handler: Box<dyn InternalErrorHandler>) {
        self.handlers.push(handler);
    }

    pub fn pop_internal_handler(&mut self) -> Box<dyn InternalErrorHandler> {
        self.handlers.pop().expect("a handler was pushed")
    }

    /// `my_error`: the statement fails with this error.
    pub fn my_error(&mut self, code: u32, args: &[Arg]) -> Reported {
        let text = message(code, self.message_language, args);
        self.my_message(code, text)
    }

    /// `my_message`: as `my_error`, with a text of its own.
    pub fn my_message(&mut self, code: u32, text: Vec<u8>) -> Reported {
        self.raise(SqlCondition::new(code, Severity::Error, text));
        Reported(())
    }

    /// What a session of the server's own has raised for this one, its error last.
    pub fn raise_all(&mut self, mut raised: Vec<SqlCondition>) -> Reported {
        let error = raised.pop().expect("the error is the last");
        raised.into_iter().for_each(|warning| self.raise(warning));
        self.my_message(error.mysql_errno, error.message_text)
    }

    /// What this session has raised, for [`Self::raise_all`] of another
    pub fn raised(&mut self) -> Vec<SqlCondition> {
        let da = self.da();
        let error = da.error().cloned();
        let unknown = || SqlCondition::new(errors::ER_UNKNOWN_ERROR, Severity::Error, b"Unknown error".to_vec());
        let warnings = da.conditions.iter().filter(|c| c.severity != Severity::Error);
        warnings.cloned().chain([error.unwrap_or_else(unknown)]).collect()
    }

    /// `push_warning_printf` with the message of the error itself.
    pub fn push_warning(&mut self, severity: Severity, code: u32, args: &[Arg]) {
        let text = message(code, self.message_language, args);
        self.raise(SqlCondition::new(code, severity, text));
    }

    /// `THD::raise_condition`
    pub fn raise(&mut self, mut condition: SqlCondition) {
        if condition.severity == Severity::Note && self.variables.option_bits & OPTION_SQL_NOTES == 0 {
            return;
        }
        for handler in self.handlers.iter_mut().rev() {
            if (self.is_ignore || !handler.is_for_ignore()) && handler.handle_condition(&mut condition) {
                return;
            }
        }
        psi::log_error(condition.mysql_errno, false);
        if self.strict_error_handler
            && condition.severity == Severity::Warning
            && self.is_strict_error(condition.mysql_errno)
        {
            condition.severity = Severity::Error;
        }
        let max = self.variables.max_error_count;
        let da = self.da.last_mut().expect("a session has a diagnostics area");
        if condition.severity == Severity::Error && !da.is_error() {
            self.row_count_func = -1;
            if !matches!(da.status, DiagnosticsStatus::Disabled) {
                da.status = DiagnosticsStatus::Error(Box::new(condition.clone()));
            }
        }
        da.push(condition, max);
    }

    pub fn is_strict_mode(&self) -> bool {
        self.variables.sql_mode & (MODE_STRICT_TRANS_TABLES | MODE_STRICT_ALL_TABLES) != 0
    }

    /// A strict mode is on and its errors can be undone: `STRICT_TRANS_TABLES` spares what has changed a table without transactions.
    pub fn strict_mode_applies(&self) -> bool {
        self.variables.sql_mode & MODE_STRICT_ALL_TABLES != 0
            || (self.variables.sql_mode & MODE_STRICT_TRANS_TABLES != 0 && !self.cannot_safely_rollback_stmt)
    }

    /// `Strict_error_handler::handle_condition`
    fn is_strict_error(&self, code: u32) -> bool {
        use errors::*;
        self.strict_mode_applies()
            && matches!(
                code,
                ER_TRUNCATED_WRONG_VALUE
                    | ER_WRONG_VALUE_FOR_TYPE
                    | ER_WARN_DATA_OUT_OF_RANGE
                    | ER_WARN_DATA_OUT_OF_RANGE_FUNCTIONAL_INDEX
                    | ER_DIVISION_BY_ZERO
                    | ER_TRUNCATED_WRONG_VALUE_FOR_FIELD
                    | WARN_DATA_TRUNCATED
                    | ER_WARN_DATA_TRUNCATED_FUNCTIONAL_INDEX
                    | ER_DATA_TOO_LONG
                    | ER_BAD_NULL_ERROR
                    | ER_NO_DEFAULT_FOR_FIELD
                    | ER_TOO_LONG_KEY
                    | ER_NO_DEFAULT_FOR_VIEW_FIELD
                    | ER_WARN_NULL_TO_NOTNULL
                    | ER_CUT_VALUE_GROUP_CONCAT
                    | ER_DATETIME_FUNCTION_OVERFLOW
                    | ER_TEMPORAL_FUNCTION_OVERFLOW
                    | ER_WARN_TOO_FEW_RECORDS
                    | ER_WARN_TOO_MANY_RECORDS
                    | ER_INVALID_ARGUMENT_FOR_LOGARITHM
                    | ER_NUMERIC_JSON_VALUE_OUT_OF_RANGE
                    | ER_INVALID_JSON_VALUE_FOR_CAST
                    | ER_WARN_ALLOWED_PACKET_OVERFLOWED
            )
    }

    /// `thd->is_error()`, asked after a warning that strict mode may have made an error.
    pub fn check_error(&mut self) -> Result<(), Reported> {
        if self.da().is_error() {
            Err(Reported(()))
        } else {
            Ok(())
        }
    }

    /// `my_ok`: the statement ends with an OK packet.
    pub fn my_ok(&mut self, affected_rows: u64, last_insert_id: u64, message: &[u8]) {
        self.row_count_func = affected_rows as i64;
        self.da().set_ok_status(OkStatus {
            affected_rows,
            last_insert_id,
            message: message[..message.len().min(MYSQL_ERRMSG_SIZE - 1)].to_vec(),
        });
    }

    /// `my_eof`: the statement ends after a result set.
    pub fn my_eof(&mut self) {
        self.row_count_func = -1;
        let in_sp = self.in_stored_program;
        let da = self.da();
        da.set_eof_status();
        if in_sp {
            da.last_statement_cond_count = 0;
        }
    }

    /// The current database, in `system_charset_info`.
    pub fn db(&self) -> Option<&Arc<[u8]>> {
        self.db.as_ref()
    }

    pub fn set_db(&mut self, db: Option<Arc<[u8]>>) {
        self.shared.data().db = db.clone();
        self.db = db;
    }

    /// The text of the statement, in `character_set_client`. Others see it from `set_query_for_display` on.
    pub fn query(&self) -> Option<&Arc<[u8]>> {
        self.query.as_ref()
    }

    pub fn set_query(&mut self, query: Option<Arc<[u8]>>) {
        if query.is_none() {
            self.shared.data().query = None;
        }
        self.query = query;
    }

    /// `set_query_for_display`: what the process list and the performance schema show of it, which has no password.
    pub fn set_query_for_display(&mut self, text: &Arc<[u8]>) {
        self.shared.data().query = Some(text.clone());
        self.set_statement_psi_text(text);
    }

    /// `THD_STAGE_INFO`; returns the stage before, for those that go back to it.
    pub fn enter_stage(&mut self, stage: Stage) -> Stage {
        psi::start_stage(stage.class());
        Stage(self.shared.stage.swap(stage.0, Relaxed))
    }

    /// `is_connected`: the client is still there, or there is none.
    pub fn is_connected(&self) -> bool {
        let asked = self.shared.data().is_connected.clone();
        asked.is_none_or(|is_connected| is_connected())
    }

    /// Waits in a stage (`Interruptible_wait`), as long as it is not killed and the client is there. Returns whether it was killed.
    pub fn sleep_unless_killed(&mut self, stage: Stage, duration: Duration) -> bool {
        let shared = self.shared.clone();
        let wait = Arc::new((Mutex::new(()), Condvar::new()));
        let waker = wait.clone();
        shared.enter_cond(move || {
            let _guard = waker.0.lock();
            waker.1.notify_all();
        });
        const INTERRUPT_INTERVAL: Duration = Duration::from_secs(5);
        let before = self.enter_stage(stage);
        let end = Instant::now() + duration;
        let is_killed = || shared.killed() != KilledState::NotKilled;
        let mut guard = wait.0.lock().unwrap_or_else(|e| e.into_inner());
        while !is_killed() {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let (held, timeout) = match wait.1.wait_timeout(guard, left.min(INTERRUPT_INTERVAL)) {
                Ok(woken) => woken,
                Err(e) => e.into_inner(),
            };
            guard = held;
            if timeout.timed_out() && left > INTERRUPT_INTERVAL && !self.is_connected() {
                break;
            }
        }
        drop(guard);
        shared.exit_cond();
        self.enter_stage(before);
        is_killed()
    }

    /// `set_proc_info(nullptr)`
    pub fn leave_stage(&mut self) {
        psi::start_stage(None);
        self.shared.stage.store(Stage::NONE.0, Relaxed);
    }

    /// `THD::set_time`: a statement begins.
    pub fn set_time(&mut self) {
        self.start_utime = my_micro_time();
        self.start_time = if self.user_time != 0 {
            self.user_time
        } else {
            self.start_utime
        };
        self.shared.start_time.store(self.start_time, Relaxed);
    }

    /// `reset_for_next_command`, the part of it that is the session's own: a statement begins. The conditions of the last
    /// one stay until the statement proves to be none that shows them (`DiagnosticsArea::reset_conditions`).
    pub fn reset_for_next_command(&mut self) {
        self.is_fatal_error = false;
        self.row_counts_before = (self.sent_row_count, self.examined_row_count);
        self.rewritten_query = None;
        (self.time_zone_used, self.query_start_usec_used) = (false, false);
        self.thread_specific_used = false;
        self.table_map_for_update = 0;
        self.server_status &= !SERVER_STATUS_CLEAR_SET;
        let da = self.da();
        da.reset_status();
        da.current_statement_cond_count = 0;
    }

    /// `get_sent_row_count`, `get_examined_row_count`
    pub fn statement_row_counts(&self) -> (u64, u64) {
        let (sent, examined) = self.row_counts_before;
        (self.sent_row_count - sent, self.examined_row_count - examined)
    }

    /// A statement begins that the slow log may tell of: `reset_copy_status_var`, or its copy with `log_slow_extra`.
    pub fn begin_slow_log(&mut self) {
        self.enable_slow_log = true;
        self.status_before = None;
        if crate::GLOBAL.log_slow_extra.get() && crate::GLOBAL.slow_query_log.get() {
            self.status_before = Some(Box::new(SlowLogStart::of(self)));
        }
    }

    /// What `log_slow_extra` adds, by the names of `SlowLogStart`
    pub fn slow_log_extra(&self) -> Option<[u64; SlowLogStart::NAMES.len()]> {
        let before = self.status_before.as_deref()?;
        let mut counts = SlowLogStart::of(self);
        counts
            .iter_mut()
            .zip(before)
            .for_each(|(now, before)| *now = now.saturating_sub(*before));
        Some(counts)
    }

    /// `update_slow_query_status`
    pub fn update_slow_query_status(&mut self) {
        if my_micro_time() > self.start_utime + self.variables.long_query_time_us {
            self.server_status |= SERVER_QUERY_WAS_SLOW;
        }
    }

    /// `record_first_successful_insert_id_in_cur_stmt`
    pub fn record_first_successful_insert_id_in_cur_stmt(&mut self, id: u64) {
        if self.first_successful_insert_id_in_cur_stmt == 0 {
            self.first_successful_insert_id_in_cur_stmt = id;
        }
    }

    /// `cleanup_after_query`: what `LAST_INSERT_ID()` of the next statement gives.
    pub fn cleanup_after_query(&mut self) {
        let id = std::mem::take(&mut self.first_successful_insert_id_in_cur_stmt);
        if id > 0 {
            self.first_successful_insert_id_in_prev_stmt = id;
        }
        self.arg_of_last_insert_id_function = false;
        // Of `Transaction_ctx`, for the statement.
        self.cannot_safely_rollback_stmt = false;
        self.temp_tables_stmt = 0;
    }

    /// `m_main_security_ctx`: the account that logged in, whoever a program or a view runs as.
    pub fn main_security_ctx(&self) -> &SecurityContext {
        self.main_security_ctx.as_deref().unwrap_or(&self.security_ctx)
    }

    /// `set_security_context`; gives what [`Thd::restore_security_ctx`] takes.
    pub fn set_security_ctx(&mut self, ctx: SecurityContext) -> SavedSecurityContext {
        let before = std::mem::replace(&mut self.security_ctx, ctx);
        if self.main_security_ctx.is_some() {
            return SavedSecurityContext(Some(before));
        }
        self.main_security_ctx = Some(Box::new(before));
        SavedSecurityContext(None)
    }

    pub fn restore_security_ctx(&mut self, saved: SavedSecurityContext) {
        let before = saved.0.or_else(|| self.main_security_ctx.take().map(|ctx| *ctx));
        self.security_ctx = before.expect("another context was set");
    }

    /// Runs `f` as the account that a view runs as, if it has one of its own.
    pub fn with_security_ctx<T>(&mut self, ctx: Option<&SecurityContext>, f: impl FnOnce(&mut Thd) -> T) -> T {
        let saved = ctx.map(|ctx| self.set_security_ctx(ctx.clone()));
        let result = f(self);
        if let Some(saved) = saved {
            self.restore_security_ctx(saved);
        }
        result
    }

    /// Lets the process list and KILL know who the session is, after `security_ctx` changed.
    pub fn publish_security_ctx(&mut self) {
        let ctx = &self.security_ctx;
        let mut data = self.shared.data();
        data.user.clone_from(&ctx.user);
        data.host.clone_from(&ctx.host);
        data.ip.clone_from(&ctx.ip);
        data.priv_user.clone_from(&ctx.priv_user);
        data.priv_host.clone_from(&ctx.priv_host);
        data.master_access = ctx.master_access;
        drop(data);
        self.set_admin_flags();
    }

    /// `set_system_user_flag`, `set_connection_admin_flag`
    pub fn set_admin_flags(&mut self) {
        let ctx = &self.security_ctx;
        let mut data = self.shared.data();
        data.system_user = ctx.has_global_grant("SYSTEM_USER");
        data.connection_admin =
            ctx.has_global_grant("CONNECTION_ADMIN") || ctx.check_access(crate::auth_acls::SUPER_ACL);
    }

    /// `Err` once the session or its statement is killed: asked for in every loop that can be long.
    pub fn check_killed(&mut self) -> Result<(), Reported> {
        // `send_kill_message`: the first error stays the only one.
        if self.shared.killed() != KilledState::NotKilled && self.da().error().is_some() {
            return Err(Reported(()));
        }
        match self.shared.killed() {
            KilledState::NotKilled => Ok(()),
            KilledState::KillConnection if CONNECTION_EVENTS_LOOP_ABORTED.load(Relaxed) => {
                Err(self.my_error(errors::ER_SERVER_SHUTDOWN, &[]))
            }
            KilledState::KillConnection | KilledState::KillQuery => {
                Err(self.my_error(errors::ER_QUERY_INTERRUPTED, &[]))
            }
            KilledState::KillTimeout => Err(self.my_error(errors::ER_QUERY_TIMEOUT, &[])),
        }
    }

    /// The error of a lock wait that was killed (`MDL_wait::KILLED`), in a server that stops as well.
    pub fn lock_wait_killed(&mut self) -> Reported {
        let code = match self.shared.killed() {
            KilledState::KillTimeout => errors::ER_QUERY_TIMEOUT,
            _ => errors::ER_QUERY_INTERRUPTED,
        };
        self.my_error(code, &[])
    }

    /// A higher crate's part of the session, made on first use.
    pub fn slot<T: Slot>(&mut self) -> &mut T {
        self.slots
            .entry(TypeId::of::<T>())
            .or_default()
            .get_or_insert_with(|| Box::new(T::default()))
            .downcast_mut()
            .expect("a slot is stored under its type")
    }

    /// `slave_thread`
    pub fn is_slave_thread(&self) -> bool {
        use ThreadType::*;
        matches!(self.system_thread, SlaveIo | SlaveSql | SlaveWorker)
    }

    /// `get_definer`: the user and host that what the statement makes belongs to
    pub fn default_definer(&self) -> (&[u8], &[u8]) {
        match &self.invoker {
            Some([user, host]) if self.is_slave_thread() => (user, host),
            _ => (&self.security_ctx.priv_user, &self.security_ctx.priv_host),
        }
    }

    pub fn is_binlog_applier(&mut self) -> bool {
        self.variables.pseudo_replica_mode && self.slot::<ReplaysLog>().0
    }

    /// Takes the part out, to use it beside `&mut Thd`; `put_slot` brings it back.
    pub fn take_slot<T: Slot>(&mut self) -> T {
        *self.take_slot_box()
    }

    pub fn put_slot<T: Slot>(&mut self, value: T) {
        self.put_slot_box(Box::new(value));
    }

    /// The same for what is done with each row: the part stays where it is in memory.
    pub fn take_slot_box<T: Slot>(&mut self) -> Box<T> {
        let taken = self.slots.get_mut(&TypeId::of::<T>()).and_then(Option::take);
        taken.and_then(|b| b.downcast().ok()).unwrap_or_default()
    }

    pub fn put_slot_box<T: Slot>(&mut self, value: Box<T>) {
        *self.slots.entry(TypeId::of::<T>()).or_default() = Some(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_error_is_the_statements() {
        let mut thd = Thd::new(1);
        thd.push_warning(Severity::Warning, errors::ER_BAD_DB_ERROR, &["a".into()]);
        assert!(!thd.da().is_error());
        let _ = thd.my_error(errors::ER_NO_SUCH_TABLE, &["d".into(), "t".into()]);
        let _ = thd.my_error(errors::ER_BAD_DB_ERROR, &["b".into()]);
        let da = thd.da();
        let e = da.error().unwrap();
        assert_eq!(
            (e.mysql_errno, &e.sqlstate, e.message_text.as_slice()),
            (1146, b"42S02", &b"Table 'd.t' doesn't exist"[..])
        );
        assert_eq!((da.conditions.len(), da.error_count(), da.warn_count()), (3, 2, 3));
    }
}
