// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4: the stored programs of sql/sql_yacc.yy, sql/sp_head.h, sql/sp_instr.h, sql/sql_signal.h,
// sql/sql_get_diagnostics.h, sql/event_parse_data.h.

//! Stored programs: procedures, functions, triggers, events, libraries, and the statements that only they have.
//!
//! The body is the list of instructions that MySQL makes while it parses, each with the tree of its statement or expression. Every name of a
//! label, cursor, condition or variable is gone from it: the parser knows the scopes, and puts offsets in their places.

use crate::lex_string::LexString;
use crate::lex_user::LexUser;
use crate::parse_location::SymbolLocation;
use crate::parse_tree_column_attrs::PtType;
use crate::parse_tree_items::Expr;
use crate::parse_tree_nodes::{PtSelectStmt, TableIdent};
use crate::sp_name::SpName;
use crate::sp_pcontext::{SpConditionValue, SpHandlerId, SpPcontextId, SpPcontexts};
use crate::statement::Statement;
use errors::*;
use mysys::my_time::IntervalType;
use strings::CharsetInfo;

/// `sp_instr`. Its number is its place in the list.
#[derive(Clone, Debug)]
pub struct SpInstr {
    /// `m_parsing_ctx`: where its handlers are looked for.
    pub ctx: SpPcontextId,
    pub kind: SpInstrKind,
}

/// `sp_lex_instr` of an expression.
#[derive(Clone, Debug)]
pub struct SpExpr {
    pub expr: Expr,
    /// The raw text that MySQL keeps for it: from the end of the keyword before it to its end.
    pub query: SymbolLocation,
}

/// The classes of `sql/sp_instr.h`. A destination of 0 is none.
#[derive(Clone, Debug)]
pub enum SpInstrKind {
    /// `sp_instr_stmt`
    Stmt {
        query: SpQuery,
        statement: Box<Statement>,
    },
    /// `sp_instr_set`; `None`: NULL.
    Set {
        offset: u32,
        value: Option<SpExpr>,
    },
    /// `sp_instr_set_trigger_field`: `SET NEW.x = ...`
    SetTriggerField {
        name: LexString,
        value: SpExpr,
    },
    /// `sp_instr_jump`
    Jump {
        dest: u32,
    },
    /// `sp_instr_jump_if_not`; `cont_dest`: where a CONTINUE handler goes on if the condition fails with an error.
    JumpIfNot {
        dest: u32,
        cont_dest: u32,
        expr: SpExpr,
    },
    /// `sp_instr_set_case_expr`
    SetCaseExpr {
        cont_dest: u32,
        id: u32,
        expr: SpExpr,
    },
    /// `sp_instr_jump_case_when`
    JumpCaseWhen {
        dest: u32,
        cont_dest: u32,
        id: u32,
        expr: SpExpr,
    },
    /// `sp_instr_freturn`
    Freturn(SpExpr),
    /// `sp_instr_hpush_jump`: the handler begins right behind it.
    HpushJump {
        dest: u32,
        handler: SpHandlerId,
    },
    /// `sp_instr_hpop`
    Hpop,
    /// `sp_instr_hreturn`; without a destination: to where the condition was raised.
    Hreturn {
        dest: u32,
    },
    /// `sp_instr_cpush`
    Cpush {
        cursor_idx: u32,
        select: Box<PtSelectStmt>,
        query: SymbolLocation,
    },
    /// `sp_instr_cpop`
    Cpop {
        count: u32,
    },
    /// `sp_instr_copen`, `sp_instr_cclose`
    Copen {
        cursor_idx: u32,
    },
    Cclose {
        cursor_idx: u32,
    },
    /// `sp_instr_cfetch`
    Cfetch {
        cursor_idx: u32,
        vars: Vec<u32>,
    },
    /// `sp_instr_error`
    Error {
        code: u32,
    },
}

/// The text of a statement, in the raw text of the program.
#[derive(Clone, Copy, Debug)]
pub struct SpQuery {
    pub at: SymbolLocation,
    /// A value of `SET`: the text is `SET` and that place.
    pub is_set: bool,
}

/// `sp_head::m_instructions`, `m_root_parsing_ctx`
#[derive(Clone, Debug, Default)]
pub struct SpProgram {
    pub instructions: Vec<SpInstr>,
    pub contexts: SpPcontexts,
}

/// `expr_start` and `expr` of `sp_opt_default`.
pub(crate) type SpDefault = Option<Box<SpExpr>>;

/// `enum_sp_type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnumSpType {
    Function,
    Procedure,
    Trigger,
    Event,
    Library,
}

/// `enum_sp_data_access`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpDataAccess {
    ContainsSql,
    NoSql,
    ReadsSqlData,
    ModifiesSqlData,
}

/// `st_sp_chistics`; `None` is not given.
#[derive(Clone, Debug, Default)]
pub struct SpChistics {
    pub comment: Option<LexString>,
    /// `SQL` if none is given, but in `ALTER` and for a library.
    pub language: Option<LexString>,
    /// `SQL SECURITY DEFINER`
    pub suid: Option<bool>,
    pub detistic: Option<bool>,
    pub daccess: Option<SpDataAccess>,
    /// `USING (...)`; an empty list takes them away.
    pub imported_libraries: Option<Vec<LibraryWithAlias>>,
}

/// `PT_library_with_alias`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryWithAlias {
    pub name: SpName,
    pub alias: Option<LexString>,
}

/// One characteristic.
#[derive(Clone, Debug)]
pub enum SpChistic {
    Comment(LexString),
    Language(LexString),
    DataAccess(SpDataAccess),
    Suid(bool),
    Using(Vec<LibraryWithAlias>),
    Deterministic(bool),
}

/// The body of a stored program: what `sp_head::set_body_end` makes.
#[derive(Clone, Debug)]
pub struct SpBody {
    pub code: SpCode,
    /// `m_body`: the text without version comments; MySQL strips the space at its ends. In another language it is the code.
    pub body: Box<[u8]>,
    /// `m_body_utf8`: the same in `utf8mb3`, introducers and all.
    pub body_utf8: Box<[u8]>,
    /// `stmt_definition_end`, an offset in the text without comments.
    pub definition_end: u32,
    /// `sp_head::m_flags`: bits `SP_*`.
    pub flags: u32,
}

#[derive(Clone, Debug)]
pub enum SpCode {
    Sql(Box<SpProgram>),
    /// `AS '...'`, in another language: without instructions.
    External(Box<SpProgram>),
}

// `sp_head::m_flags`
pub const SP_HAS_RETURN: u32 = 1;
pub const SP_MULTI_RESULTS: u32 = 8;
pub const SP_CONTAINS_DYNAMIC_SQL: u32 = 16;
/// `SET autocommit`, `SET PASSWORD`
pub const SP_HAS_SET_AUTOCOMMIT_STMT: u32 = 64;
pub const SP_HAS_COMMIT_OR_ROLLBACK: u32 = 128;
pub const SP_HAS_SQLCOM_RESET: u32 = 1024;
pub const SP_HAS_SQLCOM_FLUSH: u32 = 2048;
pub const SP_HAS_TEMP_TABLE_DDL: u32 = 8192;

/// `CREATE PROCEDURE`, `CREATE FUNCTION`
#[derive(Clone, Debug)]
pub struct CreateRoutine {
    /// `Procedure` or `Function`
    pub type_: EnumSpType,
    pub definer: Option<Box<LexUser>>,
    pub if_not_exists: bool,
    pub name: Box<SpName>,
    /// `m_params`: the text between the parentheses, offsets in the text without comments.
    pub params_text: SymbolLocation,
    /// Of a function.
    pub returns: Option<(Box<PtType>, Option<&'static CharsetInfo>)>,
    pub chistics: Box<SpChistics>,
    pub body: SpBody,
    /// `stmt_definition_begin`: where `PROCEDURE` or `FUNCTION` stands.
    pub definition_begin: u32,
}

/// `ALTER PROCEDURE`, `ALTER FUNCTION`
#[derive(Clone, Debug)]
pub struct AlterRoutine {
    pub type_: EnumSpType,
    pub name: Box<SpName>,
    pub chistics: Box<SpChistics>,
}

/// `enum_trigger_event_type`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TriggerEvent {
    Insert,
    Update,
    Delete,
}

/// `CREATE TRIGGER`
#[derive(Clone, Debug)]
pub struct CreateTrigger {
    pub definer: Option<Box<LexUser>>,
    pub if_not_exists: bool,
    pub name: Box<SpName>,
    /// `BEFORE`, not `AFTER`.
    pub is_before: bool,
    pub event: TriggerEvent,
    pub table_ident: TableIdent,
    /// `LEX::ident`: from the table's name to `EACH`, offsets in the text without comments.
    pub on_table: SymbolLocation,
    /// `FOLLOWS` (true) or `PRECEDES` another trigger.
    pub ordering: Option<(bool, LexString)>,
    pub body: SpBody,
    pub definition_begin: u32,
}

/// `ev_schedule_time`
#[derive(Clone, Debug)]
pub enum EventSchedule {
    Every {
        expression: Expr,
        interval: IntervalType,
        /// `None`: `NOW()`
        starts: Option<Expr>,
        ends: Option<Expr>,
    },
    At(Expr),
}

/// `Event_parse_data::enum_status`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventStatus {
    Enabled,
    Disabled,
    ReplicaSideDisabled,
}

/// `CREATE EVENT`, `ALTER EVENT`; `None` is not given.
#[derive(Clone, Debug)]
pub struct EventStatement {
    pub is_alter: bool,
    pub definer: Option<Box<LexUser>>,
    pub if_not_exists: bool,
    pub name: Box<SpName>,
    /// Always there in `CREATE EVENT`, as the body.
    pub schedule: Option<Box<EventSchedule>>,
    /// `ON COMPLETION PRESERVE`
    pub on_completion_preserve: Option<bool>,
    pub rename_to: Option<Box<SpName>>,
    pub status: Option<EventStatus>,
    pub comment: Option<LexString>,
    pub body: Option<Box<SpBody>>,
    /// Where `EVENT` stands, in the text without comments.
    pub definition_begin: u32,
}

/// `PT_create_library_stmt`
#[derive(Clone, Debug)]
pub struct CreateLibrary {
    pub if_not_exists: bool,
    pub name: Box<SpName>,
    pub comment: Option<LexString>,
    pub language: LexString,
    pub source_code: LexString,
    /// Hexadecimal or binary digits.
    pub is_binary: bool,
}

/// `Item_result`, of `CREATE FUNCTION ... SONAME`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UdfType {
    String,
    Real,
    Decimal,
    Int,
}

/// `udf_func`
#[derive(Clone, Debug)]
pub struct CreateUdf {
    pub is_aggregate: bool,
    pub if_not_exists: bool,
    pub name: LexString,
    pub returns: UdfType,
    pub dl: LexString,
}

/// `PT_create_masking_policy_stmt`
#[derive(Clone, Debug)]
pub struct CreateMaskingPolicy {
    pub if_not_exists: bool,
    pub policy_name: LexString,
    pub argument_name: LexString,
    pub expr: Expr,
}

macro_rules! condition_items {
    ($($name:ident $sql:literal)*) => {
        /// `enum_condition_item_name`, `Condition_information_item::Name`
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum ConditionItemName { $($name,)* }

        impl ConditionItemName {
            pub fn name(self) -> &'static str {
                match self { $(ConditionItemName::$name => $sql,)* }
            }
        }
    };
}
condition_items! {
    ClassOrigin "CLASS_ORIGIN"
    SubclassOrigin "SUBCLASS_ORIGIN"
    ConstraintCatalog "CONSTRAINT_CATALOG"
    ConstraintSchema "CONSTRAINT_SCHEMA"
    ConstraintName "CONSTRAINT_NAME"
    CatalogName "CATALOG_NAME"
    SchemaName "SCHEMA_NAME"
    TableName "TABLE_NAME"
    ColumnName "COLUMN_NAME"
    CursorName "CURSOR_NAME"
    MessageText "MESSAGE_TEXT"
    MysqlErrno "MYSQL_ERRNO"
    ReturnedSqlstate "RETURNED_SQLSTATE"
}

/// `SIGNAL`, `RESIGNAL`
#[derive(Clone, Debug)]
pub struct SignalStatement {
    pub is_resignal: bool,
    /// An `Sqlstate`; `None` in `RESIGNAL` only.
    pub condition: Option<SpConditionValue>,
    /// `Set_signal_information`
    pub set: SignalItems,
}

/// `signal_information_item_list`
pub type SignalItems = Vec<(ConditionItemName, Expr)>;

/// `GET DIAGNOSTICS`
#[derive(Clone, Debug)]
pub struct GetDiagnostics {
    /// `STACKED`, not `CURRENT`.
    pub is_stacked: bool,
    pub information: DiagnosticsInformation,
}

/// `Diagnostics_information`
#[derive(Clone, Debug)]
pub enum DiagnosticsInformation {
    /// `Statement_information`; the flag says `ROW_COUNT`, not `NUMBER`.
    Statement(Vec<(DiagnosticsTarget, bool)>),
    /// `Condition_information`
    Condition {
        number: Expr,
        items: Vec<(DiagnosticsTarget, ConditionItemName)>,
    },
}

/// `simple_target_specification`
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiagnosticsTarget {
    /// A variable of the stored program.
    SpVar(u32),
    /// `@a`
    UserVar(LexString),
}

/// `is_not_allowed_in_function`: what a program with these `flags` may not do where no result set can be sent; the error and its argument.
pub fn not_allowed_in_function(flags: u32, place: &str) -> Option<(u32, Option<&str>)> {
    let has = |flag| flags & flag != 0;
    Some(match () {
        _ if has(SP_CONTAINS_DYNAMIC_SQL) => (ER_STMT_NOT_ALLOWED_IN_SF_OR_TRG, Some("Dynamic SQL")),
        _ if has(SP_MULTI_RESULTS) => (ER_SP_NO_RETSET, Some(place)),
        _ if has(SP_HAS_SET_AUTOCOMMIT_STMT) => (ER_SP_CANT_SET_AUTOCOMMIT, None),
        _ if has(SP_HAS_COMMIT_OR_ROLLBACK) => (ER_COMMIT_NOT_ALLOWED_IN_SF_OR_TRG, None),
        _ if has(SP_HAS_SQLCOM_RESET) => (ER_STMT_NOT_ALLOWED_IN_SF_OR_TRG, Some("RESET")),
        _ if has(SP_HAS_SQLCOM_FLUSH) => (ER_STMT_NOT_ALLOWED_IN_SF_OR_TRG, Some("FLUSH")),
        _ => return None,
    })
}
