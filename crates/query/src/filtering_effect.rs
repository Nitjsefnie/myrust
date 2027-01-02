// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item_cmpfunc.cc, sql/item_func.cc, sql/item.cc (get_filtering_effect).

//! Which share of a table's rows a condition is guessed to let through.
//! Not here: histograms.

use crate::opt_costmodel::TableCosts;
use handler::{Bitmap, FieldType};
use item::item_cmpfunc::{ItemFuncBetween, ItemFuncIn, ItemMultiEq};
use item::{Functype, ItemFunc, ItemId, ItemKind, Items, OpenTables, TableId, TableMap};

pub const COND_FILTER_ALLPASS: f32 = 1.0;
pub const COND_FILTER_EQUALITY: f32 = 0.1;
pub const COND_FILTER_INEQUALITY: f32 = 0.3333;
pub const COND_FILTER_BETWEEN: f32 = 0.1111;
/// The access method has changed since the filter was computed.
pub const COND_FILTER_STALE: f32 = -1.0;
pub const COND_FILTER_STALE_NO_CONST: f32 = -2.0;

pub struct Filtering<'a> {
    pub items: &'a Items,
    pub tables: &'a OpenTables,
    pub filter_for_table: TableMap,
    /// The tables whose rows are known by then.
    pub read_tables: TableMap,
    /// Columns that the access method has taken into account.
    pub fields_to_ignore: &'a Bitmap,
    pub rows_in_table: f64,
}

impl Filtering<'_> {
    fn column(&self, item: ItemId) -> Option<(TableId, u16)> {
        match &self.items[self.items.real_item(item)].kind {
            ItemKind::Field(f) => Some((f.table?, f.field_index)),
            _ => None,
        }
    }

    fn is_null_item(&self, item: ItemId) -> bool {
        matches!(self.items[item].kind, ItemKind::Null)
    }

    /// `get_cond_filter_default_probability`
    fn default_probability(&self, (table, field): (TableId, u16), default: f32) -> f32 {
        let field = &self.tables[table].share.fields[field as usize];
        let mut distinct = self.rows_in_table;
        match field.real_type() {
            FieldType::Enum => {
                if let handler::FieldKind::Enum { typelib, .. } = &field.kind {
                    distinct = distinct.min(typelib.names.len() as f64);
                }
            }
            FieldType::Bit => distinct = distinct.min(2f64.powi(field.field_length as i32)),
            _ => {}
        }
        ((1.0 / distinct) as f32).max(default)
    }

    /// `contributes_to_filter`: the column of the table that a function compares with something that is known.
    fn contributes(&self, id: ItemId, f: &ItemFunc) -> Option<(TableId, u16)> {
        self.contributes_of(id, &f.args)
    }

    /// The MATCH that a comparison compares with a constant.
    fn compares_match(&self, f: &ItemFunc) -> Option<ItemId> {
        let [a, b] = f.args[..] else { return None };
        let (items, is_const) = (self.items, |id: ItemId| self.items[id].base.const_item());
        let of = |x: ItemId, y| (items.is_function_of_type(x, Functype::Ft) && is_const(y)).then_some(x);
        of(a, b).or_else(|| of(b, a))
    }

    fn contributes_of(&self, id: ItemId, args: &[ItemId]) -> Option<(TableId, u16)> {
        if self.items[id].base.used_tables & !self.read_tables != self.filter_for_table {
            return None;
        }
        let mut usable = None;
        let mut comparable = args.len() == 1;
        for &arg in args {
            let base = &self.items[arg].base;
            if matches!(self.items[self.items.real_item(arg)].kind, ItemKind::Subselect(_)) {
                if !base.const_for_execution() {
                    return None;
                }
                comparable = true;
                continue;
            }
            match self.column(arg).filter(|_| base.used_tables == self.filter_for_table) {
                Some(c) if !self.fields_to_ignore.is_set(c.1.into()) && usable.is_none() => usable = Some(c),
                _ => comparable = true,
            }
        }
        usable.filter(|_| comparable)
    }

    fn nullable(&self, (table, field): (TableId, u16)) -> bool {
        self.tables[table].share.fields[field as usize].is_nullable()
    }

    /// `get_filtering_effect`
    pub fn of(&self, id: ItemId) -> f32 {
        let items = self.items;
        let item = &items[id];
        let default = |f: &ItemFunc, filter| match self.contributes(id, f) {
            Some(c) => self.default_probability(c, filter),
            None => COND_FILTER_ALLPASS,
        };
        let inverse = |filter: f32| {
            if filter == COND_FILTER_ALLPASS {
                filter
            } else {
                1.0 - filter
            }
        };
        let f = match &item.kind {
            ItemKind::Func(f) => f,
            ItemKind::Cond(_) if item.base.used_tables & self.filter_for_table == 0 => return COND_FILTER_ALLPASS,
            ItemKind::Cond(c) if c.is_and => return c.list.iter().map(|&i| self.of(i)).product(),
            ItemKind::Cond(c) => {
                return c
                    .list
                    .iter()
                    .map(|&i| self.of(i))
                    .fold(0.0, |all, one| all + one - all * one);
            }
            ItemKind::Field(f) => {
                let own = item.base.used_tables == self.filter_for_table;
                return match f
                    .table
                    .filter(|_| own && !self.fields_to_ignore.is_set(f.field_index.into()))
                {
                    Some(t) => 1.0 - self.default_probability((t, f.field_index), COND_FILTER_EQUALITY),
                    None => COND_FILTER_ALLPASS,
                };
            }
            ItemKind::Ref(r) if r.target.is_some() => return self.of(items.ref_item(r)),
            _ => return COND_FILTER_ALLPASS,
        };
        // `<nop>` is a kind of NOT for MySQL, too.
        let is_nop = || f.imp.as_any().is::<item::item_cmpfunc::ItemFuncNotAll>();
        match f.imp.functype() {
            functype if functype == Functype::Not || is_nop() => {
                let filter = self.of(f.args[0]);
                if filter >= 0.0 { inverse(filter) } else { filter }
            }
            Functype::Eq if f.args.iter().any(|&a| self.is_null_item(a)) => 0.0,
            Functype::Equal if f.args.iter().any(|&a| self.is_null_item(a)) => match self.contributes(id, f) {
                None => COND_FILTER_ALLPASS,
                Some(c) if !self.nullable(c) => 0.0,
                Some(c) => self.default_probability(c, COND_FILTER_EQUALITY),
            },
            Functype::Match => self.of(f.args[0]),
            // What it searches for is no operand of its own.
            Functype::Ft => match self.contributes_of(id, &f.args[..f.args.len() - 1]) {
                Some(c) => self.default_probability(c, COND_FILTER_BETWEEN),
                None => COND_FILTER_ALLPASS,
            },
            Functype::Lt | Functype::Le | Functype::Gt | Functype::Ge if self.compares_match(f).is_some() => {
                self.of(self.compares_match(f).expect("just asked"))
            }
            Functype::Eq | Functype::Equal | Functype::Isnull => default(f, COND_FILTER_EQUALITY),
            Functype::Ne | Functype::Isnotnull => inverse(default(f, COND_FILTER_EQUALITY)),
            Functype::Lt | Functype::Le | Functype::Gt | Functype::Ge => default(f, COND_FILTER_INEQUALITY),
            Functype::Between => {
                let filter = default(f, COND_FILTER_BETWEEN);
                let negated = f
                    .imp
                    .as_any()
                    .downcast_ref::<ItemFuncBetween>()
                    .is_some_and(|b| b.negated);
                if negated { inverse(filter) } else { filter }
            }
            Functype::Like => default(f, COND_FILTER_BETWEEN),
            Functype::In => self.of_in(id, f),
            Functype::Xor => {
                let (a, b) = (self.of(f.args[0]), self.of(f.args[1]));
                if a == COND_FILTER_ALLPASS || b == COND_FILTER_ALLPASS {
                    return COND_FILTER_ALLPASS;
                }
                a * (1.0 - b) + (1.0 - a) * b
            }
            Functype::MultiEq => self.of_multi_eq(id, f),
            _ => COND_FILTER_ALLPASS,
        }
    }

    fn of_in(&self, id: ItemId, f: &ItemFunc) -> f32 {
        const IN_MAX_FILTER: f32 = 0.5;
        let imp = f.imp.as_any().downcast_ref::<ItemFuncIn>();
        let base = &self.items[id].base;
        if base.used_tables & !self.read_tables != self.filter_for_table || imp.is_some_and(|i| i.dep_subq_in_list()) {
            return COND_FILTER_ALLPASS;
        }
        // `get_single_col_filtering_effect`
        let single = |item: ItemId| match self.column(item) {
            Some(c)
                if self.items[item].base.used_tables == self.filter_for_table
                    && !self.fields_to_ignore.is_set(c.1.into()) =>
            {
                self.default_probability(c, COND_FILTER_EQUALITY)
            }
            _ => COND_FILTER_ALLPASS,
        };
        let one = match &self.items[f.args[0]].kind {
            ItemKind::Row(row) => row.iter().map(|&i| single(i)).product(),
            _ => single(f.args[0]),
        };
        if one == COND_FILTER_ALLPASS {
            return one;
        }
        let filter = ((f.args.len() - 1) as f32 * one).min(IN_MAX_FILTER);
        if imp.is_some_and(|i| i.negated) {
            1.0 - filter
        } else {
            filter
        }
    }

    fn of_multi_eq(&self, id: ItemId, f: &ItemFunc) -> f32 {
        if self.items[id].base.used_tables & self.filter_for_table == 0 {
            return COND_FILTER_ALLPASS;
        }
        let imp = f.imp.as_any().downcast_ref::<ItemMultiEq>();
        let mut comparable = imp.is_some_and(|m| m.const_arg.is_some());
        let mut filter = COND_FILTER_ALLPASS;
        for &arg in &f.args {
            let used = self.items[arg].base.used_tables;
            let Some((table, field)) = self.column(arg) else {
                continue;
            };
            if used & self.read_tables != 0 {
                comparable = true;
            } else if used == self.filter_for_table {
                if self.fields_to_ignore.is_set(field.into()) {
                    comparable = true;
                    continue;
                }
                let mut current = self.default_probability((table, field), COND_FILTER_EQUALITY);
                let open = &self.tables[table];
                let starts = open.share.fields[field as usize].key_start;
                let known = |k: &u32| starts >> k & 1 != 0 && open.has_records_per_key(*k, 0);
                if let Some(key) = (0..open.share.keys.len() as u32).find(known) {
                    current = (open.records_per_key(key, 0) / self.rows_in_table) as f32;
                }
                filter *= current.min(1.0);
            }
        }
        if comparable { filter } else { COND_FILTER_ALLPASS }
    }
}
