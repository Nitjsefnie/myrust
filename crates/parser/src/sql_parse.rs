// Copyright (c) 1999, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, `parse_sql` of sql/sql_parse.cc and `my_sql_parser_error` of sql/sql_yacc.yy.

//! Runs the parser on one statement.

use crate::bison::{Stack, Stop};
use crate::client_charset::ClientCharset;
use crate::error::{ErrorArg, Message, ParseError, Reported, Warning};
use crate::sql_lex::{CppText, LexInputStream};
use crate::sql_yacc;
use errors::*;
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
    /// `CLIENT_MULTI_STATEMENTS`: another statement may follow after a semicolon.
    pub multi_statements: bool,
}

impl Default for ParserOptions<'_> {
    fn default() -> Self {
        ParserOptions {
            charset: &crate::client_charset::Utf8mb4,
            sql_mode: 0,
            default_collation_for_utf8mb4: strings::my_charset_utf8mb4_0900_ai_ci,
            selector: GrammarSelector::Statement,
            prepare: false,
            multi_statements: false,
        }
    }
}

/// What the actions of the grammar work on.
pub(crate) struct Parser<'a> {
    pub lip: LexInputStream<'a>,
}

/// A statement that the grammar accepts.
#[derive(Debug)]
pub struct Parsed {
    pub warnings: Vec<Warning>,
    /// Where the next statement begins, if there is one.
    pub next_statement: Option<usize>,
    /// How to get the text without version comments, in which `Pos::cpp` counts.
    pub cpp: CppText,
    /// Bytes that MySQL changes in the text (offset, new byte), so that nobody runs a comment for a later version.
    pub patches: Vec<(u32, u8)>,
}

/// Parses one statement.
pub fn parse(text: &[u8], options: &ParserOptions) -> Result<Parsed, ParseError> {
    let mut parser = Parser {
        lip: LexInputStream::new(text, options),
    };
    let result = Stack::default().parse(
        &sql_yacc::YYTABLES,
        &mut parser,
        MY_YACC_MAX,
        |p| Ok(p.lip.lex()),
        sql_yacc::reduce,
        |p, at| Err::<(), Reported>(p.lip.parse_error_at(at.raw.start, ErrorArg::Text(ER_SYNTAX_ERROR))),
    );
    let warnings = std::mem::take(&mut parser.lip.warnings);
    match result {
        Ok(()) => {
            let (cpp, patches) = parser.lip.take_cpp();
            Ok(Parsed {
                warnings,
                next_statement: parser.lip.found_semicolon.map(|at| at as usize),
                cpp,
                patches,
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
