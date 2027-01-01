// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item.h, sql/item_func.h.

//! Expressions. An `Item` lies in the arena `Items` of its statement and is named by its `ItemId`; whoever would hold an `Item *` in
//! MySQL holds the number. The classes other code tells apart are the variants of `ItemKind`; a function is a value of its own type
//! behind `dyn FuncImpl`, so that a new one needs no change here.
//!
//! # Making items
//!
//! `items.add(Item::…)` puts an item into the arena and gives its number. Literals: `Item::int_literal`, `decimal_literal`, `float_literal`, `string`, `hex`,
//! `bin`, `null`, `bool`; a parameter: `Item::param`; a column by its name: `Item::field(ItemIdent)`; a function with syntax of its own:
//! `Item::func(Box::new(ItemFuncPlus), [a, b])`; one called by its name: `item_create::find_native_function_builder` and `create_native`;
//! AND and OR: `items.new_cond`; a row: `ItemKind::Row`; an aggregate: `Item::sum(Box::new(ItemSumSum::sum(false)), [a], …)`; a reference: `items.new_ref`, to a *slot*.
//! A slot (`SlotId`) is MySQL's `Item **`: a place that holds an item and may be given another (`items.set_slot`).
//!
//! # Resolving
//!
//! `ResolveContext::fix_fields(&mut id)` settles types, collations and tables used; the number may change, since an item may be replaced.
//! Names, subqueries and the nesting of aggregates are asked of the caller's [`NameResolver`]. After a change below an item (a table became constant, an
//! operand was replaced): `items.update_used_tables(id)`. A condition of which only the truth matters is told so with `items.apply_is_true` before.
//!
//! # Evaluating
//!
//! `EvalContext::val_int(id)`, `val_real`, `val_decimal`, `val_str`, `val_date`, `val_datetime`, `val_time`, `val_bool`: a value, `None` for NULL, or
//! `Err` when an error has been reported. `val_native` gives it in the item's own type. Evaluating takes `&Items`; what an item remembers between rows lies
//! in cells of its own. A subquery, a stored function and a variable of a stored program are asked of the caller's [`ExprServices`].
//!
//! An aggregate is read after its group: `items.aggregates` finds those of an expression; before a group each gets `imp.clear()`, for each of its rows
//! `EvalContext::add_row(id)`. A group without rows is a `clear` only.
//!
//! # Columns
//!
//! `items.set_field(id, table, &tables[table], index)` once a column is found; it is read from `record[0]` of the table. `EvalContext::save_in_field`
//! stores an item in a field: of a table of the statement, or of a record of the caller's own, as the buffer of a key (`Place`).
//!
//! # A result
//!
//! `items.send_result_metadata(thd, protocol, fields, flags)`, then for each row `EvalContext::send_result_set_row(protocol, fields, &mut buffer)`. The parts:
//! `items.make_field(id)` describes the column, `EvalContext::send` gives its value. Items with `base.hidden` are not sent.
//!
//! # Text
//!
//! `items.to_text(thd, id, QT_…)`, or a [`Printer`] of one's own, whose `services` print subqueries and windows.
//!
//! # Going through items
//!
//! `items.walk`, `transform`, `compile`, `children`, `real_item`, `eq`, `are_equal`, `is_function_of_type`: see `walk.rs`. They stop at a subquery.

mod aggregate;
mod arg_comparator;
mod base;
mod context;
mod eval;
mod field_conv;
mod func;
mod item;
pub mod item_cmpfunc;
pub mod item_create;
pub mod item_func;
pub mod item_func_sp;
pub mod item_func_var;
pub mod item_gtid_func;
pub mod item_inetfunc;
pub mod item_json_func;
pub mod item_json_value;
pub mod item_pfs_func;
pub mod item_regexp_func;
pub mod item_strfunc;
mod item_sum;
pub mod item_timefunc;
mod literal;
mod param;
mod print;
mod protocol;
mod regexp_engine;
mod resolve;
mod sp_frame;
mod types;
mod user_lock;
mod walk;

pub use aggregate::*;
pub use arg_comparator::*;
pub use base::*;
pub use context::{EvalContext, ExprServices, NameResolver, NoServices, OpenTables, ResolveContext};
pub use eval::{int_as_double, round_to_i64};
pub use field_conv::*;
pub use func::*;
pub use handler::Buf;
pub use item::*;
pub use item_json_func::json_text;
pub use item_sum::*;
pub use print::*;
pub use resolve::*;
pub use sp_frame::SpFrame;
pub use strings::my_charset_bin;
pub use types::{Functype, Sumfunctype};
pub use user_lock::*;
pub use walk::Walk;
