// Copyright (c) 1999, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, `parse_sql` of sql/sql_parse.cc and `my_sql_parser_error` of sql/sql_yacc.yy.

//! Runs the parser on one statement.

use crate::bison::{Stack, Stop};
use crate::client_charset::ClientCharset;
use crate::error::{ErrorArg, Message, ParseError, Reported, Warning};
use crate::lex_user::LexUser;
use crate::parse_tree_ddl::{ViewAlgorithm, ViewCreateMode, ViewSuid};
use crate::parse_tree_replication::{LexReplicaConnection, LexSourceInfo};
use crate::parse_tree_server::ServerOptions;
use crate::sp_head::{SpHead, SpNames};
use crate::sql_digest::SqlDigestStorage;
use crate::sql_lex::{CppText, LexInputStream};
use crate::sql_yacc;
use crate::statement::Statement;
use errors::*;
use std::cell::Cell;
use strings::CharsetInfo;

/// `MY_YACC_MAX`: how many symbols may be open.
const MY_YACC_MAX: usize = 32000;

/// What the text is: a whole statement, or a part of one that the server has stored.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GrammarSelector {
    #[default]
    Statement,
    /// The partitioning of a table.
    Partition,
    /// The expression of a generated column.
    GeneratedColumn,
    /// An expression.
    Expression,
    /// The subquery of a common table expression.
    CommonTableExpr,
    /// An expression pushed down into a derived table.
    DerivedExpr,
    MaskingExpr,
}

impl GrammarSelector {
    /// The token put before the text.
    pub(crate) fn token(self) -> Option<u32> {
        Some(match self {
            GrammarSelector::Statement => return None,
            GrammarSelector::Partition => sql_yacc::GRAMMAR_SELECTOR_PART,
            GrammarSelector::GeneratedColumn => sql_yacc::GRAMMAR_SELECTOR_GCOL,
            GrammarSelector::Expression => sql_yacc::GRAMMAR_SELECTOR_EXPR,
            GrammarSelector::CommonTableExpr => sql_yacc::GRAMMAR_SELECTOR_CTE,
            GrammarSelector::DerivedExpr => sql_yacc::GRAMMAR_SELECTOR_DERIVED_EXPR,
            GrammarSelector::MaskingExpr => sql_yacc::GRAMMAR_SELECTOR_MASKING_EXPR,
        })
    }
}

/// What of the session decides how a text is read.
#[derive(Clone, Copy)]
pub struct ParserOptions<'a> {
    /// `character_set_client`
    pub charset: &'a dyn ClientCharset,
    pub sql_mode: u64,
    pub default_collation_for_utf8mb4: &'static CharsetInfo,
    pub selector: GrammarSelector,
    /// A prepared statement: `?` is a parameter.
    pub prepare: bool,
    /// The text is a part of a statement of this program.
    pub program: Option<&'a SpNames>,
    /// `CLIENT_MULTI_STATEMENTS`: another statement may follow after a semicolon.
    pub multi_statements: bool,
    pub collation_connection: &'static CharsetInfo,
    pub character_set_filesystem: &'static CharsetInfo,
    pub lower_case_table_names: u8,
    /// `CLIENT_NO_SCHEMA`: the client does not want database names before those of tables.
    pub client_no_schema: bool,
    /// The definition of a JSON duality view that is stored already, or a condition for one.
    pub parsing_json_duality_view: bool,
    /// The session starts the server (`THD::is_bootstrap_system_thread`): it may send nothing.
    pub bootstrap_system_thread: bool,
    /// `find_native_function_builder`: whether the server has a function of its own of this name.
    pub is_native_function: fn(&[u8]) -> bool,
    /// Makes the digest of the statement, at most so many bytes long (`max_digest_length`).
    pub digest: Option<usize>,
}

impl Default for ParserOptions<'_> {
    fn default() -> Self {
        ParserOptions {
            charset: &crate::client_charset::Utf8mb4,
            sql_mode: 0,
            default_collation_for_utf8mb4: strings::my_charset_utf8mb4_0900_ai_ci,
            selector: GrammarSelector::Statement,
            prepare: false,
            program: None,
            multi_statements: false,
            collation_connection: strings::my_charset_utf8mb4_0900_ai_ci,
            character_set_filesystem: strings::my_charset_bin,
            lower_case_table_names: 0,
            client_no_schema: false,
            parsing_json_duality_view: false,
            bootstrap_system_thread: false,
            is_native_function: |_| false,
            digest: None,
        }
    }
}

/// `LEX::create_view_*`, as far as they are read before the view's name.
#[derive(Default)]
pub(crate) struct ViewSettings {
    pub mode: ViewCreateMode,
    pub algorithm: ViewAlgorithm,
    pub materialization: bool,
    pub suid: ViewSuid,
}

/// What the actions of the grammar work on.
pub(crate) struct Parser<'a> {
    pub lip: LexInputStream<'a>,
    pub collation_connection: &'static CharsetInfo,
    pub character_set_filesystem: &'static CharsetInfo,
    pub lower_case_table_names: u8,
    pub client_no_schema: bool,
    pub parsing_json_duality_view: bool,
    /// `LEX::create_view_type` is `JSON_DUALITY_VIEW`.
    pub create_json_duality_view: bool,
    pub bootstrap_system_thread: bool,
    /// `LEX::contains_plaintext_password`
    pub contains_plaintext_password: bool,
    /// `LEX::definer`, as given.
    pub definer: Option<Box<LexUser>>,
    pub create_view: ViewSettings,
    /// `LEX::mi`
    pub mi: LexSourceInfo,
    /// `LEX::replica_connection`
    pub replica_connection: LexReplicaConnection,
    /// `LEX::server_options`
    pub server_options: ServerOptions,
    /// `LEX::query_tables` is not empty, for `FLUSH TABLES`.
    pub has_query_tables: bool,
    /// The first error of `make_cmd()`, which comes after a syntax error anywhere in the statement.
    pub deferred: Option<Reported>,
    /// Where the parameters stand in the raw text.
    pub param_list: Vec<u32>,
    /// `LEX::sphead`: the stored program that is being parsed.
    pub sphead: Option<Box<SpHead>>,
    /// `set_current_stmt_start_ptr`: where the statement of a stored program begins.
    pub stmt_start: u32,
    /// `is_native_function`, for those that are called by name.
    pub is_native_function: fn(&[u8]) -> bool,
    pub statement: Statement,
}

/// A statement that the grammar accepts.
#[derive(Debug)]
pub struct Parsed {
    pub statement: Statement,
    /// Where each `?` stands in the raw text.
    pub param_list: Vec<u32>,
    pub warnings: Vec<Warning>,
    /// The text must not come into a log as it is.
    pub contains_plaintext_password: bool,
    /// Where the next statement begins, if there is one.
    pub next_statement: Option<usize>,
    /// How to get the text without version comments, in which `Pos::cpp` counts.
    pub cpp: CppText,
    /// Bytes that MySQL changes in the text (offset, new byte), so that nobody runs a comment for a later version.
    pub patches: Vec<(u32, u8)>,
    pub digest: Option<SqlDigestStorage>,
}

thread_local! {
    /// The stack of the last statement that this thread has parsed.
    static STACK: Cell<Option<Stack<sql_yacc::Value>>> = const { Cell::new(None) };
}

/// Parses one statement.
pub fn parse(text: &[u8], options: &ParserOptions) -> Result<Parsed, ParseError> {
    let mut parser = Parser {
        lip: LexInputStream::new(text, options),
        collation_connection: options.collation_connection,
        character_set_filesystem: options.character_set_filesystem,
        lower_case_table_names: options.lower_case_table_names,
        client_no_schema: options.client_no_schema,
        parsing_json_duality_view: options.parsing_json_duality_view
            || options.selector == GrammarSelector::DerivedExpr,
        create_json_duality_view: false,
        bootstrap_system_thread: options.bootstrap_system_thread,
        contains_plaintext_password: false,
        definer: None,
        create_view: ViewSettings::default(),
        mi: LexSourceInfo::default(),
        replica_connection: LexReplicaConnection::default(),
        server_options: ServerOptions::default(),
        has_query_tables: false,
        deferred: None,
        param_list: Vec::new(),
        sphead: options.program.map(|names| Box::new(SpHead::of_names(names))),
        stmt_start: 0,
        is_native_function: options.is_native_function,
        statement: Statement::Empty,
    };
    let mut stack = STACK.take().unwrap_or_default();
    let result = stack.parse(
        &sql_yacc::YYTABLES,
        &mut parser,
        MY_YACC_MAX,
        |p| Ok(p.lip.lex()),
        sql_yacc::reduce,
        |p, at| Err::<(), Reported>(p.lip.parse_error_at(at.raw.start, ErrorArg::Text(ER_SYNTAX_ERROR))),
    );
    if stack.clear() {
        STACK.set(Some(stack));
    }
    let warnings = std::mem::take(&mut parser.lip.warnings);
    match result.and_then(|()| parser.deferred.take().map_or(Ok(()), |error| Err(Stop::Abort(error)))) {
        Ok(()) => {
            let (cpp, patches) = parser.lip.take_cpp();
            Ok(Parsed {
                statement: parser.statement,
                param_list: parser.param_list,
                warnings,
                contains_plaintext_password: parser.contains_plaintext_password,
                next_statement: parser.lip.found_semicolon.map(|at| at as usize),
                cpp,
                patches,
                digest: parser.lip.digest.map(|digest| digest.digest_storage),
            })
        }
        Err(stop) => Err(ParseError {
            message: match stop {
                Stop::Abort(message) => *message,
                Stop::Error | Stop::Overflow => Message::new(ER_DA_OOM, vec![]),
            },
            warnings,
        }),
    }
}
