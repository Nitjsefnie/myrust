// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4: sql/sql_yacc.yy, sql/sql_lex.cc, sql/lex.h, sql/parse_tree_*.h.

//! SQL text to parse tree, with no knowledge of tables or sessions.
//!
//! `parse` takes a text and says what the session has set (`ParserOptions`). The grammar has all rules of MySQL's,
//! but few actions yet: a statement is accepted or refused as its syntax demands, and no tree is made.

pub mod bison;
pub mod client_charset;
pub mod error;
mod lex_string;
mod parse_location;
mod parse_tree_hints;
mod sql_lex;
mod sql_lex_hash;
mod sql_lex_hints;
pub mod sql_mode;
mod sql_parse;

macro_rules! grammar {
    ($name:ident, $file:literal) => {
        #[allow(
            unused_variables,
            unused_mut,
            unused_assignments,
            unused_braces,
            unused_imports,
            dead_code,
            unreachable_code,
            clippy::all
        )]
        mod $name {
            include!(concat!(env!("OUT_DIR"), $file));
        }
    };
}
grammar!(sql_hints, "/sql_hints.rs");
grammar!(sql_yacc, "/sql_yacc.rs");

pub use lex_string::LexString;
pub use parse_location::{Pos, SymbolLocation};
pub use parse_tree_hints::{HintParamTable, HintValue, OptHints, PtHint, PtHintList};
pub use sql_lex::CppText;
pub use sql_parse::{GrammarSelector, Parsed, ParserOptions, parse};

#[cfg(test)]
mod calc;
