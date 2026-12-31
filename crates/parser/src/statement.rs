// Copyright (c) 2026, Oracle and/or its affiliates.

//! `Statement`: what `parse` makes of a text.

use crate::parse_tree_items::Expr;
use crate::parse_tree_nodes::{PtSelectStmt, PtSubquery};

/// A statement as a tree. MySQL has a `Parse_tree_root` for some, and writes the others into `LEX`; here each has a node.
#[derive(Debug, Default)]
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
}

/// What the parts of statements become that the server stores.
#[derive(Debug)]
pub enum PartialTree {
    /// `GrammarSelector::Expression`, `DerivedExpr`, `MaskingExpr`, and `GeneratedColumn`.
    Expression(Expr),
    CommonTableExpr(PtSubquery),
}
