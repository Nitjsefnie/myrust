// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4: sql/sql_yacc.yy, sql/sql_lex.cc, sql/lex.h, sql/parse_tree_*.h.

//! SQL text to parse tree, with no knowledge of tables or sessions.

pub mod bison;
mod parse_location;

pub use parse_location::{Pos, SymbolLocation};

#[cfg(test)]
mod calc;
