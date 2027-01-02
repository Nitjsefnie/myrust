// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_func.h, sql/item_func.cc (Item_func_match), sql/item_cmpfunc.h (Item_func_match_predicate).

//! MATCH ... AGAINST.

use crate::*;
use errors::*;
use handler::{
    FT_BOOL, FT_EXPAND, FT_SORTED, FieldType, FtHints, FtInfo, FtOperation, HA_CAN_FULLTEXT, HA_CAN_FULLTEXT_EXT,
    HA_FULLTEXT, NO_SUCH_KEY, Table,
};
use session::{Reported, Thd};
use std::cell::{Cell, RefCell};
use strings::SqlString;

/// `Item_func_match`. Its last argument is `against`, which MySQL keeps apart from the columns.
///
/// Equal ones of a query block share the result of one search, that of their `master`; what is said below of the master
/// alone is not looked at in the others.
pub struct ItemFuncMatch {
    pub flags: u32,
    /// The FULLTEXT index.
    /// shortcut: `NO_SUCH_KEY`, a search without an index, which only an engine without `HA_CAN_FULLTEXT_EXT` can do, is refused when
    /// it is begun; add `concat_ws` with MyISAM's FULLTEXT indexes.
    pub key: Cell<u32>,
    pub cmp_collation: Cell<DTCollation>,
    pub table_ref: Cell<Option<TableId>>,
    pub master: Cell<Option<ItemId>>,
    /// Of the master: the scan of its index gives the rows, and with each its rank.
    pub score_from_index_scan: Cell<bool>,
    /// Of the master: the result of the search, once `init_search` has made it.
    pub ft_handler: RefCell<Option<Box<dyn FtInfo>>>,
    /// Of the master: for the engine.
    pub hints: Cell<FtHints>,
    /// Of the master: it is the whole condition of WHERE, alone or compared with a number.
    pub simple_expression: Cell<bool>,
    /// Of the master: it stands in conditions only, so that its rank need not be known.
    pub used_in_where_only: Cell<bool>,
}

/// A copy has made no search.
impl Clone for ItemFuncMatch {
    fn clone(&self) -> ItemFuncMatch {
        ItemFuncMatch {
            key: self.key.clone(),
            cmp_collation: self.cmp_collation.clone(),
            table_ref: self.table_ref.clone(),
            ..ItemFuncMatch::new(self.flags, self.used_in_where_only.get())
        }
    }
}

impl ItemFuncMatch {
    pub fn new(flags: u32, used_in_where_only: bool) -> ItemFuncMatch {
        ItemFuncMatch {
            flags,
            key: Cell::new(0),
            cmp_collation: Cell::default(),
            table_ref: Cell::new(None),
            master: Cell::new(None),
            score_from_index_scan: Cell::new(false),
            ft_handler: RefCell::new(None),
            hints: Cell::new(FtHints::new(flags)),
            simple_expression: Cell::new(false),
            used_in_where_only: Cell::new(used_in_where_only),
        }
    }

    /// `allows_search_on_non_indexed_columns`
    fn allows_search_on_non_indexed_columns(&self, table: &Table) -> bool {
        self.flags & FT_BOOL != 0 && table.state.cached_table_flags & HA_CAN_FULLTEXT_EXT == 0
    }

    /// `set_hints_op`
    pub fn set_hints_op(&self, op_type: FtOperation, op_value: f64) {
        self.hints.update(|hints| FtHints {
            op_type,
            op_value,
            ..hints
        });
    }

    /// `Ft_hints::set_hint_flag`
    pub fn set_hint_flag(&self, flag: u32) {
        self.hints.update(|hints| FtHints {
            flags: hints.flags | flag,
            ..hints
        });
    }

    /// `Ft_hints::set_hint_limit`
    pub fn set_hint_limit(&self, limit: u64) {
        self.hints.update(|hints| FtHints { limit, ..hints });
    }

    /// `can_skip_ranking`
    pub fn can_skip_ranking(&self) -> bool {
        let hints = self.hints.get();
        hints.flags & FT_SORTED == 0 && self.used_in_where_only.get() && hints.op_type == FtOperation::No
    }

    /// `get_count`; it has searched.
    pub fn get_count(&self) -> u64 {
        self.ft_handler.borrow().as_ref().map_or(0, |ft| ft.count_matches())
    }
}

impl FuncImpl for ItemFuncMatch {
    fn func_name(&self) -> &'static str {
        "match"
    }
    fn functype(&self) -> Functype {
        Functype::Ft
    }
    fn base(&self) -> Base {
        Base::Real
    }
    fn null_on_null(&self) -> bool {
        false
    }
    fn real_op(&self, cx: &mut EvalContext, _me: &ItemBase, _args: &[ItemId]) -> Val<f64> {
        let items = cx.items;
        let master = self.master.get().map_or(self, |master| items.match_master(master).1);
        let mut ft_handler = master.ft_handler.borrow_mut();
        // It is asked for before the search when the optimizer takes it for a constant.
        let (Some(ft), Some(table)) = (&mut *ft_handler, self.table_ref.get()) else {
            return Ok(Some(-1.0));
        };
        let table = &cx.tables[table];
        if table.nullable && table.null_row {
            return Ok(Some(0.0));
        }
        let rank = if master.score_from_index_scan.get() {
            ft.get_relevance()
        } else {
            ft.find_relevance(table.file.ft_doc_id())
        };
        Ok(Some(rank.into()))
    }
    fn val_int(&self, cx: &mut EvalContext, me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        Ok(self.val_real(cx, me, args)?.map(|rank| (rank != 0.0).into()))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        let (against, columns) = args.split_last().expect("the parser gave it");
        p.text("(match ");
        p.args(columns);
        p.text(" against (");
        p.item(*against);
        if self.flags & FT_BOOL != 0 {
            p.text(" in boolean mode");
        } else if self.flags & FT_EXPAND != 0 {
            p.text(" with query expansion");
        }
        p.text("))");
    }
    fn eq_specific(&self, other: &dyn FuncImpl) -> bool {
        other.as_any().downcast_ref::<Self>().is_some_and(|other| {
            self.flags | FT_SORTED == other.flags | FT_SORTED
                && self.key == other.key
                && self.table_ref == other.table_ref
        })
    }
    fn cleanup(&self) {
        self.score_from_index_scan.set(false);
        self.ft_handler.replace(None);
    }
    crate::func_boilerplate!();
}

/// `Item_func_match_predicate`: MATCH where a condition is asked for.
#[derive(Clone)]
pub struct ItemFuncMatchPredicate;

impl FuncImpl for ItemFuncMatchPredicate {
    fn func_name(&self) -> &'static str {
        "match"
    }
    fn functype(&self) -> Functype {
        Functype::Match
    }
    fn base(&self) -> Base {
        Base::Int
    }
    fn init(&mut self, me: &mut ItemBase) {
        me.set_data_type_bool();
    }
    fn is_bool_func(&self) -> bool {
        true
    }
    fn resolve_type(&mut self, _: &mut ResolveContext, _: &mut ItemBase, _: &mut [ItemId]) -> Result<(), Reported> {
        Ok(())
    }
    /// The argument may be a column of a temporary table by now, whose `val_int` would round the rank.
    fn int_op(&self, cx: &mut EvalContext, _me: &ItemBase, args: &[ItemId]) -> Val<i64> {
        Ok(cx.val_real(args[0])?.map(|rank| (rank != 0.0).into()))
    }
    fn print(&self, p: &mut Printer, _me: &ItemBase, args: &[ItemId]) {
        p.item(args[0]);
    }
    crate::func_boilerplate!();
}

impl Items {
    /// The MATCH that `id` is.
    pub fn as_match(&self, id: ItemId) -> Option<&ItemFuncMatch> {
        match &self[id].kind {
            ItemKind::Func(f) => f.imp.as_any().downcast_ref(),
            _ => None,
        }
    }

    /// `get_master` of a MATCH
    pub fn match_master(&self, id: ItemId) -> (ItemId, &ItemFuncMatch) {
        let func = self.as_match(id).expect("the caller looked");
        func.master.get().map_or((id, func), |master| self.match_master(master))
    }

    /// `set_master`: `id` takes its result from `master`.
    pub fn set_match_master(&self, id: ItemId, master: ItemId) {
        let [func, of] = [id, master].map(|id| self.as_match(id).expect("the caller looked"));
        let in_where_only = of.used_in_where_only.get() && func.used_in_where_only.get();
        of.used_in_where_only.set(in_where_only);
        func.master.set(Some(master));
    }
}

impl ResolveContext<'_> {
    /// `Item_func_match::fix_fields`, of the function that the caller has taken out of the arena.
    pub(crate) fn fix_match(&mut self, me: &mut ItemBase, func: &mut ItemFunc) -> Result<(), Reported> {
        me.nullable = true;
        let args = &mut func.args;
        let saved = self.names.mark_used_columns(MarkColumns::None);
        let mut fix = || {
            for arg in args.iter_mut() {
                self.fix_fields(arg)?;
                self.check_cols(*arg, 1)?;
                crate::resolve::add_argument(me, &self.items[*arg].base, false);
            }
            Ok(())
        };
        let fixed: Result<(), Reported> = fix();
        self.names.mark_used_columns(saved);
        let (&mut against, columns) = args.split_last_mut().expect("the parser gave it");
        if fixed.is_err() || !self.items[against].base.const_for_execution() {
            return Err(self.thd.my_error(ER_WRONG_ARGUMENTS, &["AGAINST".into()]));
        }
        self.propagate_default_type(against, FieldType::Varchar)?;

        let imp = func.imp.as_any().downcast_ref::<ItemFuncMatch>();
        let imp = imp.expect("the caller looked");
        let mut allows_multi_table_search = true;
        let (mut table, mut last_used) = (TableId(0), 0);
        for column in columns.iter_mut() {
            *column = self.items.real_item(*column);
            let field = match &self.items[*column].kind {
                ItemKind::Field(f) if f.ident.depended_from.is_none() => f.table,
                _ => None,
            };
            let Some(of) = field else {
                return Err(self.thd.my_error(ER_WRONG_ARGUMENTS, &["MATCH".into()]));
            };
            (table, last_used) = (of, self.items[*column].base.used_tables);
            allows_multi_table_search &= imp.allows_search_on_non_indexed_columns(&self.tables[of]);
            self.items.disable_constant_propagation(*column);
        }
        if me.used_tables & !INNER_TABLE_BIT != last_used {
            imp.key.set(NO_SUCH_KEY);
        }
        if imp.key.get() == NO_SUCH_KEY && !allows_multi_table_search {
            return Err(self.thd.my_error(ER_WRONG_ARGUMENTS, &["MATCH".into()]));
        }
        imp.table_ref.set(Some(table));
        if self.tables[table].state.cached_table_flags & HA_CAN_FULLTEXT == 0 {
            return Err(self.thd.my_error(ER_TABLE_CANT_HANDLE_FT, &[]));
        }
        let fields: Vec<u16> = columns
            .iter()
            .filter_map(|&column| match &self.items[column].kind {
                ItemKind::Field(f) => Some(f.field_index),
                _ => None,
            })
            .collect();
        self.names.fulltext_searched(self.tables, table, &fields);
        imp.cmp_collation.set(self.agg_item_collations("match", columns, 0)?);
        me.fixed = true;
        Ok(())
    }
}

impl ItemFuncMatch {
    /// `fix_index`: finds the FULLTEXT index whose columns are `columns` in any order. `keys_in_use_for_query` are those that the
    /// index hints leave, which count in boolean mode only.
    pub fn fix_index(
        &self,
        thd: &mut Thd,
        tables: &OpenTables,
        columns: &[u16],
        keys_in_use_for_query: u64,
        use_invisible_indexes: bool,
    ) -> Result<(), Reported> {
        let Some(table) = self.table_ref.get().map(|table| &tables[table]) else {
            return Err(thd.my_error(ER_FT_MATCHING_KEY_NOT_FOUND, &[]));
        };
        if self.key.get() == NO_SUCH_KEY {
            return Ok(());
        }
        let usable = match self.flags & FT_BOOL != 0 {
            true => keys_in_use_for_query,
            false => table.share.usable_indexes(use_invisible_indexes),
        };
        // A column that is named twice counts twice.
        let count = |part: &[handler::KeyPart]| {
            let of = |column: &u16| part.iter().filter(|p| p.field_index == *column).count();
            columns.iter().map(of).sum::<usize>()
        };
        let keys = table.share.keys.iter().enumerate();
        let fulltext = keys.filter(|(i, key)| key.flags & HA_FULLTEXT != 0 && usable >> i & 1 != 0);
        let counted: Vec<(u32, usize, usize)> = fulltext
            .map(|(i, key)| (i as u32, count(key.user_parts()), key.user_parts().len()))
            .collect();
        let max = counted.iter().map(|&(_, n, _)| n).max().unwrap_or(0);
        let fits = |&&(_, n, parts): &&(u32, usize, usize)| n == max && max > 0 && max >= columns.len() && max >= parts;
        let key = match counted.iter().find(fits) {
            Some(&(key, ..)) => key,
            None if self.allows_search_on_non_indexed_columns(table) => NO_SUCH_KEY,
            None => return Err(thd.my_error(ER_FT_MATCHING_KEY_NOT_FOUND, &[])),
        };
        self.key.set(key);
        Ok(())
    }
}

impl EvalContext<'_> {
    /// `Item_func_match::init_search`: the search itself, once for all that are equal.
    pub fn init_search(&mut self, id: ItemId) -> Result<(), Reported> {
        let items = self.items;
        if !items[id].base.fixed {
            return Ok(());
        }
        let (id, func) = items.match_master(id);
        let (ItemKind::Func(f), Some(table)) = (&items[id].kind, func.table_ref.get()) else {
            return Ok(());
        };
        if func.ft_handler.borrow().is_some() {
            return Ok(());
        }
        let collation = func.cmp_collation.get().collation;
        let mut value = SqlString::default();
        let against = *f.args.last().expect("the parser gave it");
        if self.val_str(against, &mut value)?.is_none() {
            value = SqlString::from_bytes(b"", collation);
        }
        if value.charset() != collation {
            let given = std::mem::take(&mut value);
            value.copy_converted(given.as_bytes(), given.charset(), collation);
        }
        if !self.tables[table].created {
            return Err(self.thd.my_error(ER_NO_FT_MATERIALIZED_SUBQUERY, &[]));
        }
        let hints = func.hints.get();
        let ft = self.tables[table].ft_init_ext_with_hints(self.thd, func.key.get(), &value, &hints)?;
        func.ft_handler.replace(Some(ft));
        self.thd.check_error()
    }
}
