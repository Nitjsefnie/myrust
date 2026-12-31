// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_create.cc.

//! The functions that are called by name. A function that has syntax of its own is made by the resolver from its parse tree node.

use crate::{FuncImpl, Item, ItemId, ResolveContext};
use session::Reported;

/// One line of `func_array`: how many arguments it takes, and how it is made.
pub struct Builder {
    pub name: &'static str,
    pub min_args: usize,
    pub max_args: usize,
    pub make: fn() -> Box<dyn FuncImpl>,
}

/// Sorted by name; names in lower case.
static FUNC_ARRAY: &[Builder] = &[];

/// `find_native_function_builder`
pub fn find_native_function_builder(name: &[u8]) -> Option<&'static Builder> {
    let known = |b: &Builder| b.name.bytes().cmp(name.iter().map(u8::to_ascii_lowercase));
    FUNC_ARRAY.binary_search_by(known).ok().map(|i| &FUNC_ARRAY[i])
}

/// `Create_native_func::create_native`
pub fn create_native(
    cx: &mut ResolveContext,
    builder: &Builder,
    name: &[u8],
    args: &[ItemId],
) -> Result<ItemId, Reported> {
    if !(builder.min_args..=builder.max_args).contains(&args.len()) {
        return Err(cx
            .thd
            .my_error(errors::ER_WRONG_PARAMCOUNT_TO_NATIVE_FCT, &[name.into()]));
    }
    Ok(cx.items.add(Item::func((builder.make)(), args.iter().copied())))
}
