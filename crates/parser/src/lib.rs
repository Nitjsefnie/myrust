// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4: sql/sql_yacc.yy, sql/sql_lex.cc, sql/lex.h, sql/parse_tree_*.h.

//! SQL text to parse tree, with no knowledge of tables or sessions.
//!
//! `parse` takes a text and says what the session has set (`ParserOptions`); `Parsed::statement` is the tree. How to walk it:
//!
//! - `Statement::Select` holds a `PtSelectStmt`; its `qe` is a `PtQueryExpressionBody`, a position and a `kind`. The outermost
//!   kind is `QueryExpression` (WITH, ORDER BY, LIMIT around a body), or `Locking` around that. The body is a
//!   `QuerySpecification` (one SELECT), a `SetOperation`, `ExplicitTable`, `TableValueConstructor`, or in parentheses a
//!   `QueryExpression` again.
//! - An expression is a `PtExpr`: `pos` and a `kind`, named after the class whose constructor MySQL's grammar calls, with its
//!   arguments. `PtExprKind::Func` has every class that takes expressions only. `for_each_child` goes one level down.
//! - A table is a `PtTableReference`: `pos` and a `kind`.
//! - `Node<T>` is a box: it derefs, and `into_inner` moves the value out.
//! - `Pos::cpp` counts in the text without version comments, which `Parsed::cpp` makes; `Pos::raw` in the text as it came.
//!
//! A statement without a node yet is `Statement::Todo` with the grammar's name of it. What MySQL checks while it
//! contextualizes and itemizes (two INTO, names of functions, aggregates in the wrong place) is not checked here.

pub mod bison;
pub mod client_charset;
pub mod error;
mod json_syntax_check;
mod lex_string;
mod lex_user;
mod parse_location;
mod parse_tree_accounts;
mod parse_tree_admin;
mod parse_tree_column_attrs;
mod parse_tree_ddl;
mod parse_tree_dml;
mod parse_tree_helpers;
mod parse_tree_hints;
mod parse_tree_items;
mod parse_tree_node_base;
mod parse_tree_nodes;
mod parse_tree_partitions;
mod parse_tree_replication;
mod parse_tree_server;
mod parse_tree_set;
mod parse_tree_show;
mod parse_tree_sp;
mod parse_tree_window;
mod sp_head;
mod sp_name;
mod sp_pcontext;
pub mod sql_digest;
mod sql_lex;
mod sql_lex_hash;
mod sql_lex_hints;
pub mod sql_mode;
mod sql_parse;
mod statement;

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
pub use lex_user::{LexMfa, LexUser};
pub use parse_location::{Pos, SymbolLocation};
pub use parse_tree_accounts::*;
pub use parse_tree_admin::*;
pub use parse_tree_column_attrs::*;
pub use parse_tree_ddl::*;
pub use parse_tree_dml::*;
pub use parse_tree_hints::{HintParamTable, HintValue, OptHints, PtHint, PtHintList};
pub use parse_tree_items::*;
pub use parse_tree_node_base::Node;
pub use parse_tree_nodes::*;
pub use parse_tree_partitions::*;
pub use parse_tree_replication::*;
pub use parse_tree_server::*;
pub use parse_tree_set::*;
pub use parse_tree_show::*;
pub use parse_tree_sp::*;
pub use parse_tree_window::*;
pub use sp_head::SpNames;
pub use sp_name::SpName;
pub use sp_pcontext::*;
pub use sql_lex::CppText;
pub use sql_lex_hash::{is_keyword, is_lex_native_function};
pub use sql_parse::{GrammarSelector, Parsed, ParserOptions, parse};
pub use statement::*;

#[cfg(test)]
mod calc;
