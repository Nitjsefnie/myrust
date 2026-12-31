// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/parse_tree_nodes.h: SHOW and EXPLAIN.

//! `SHOW`, `DESCRIBE` and `EXPLAIN`.

use crate::lex_string::LexString;
use crate::lex_user::LexUser;
use crate::parse_location::Pos;
use crate::parse_tree_items::{Expr, VarType};
use crate::parse_tree_nodes::{PtLimitClause, TableIdent};
use crate::sp_name::SpName;
use crate::statement::Statement;

/// `Show_cmd_type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShowCmdType {
    Standard,
    FullShow,
    ExtendedShow,
    ExtendedFullShow,
}

/// `LIKE 'x'` or `WHERE x`
#[derive(Clone, Debug, Default)]
pub struct WildOrWhere {
    pub wild: Option<LexString>,
    pub where_: Option<Expr>,
}

// What `SHOW PROFILE` shows, by the names and values in `sql/sql_profile.h`.
pub const PROFILE_CPU: u32 = 1 << 0;
pub const PROFILE_MEMORY: u32 = 1 << 1;
pub const PROFILE_BLOCK_IO: u32 = 1 << 2;
pub const PROFILE_CONTEXT: u32 = 1 << 3;
pub const PROFILE_PAGE_FAULTS: u32 = 1 << 4;
pub const PROFILE_IPC: u32 = 1 << 5;
pub const PROFILE_SWAPS: u32 = 1 << 6;
pub const PROFILE_SOURCE: u32 = 1 << 16;
pub const PROFILE_ALL: u32 = !0;

/// `PT_show_base` and the classes made from it: `PT_show_databases` is `Databases`.
#[derive(Clone, Debug)]
pub enum PtShow {
    BinaryLogStatus,
    BinlogEvents {
        opt_log_file_name: Option<LexString>,
        /// `LEX::mi.pos`: `FROM n`, or 4.
        pos: u64,
        opt_limit_clause: Option<Box<PtLimitClause>>,
    },
    Binlogs,
    Charsets(WildOrWhere),
    Collations(WildOrWhere),
    CountErrors,
    CountWarnings,
    CreateDatabase {
        if_not_exists: bool,
        name: LexString,
    },
    CreateEvent(Box<SpName>),
    CreateFunction(Box<SpName>),
    CreateLibrary(Box<SpName>),
    CreateMaskingPolicy {
        policy_name: LexString,
    },
    CreateProcedure(Box<SpName>),
    CreateTable(Box<TableIdent>),
    CreateTrigger(Box<SpName>),
    CreateUser(Box<LexUser>),
    CreateView(Box<TableIdent>),
    Databases(WildOrWhere),
    /// `None` is `ALL`, for the three.
    EngineLogs {
        opt_engine: Option<LexString>,
    },
    EngineMutex {
        opt_engine: Option<LexString>,
    },
    EngineStatus {
        opt_engine: Option<LexString>,
    },
    Engines,
    Errors {
        opt_limit_clause: Option<Box<PtLimitClause>>,
    },
    Events {
        opt_db: Option<LexString>,
        wild_or_where: Box<WildOrWhere>,
    },
    /// `SHOW COLUMNS`, and `DESCRIBE t x`, where `x` is the `wild`.
    Fields {
        show_cmd_type: ShowCmdType,
        table_ident: Box<TableIdent>,
        wild_or_where: Box<WildOrWhere>,
    },
    FunctionCode(Box<SpName>),
    Grants {
        opt_for_user: Option<Box<LexUser>>,
        opt_using_users: Vec<LexUser>,
    },
    Keys {
        extended_show: bool,
        table_ident: Box<TableIdent>,
        where_: Option<Expr>,
    },
    OpenTables {
        opt_db: Option<LexString>,
        wild_or_where: Box<WildOrWhere>,
    },
    Plugins,
    Privileges,
    ProcedureCode(Box<SpName>),
    Processlist {
        verbose: bool,
    },
    Profile {
        opts: u32,
        /// `FOR QUERY n`, or 0.
        thread_id: u32,
        opt_limit_clause: Option<Box<PtLimitClause>>,
    },
    Profiles,
    RelaylogEvents {
        opt_log_file_name: Option<LexString>,
        /// `LEX::mi.pos`: `FROM n`, or 4.
        pos: u64,
        opt_limit_clause: Option<Box<PtLimitClause>>,
        opt_channel_name: Option<LexString>,
    },
    ReplicaStatus {
        opt_channel_name: Option<LexString>,
    },
    Replicas,
    Status {
        var_type: VarType,
        wild_or_where: Box<WildOrWhere>,
    },
    StatusFunc(WildOrWhere),
    StatusLibrary(WildOrWhere),
    StatusProc(WildOrWhere),
    TableStatus {
        opt_db: Option<LexString>,
        wild_or_where: Box<WildOrWhere>,
    },
    Tables {
        show_cmd_type: ShowCmdType,
        opt_db: Option<LexString>,
        wild_or_where: Box<WildOrWhere>,
    },
    Triggers {
        full: bool,
        opt_db: Option<LexString>,
        wild_or_where: Box<WildOrWhere>,
    },
    Variables {
        var_type: VarType,
        wild_or_where: Box<WildOrWhere>,
    },
    Warnings {
        opt_limit_clause: Option<Box<PtLimitClause>>,
    },
}

/// `Explain_format_type`, those that a statement can name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplainFormatType {
    Traditional,
    Json,
    Tree,
}

impl ExplainFormatType {
    pub(crate) fn name(self) -> &'static str {
        match self {
            ExplainFormatType::Traditional => "TRADITIONAL",
            ExplainFormatType::Json => "JSON",
            ExplainFormatType::Tree => "TREE",
        }
    }
}

/// `opt_explain_options`
#[derive(Clone, Debug, Default)]
pub struct ExplainOptions {
    pub is_analyze: bool,
    /// `None`: as `explain_format` says.
    pub explain_format_type: Option<ExplainFormatType>,
    /// `INTO @a`
    pub explain_into_variable_name: Option<LexString>,
}

/// `PT_explain`
#[derive(Clone, Debug)]
pub struct PtExplain {
    pub pos: Pos,
    pub options: ExplainOptions,
    pub explainable: Explainable,
    /// `FOR DATABASE x`
    pub schema_name_for_explain: Option<LexString>,
}

#[derive(Clone, Debug)]
pub enum Explainable {
    /// `SELECT`, `INSERT`, `REPLACE`, `UPDATE`, `DELETE`
    Statement(Box<Statement>),
    /// `PT_explain_for_connection`
    ForConnection { thread_id: u32 },
}
