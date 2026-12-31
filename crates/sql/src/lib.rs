// Copyright (c) 1999, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_parse.cc.

//! Statements: from the text that a client sends to its answer.
//!
//! [`Sql`] is the `protocol::Dispatcher` of the server. A statement is parsed, its command is found by its tree, and each command has its
//! function in the module named after MySQL's file.

mod set_var;
mod sql_error;
mod sql_parse;
mod sql_select;

/// The statements of all sessions are answered by it.
pub struct Sql;
