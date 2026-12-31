// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4: what sql/sql_yacc.yy writes into `LEX`, and the small nodes of sql/parse_tree_nodes.h.

//! `Statement`: what `parse` makes of a text.

use crate::lex_string::LexString;
use crate::lex_user::LexUser;
use crate::parse_tree_accounts::{GrantStatement, UserStatement};
use crate::parse_tree_admin::{Histogram, KeycacheTable, MiFlags};
use crate::parse_tree_ddl::*;
use crate::parse_tree_dml::*;
use crate::parse_tree_items::{Args, Expr};
use crate::parse_tree_nodes::{PtSelectStmt, PtSubquery, TableIdent};
use crate::parse_tree_partitions::PtPartition;
use crate::parse_tree_replication::{LexReplicaConnection, LexSourceInfo, ReplicationFilter, StartReplica};
use crate::parse_tree_server::*;
use crate::parse_tree_set::PtSet;
use crate::parse_tree_show::{PtExplain, PtShow};
use crate::parse_tree_sp::*;
use crate::sp_name::SpName;

/// A statement as a tree. MySQL has a `Parse_tree_root` for some, and writes the others into `LEX`; here each has a node.
#[derive(Clone, Debug, Default)]
pub enum Statement {
    /// `SQLCOM_EMPTY_QUERY`: nothing, or a comment only.
    #[default]
    Empty,
    /// A part of a statement, as `ParserOptions::selector` asked for.
    Partial(PartialTree),
    /// It parses, but its node is not ported yet. This is the grammar's symbol for it.
    Todo(&'static str),
    Select(Box<PtSelectStmt>),
    /// `DO a, b`: a `SELECT` without a result.
    Do(Box<PtSelectStmt>),
    Insert(Box<PtInsert>),
    Update(Box<PtUpdate>),
    Delete(Box<PtDelete>),
    LoadTable(Box<PtLoadTable>),
    /// `PT_call`
    Call {
        proc_name: Box<SpName>,
        opt_expr_list: Args,
    },
    Explain(Box<PtExplain>),
    Set(Box<PtSet>),
    SetRole {
        role_type: RoleEnum,
        /// The roles of `ROLE_NAME`; for `ROLE_ALL` those after `EXCEPT`.
        roles: Vec<LexUser>,
    },
    /// `PT_alter_user_default_role`: `SET DEFAULT ROLE`, `ALTER USER ... DEFAULT ROLE`
    AlterUserDefaultRole {
        if_exists: bool,
        users: Vec<LexUser>,
        roles: Vec<LexUser>,
        role_type: RoleEnum,
    },
    SetResourceGroup {
        name: LexString,
        /// Empty: the session itself.
        thread_id_list: Vec<u64>,
    },
    Show(Box<PtShow>),
    /// `SQLCOM_CHANGE_DB`
    ChangeDb {
        db: LexString,
    },
    TruncateTable(Box<TableIdent>),

    // Transactions.
    /// `SQLCOM_BEGIN`: `START TRANSACTION`, `BEGIN`.
    Begin {
        /// Bits `MYSQL_START_TRANS_OPT_*`.
        start_transaction_opt: u32,
    },
    Commit {
        tx_chain: Option<bool>,
        tx_release: Option<bool>,
    },
    Rollback {
        tx_chain: Option<bool>,
        tx_release: Option<bool>,
    },
    RollbackToSavepoint(LexString),
    Savepoint(LexString),
    ReleaseSavepoint(LexString),
    Xa(XaCommand),
    LockTables(Vec<TableLock>),
    UnlockTables,
    LockInstance,
    UnlockInstance,

    // Prepared statements.
    Prepare {
        prepared_stmt_name: LexString,
        code: PrepareSrc,
    },
    Execute {
        prepared_stmt_name: LexString,
        /// `USING @a, @b`
        params: Vec<LexString>,
    },
    DeallocatePrepare {
        prepared_stmt_name: LexString,
    },

    // Tables, indexes, views, databases.
    CreateTable(Box<PtCreateTableStmt>),
    AlterTable(Box<PtAlterTableStmt>),
    DropTable {
        drop_temporary: bool,
        drop_if_exists: bool,
        tables: Vec<TableIdent>,
    },
    RenameTable(Vec<(TableIdent, TableIdent)>),
    CreateIndex(Box<PtCreateIndexStmt>),
    DropIndex(Box<PtDropIndexStmt>),
    /// `CREATE VIEW`, `ALTER VIEW`
    CreateView(Box<CreateView>),
    DropView {
        drop_if_exists: bool,
        tables: Vec<TableIdent>,
    },
    CreateDatabase {
        if_not_exists: bool,
        name: LexString,
        options: Box<DatabaseOptions>,
    },
    AlterDatabase {
        /// `None`: the current one.
        name: Option<LexString>,
        options: Box<DatabaseOptions>,
    },
    DropDatabase {
        drop_if_exists: bool,
        name: LexString,
    },
    AnalyzeTable {
        no_write_to_binlog: bool,
        tables: Vec<TableIdent>,
        histogram: Box<Histogram>,
    },
    CheckTable {
        tables: Vec<TableIdent>,
        options: MiFlags,
    },
    ChecksumTable {
        tables: Vec<TableIdent>,
        /// `T_QUICK`, `T_EXTEND`, or 0.
        flags: u32,
    },
    OptimizeTable {
        no_write_to_binlog: bool,
        tables: Vec<TableIdent>,
    },
    RepairTable {
        no_write_to_binlog: bool,
        tables: Vec<TableIdent>,
        options: MiFlags,
    },
    CacheIndex {
        tables: Vec<KeycacheTable>,
        key_cache_name: LexString,
    },
    LoadIndex {
        tables: Vec<KeycacheTable>,
    },

    // Accounts.
    CreateUser(Box<UserStatement>),
    AlterUser(Box<UserStatement>),
    DropUser {
        drop_if_exists: bool,
        users: Vec<LexUser>,
    },
    RenameUser(Vec<(LexUser, LexUser)>),
    CreateRole {
        if_not_exists: bool,
        roles: Vec<LexUser>,
    },
    DropRole {
        ignore_errors: bool,
        roles: Vec<LexUser>,
    },
    /// `GRANT`, `REVOKE`
    Grant(Box<GrantStatement>),

    // Replication.
    ChangeReplicationSource {
        options: Box<LexSourceInfo>,
        opt_channel_name: Option<LexString>,
    },
    ChangeReplicationFilter {
        filters: Vec<ReplicationFilter>,
        opt_channel_name: Option<LexString>,
    },
    StartReplica(Box<StartReplica>),
    StopReplica {
        /// Bits `REPLICA_IO`, `REPLICA_SQL`; 0 is both.
        thread_options: u32,
        opt_channel_name: Option<LexString>,
    },
    StartGroupReplication {
        connection: Box<LexReplicaConnection>,
    },
    StopGroupReplication,

    // The server.
    Tablespace(Box<TablespaceStatement>),
    CreateServer(Box<ServerOptions>),
    AlterServer(Box<ServerOptions>),
    DropServer {
        if_exists: bool,
        server_name: LexString,
    },
    CreateSrs(Box<CreateSrs>),
    DropSrs {
        if_exists: bool,
        srid: u64,
    },
    CreateResourceGroup {
        group: Box<ResourceGroup>,
        /// `TYPE = SYSTEM`
        is_system: bool,
    },
    AlterResourceGroup {
        group: Box<ResourceGroup>,
        use_force: bool,
    },
    DropResourceGroup {
        name: LexString,
        use_force: bool,
    },
    AlterInstance(AlterInstance),
    Handler(Box<HandlerStatement>),
    InstallPlugin {
        name: LexString,
        /// `SONAME`
        ident: LexString,
    },
    UninstallPlugin {
        name: LexString,
    },
    InstallComponent {
        urns: Vec<LexString>,
        set_elements: Vec<InstallComponentSetElement>,
    },
    UninstallComponent {
        urns: Vec<LexString>,
    },
    ImportTable {
        sdi_files: Vec<LexString>,
    },
    Clone(CloneStatement),
    /// `BINLOG '...'`
    BinlogBase64Event {
        binlog_stmt_arg: LexString,
    },
    Flush {
        /// Bits `REFRESH_*`.
        type_: u32,
        no_write_to_binlog: bool,
        tables: Vec<TableIdent>,
        opt_channel_name: Option<LexString>,
    },
    Reset {
        /// Bits `REFRESH_*`.
        type_: u32,
        /// `RESET REPLICA ALL`
        replica_all: bool,
        opt_channel_name: Option<LexString>,
        /// `RESET BINARY LOGS AND GTIDS TO n`
        next_binlog_file_nr: Option<u64>,
    },
    /// `RESET PERSIST`
    ResetPersist {
        if_exists: bool,
        /// `None`: all.
        name: Option<LexString>,
    },
    /// `PURGE BINARY LOGS TO 'x'`
    PurgeTo {
        to_log: LexString,
    },
    PurgeBefore(Expr),
    Kill {
        /// `KILL QUERY`: `ONLY_KILL_QUERY`
        only_kill_query: bool,
        value: Expr,
    },
    Shutdown,
    RestartServer,

    // Stored programs.
    CreateRoutine(Box<CreateRoutine>),
    AlterRoutine(Box<AlterRoutine>),
    DropRoutine {
        type_: EnumSpType,
        drop_if_exists: bool,
        name: Box<SpName>,
    },
    CreateTrigger(Box<CreateTrigger>),
    DropTrigger {
        drop_if_exists: bool,
        name: Box<SpName>,
    },
    /// `CREATE EVENT`, `ALTER EVENT`
    Event(Box<EventStatement>),
    DropEvent {
        drop_if_exists: bool,
        name: Box<SpName>,
    },
    CreateUdf(Box<CreateUdf>),
    CreateLibrary(Box<CreateLibrary>),
    AlterLibrary {
        name: Box<SpName>,
        comment: LexString,
    },
    DropLibrary {
        if_exists: bool,
        name: Box<SpName>,
    },
    CreateMaskingPolicy(Box<CreateMaskingPolicy>),
    DropMaskingPolicy {
        if_exists: bool,
        name: LexString,
    },
    /// `SIGNAL`, `RESIGNAL`
    Signal(Box<SignalStatement>),
    GetDiagnostics(Box<GetDiagnostics>),
    Help {
        help_arg: LexString,
    },
}

/// What the parts of statements become that the server stores.
#[derive(Clone, Debug)]
pub enum PartialTree {
    /// `GrammarSelector::Expression`, `DerivedExpr`, `MaskingExpr`, and `GeneratedColumn`.
    Expression(Expr),
    CommonTableExpr(PtSubquery),
    /// `GrammarSelector::Partition`
    Partition(Box<PtPartition>),
}

/// `role_enum`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoleEnum {
    None,
    Default,
    All,
    Name,
}

/// Where the text of `PREPARE` comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrepareSrc {
    Text(LexString),
    /// `prepared_stmt_code_is_varref`: `FROM @a`
    Variable(LexString),
}

pub const MYSQL_START_TRANS_OPT_WITH_CONS_SNAPSHOT: u32 = 1;
pub const MYSQL_START_TRANS_OPT_READ_ONLY: u32 = 2;
pub const MYSQL_START_TRANS_OPT_READ_WRITE: u32 = 4;

// What `FLUSH` and `RESET` do, by the names and values in `include/mysql_com.h`.
pub const REFRESH_GRANT: u32 = 1;
pub const REFRESH_LOG: u32 = 2;
pub const REFRESH_TABLES: u32 = 4;
pub const REFRESH_STATUS: u32 = 16;
pub const REFRESH_REPLICA: u32 = 64;
/// With it go `REFRESH_TABLES` and `REFRESH_READ_LOCK`, unless the session has the global read lock.
pub const REFRESH_SOURCE: u32 = 128;
pub const REFRESH_ERROR_LOG: u32 = 256;
pub const REFRESH_ENGINE_LOG: u32 = 512;
pub const REFRESH_BINARY_LOG: u32 = 1024;
pub const REFRESH_RELAY_LOG: u32 = 2048;
pub const REFRESH_GENERAL_LOG: u32 = 4096;
pub const REFRESH_SLOW_LOG: u32 = 8192;
pub const REFRESH_READ_LOCK: u32 = 16384;
pub const REFRESH_USER_RESOURCES: u32 = 0x80000;
pub const REFRESH_FOR_EXPORT: u32 = 0x100000;
pub const REFRESH_OPTIMIZER_COSTS: u32 = 0x200000;

/// `MAX_ALLOWED_FN_EXT_RESET_BIN_LOGS`
pub(crate) const MAX_ALLOWED_FN_EXT_RESET_BIN_LOGS: u64 = 2_000_000_000;

/// `table_lock` of `LOCK TABLES`
#[derive(Clone, Debug)]
pub struct TableLock {
    pub table_ident: TableIdent,
    pub opt_table_alias: Option<LexString>,
    pub lock_option: LockOption,
}

/// `XID`, as a statement gives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Xid {
    pub format_id: i64,
    pub gtrid: LexString,
    pub bqual: LexString,
}

/// The statements `XA ...`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum XaCommand {
    Start { xid: Xid, option: XaOption },
    End { xid: Xid, option: XaOption },
    Prepare(Xid),
    Commit { xid: Xid, option: XaOption },
    Rollback(Xid),
    Recover { print_xid_as_hex: bool },
}

/// `xa_option_words`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XaOption {
    None,
    Join,
    Resume,
    OnePhase,
    Suspend,
    ForMigrate,
}
