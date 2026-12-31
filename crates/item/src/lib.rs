// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item.h, sql/item_func.h.

//! Expressions. An `Item` lies in the arena `Items` of its statement and is named by its `ItemId`; whoever would hold an `Item *` in
//! MySQL holds the number. The classes other code tells apart are the variants of `ItemKind`; a function is a value of its own type
//! behind `dyn FuncImpl`, so that a new one needs no change here.
//!
//! Life of an item: made (by the resolver from the parse tree) → `fix_fields` (types, collations, tables used; needs `&mut Items`) →
//! evaluated (`&Items`; what it remembers between rows is in cells of its own).

mod context;
mod func;
mod item;
mod types;

pub use context::{EvalContext, ExprServices, NameResolver, OpenTables, ResolveContext};
pub use func::{FuncImpl, ItemFunc};
pub use item::*;
pub use types::{Functype, Sumfunctype};
