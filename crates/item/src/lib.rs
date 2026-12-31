// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item.h, sql/item_func.h.

//! Expressions. An `Item` lies in the arena `Items` of its statement and is named by its `ItemId`; whoever would hold an `Item *` in
//! MySQL holds the number. The classes other code tells apart are the variants of `ItemKind`; a function is a value of its own type
//! behind `dyn FuncImpl`, so that a new one needs no change here.
//!
//! Life of an item: made (by the resolver from the parse tree) → `ResolveContext::fix_fields` (types, collations, tables used; needs
//! `&mut Items`) → evaluated with `EvalContext::val_int` and the others (`&Items`; what it remembers between rows is in cells of its own).

mod base;
mod context;
mod eval;
mod func;
mod item;
pub mod item_create;
pub mod item_func;
mod literal;
mod resolve;
mod types;

pub use base::*;
pub use context::{EvalContext, ExprServices, NameResolver, NoServices, OpenTables, ResolveContext};
pub use eval::{int_as_double, round_to_i64};
pub use func::*;
pub use item::*;
pub use literal::*;
pub use resolve::*;
pub use strings::my_charset_bin;
pub use types::{Functype, Sumfunctype};
