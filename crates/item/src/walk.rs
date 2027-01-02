// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item.h, sql/item.cc, sql/item_func.cc, sql/item_cmpfunc.cc, sql/item_row.cc, sql/item_sum.cc.

//! Items as trees: going through them, changing them, comparing them, and what they gather from their parts.
//!
//! MySQL's processors and transformers are virtual functions of `Item`; here they are closures that match on the kind. None of these goes into
//! the query of a subquery, which belongs to the crate above: a closure that wants to does it when it sees the `ItemKind::Subselect`.

use crate::*;
use session::Reported;
use smallvec::SmallVec;

/// `enum_walk`: whether an item comes before its parts, after them, or both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Walk {
    Prefix,
    Postfix,
    PrefixPostfix,
}

type Children = SmallVec<ItemId, 4>;

impl Items {
    /// The items this one stands on, in their order.
    pub fn children(&self, id: ItemId) -> Children {
        match &self[id].kind {
            ItemKind::Func(f) => f.args.iter().copied().collect(),
            ItemKind::Cond(ItemCond { list, .. }) | ItemKind::Row(list) | ItemKind::Sum(ItemSum { args: list, .. }) => {
                list.iter().copied().collect()
            }
            ItemKind::Ref(r) => r.target.map(|slot| self.slot(slot)).into_iter().collect(),
            ItemKind::Cache(ItemCache { example: one, .. })
            | ItemKind::DefaultValue(Some(one))
            | ItemKind::InsertValue(one)
            | ItemKind::ValuesColumn(one)
            | ItemKind::Subselect(ItemSubselect {
                kind: SubselectKind::In { left: one } | SubselectKind::AllAny { left: one, .. },
                ..
            }) => [*one].into_iter().collect(),
            ItemKind::NameConst { name, value } => [*name, *value].into_iter().collect(),
            _ => Children::new(),
        }
    }

    /// Puts another item in the place of the `i`th of `children`.
    pub fn set_child(&mut self, id: ItemId, i: usize, child: ItemId) {
        let place = match &mut self[id].kind {
            ItemKind::Func(f) => &mut f.args[i],
            ItemKind::Cond(ItemCond { list, .. }) | ItemKind::Row(list) | ItemKind::Sum(ItemSum { args: list, .. }) => {
                &mut list[i]
            }
            ItemKind::Ref(r) => {
                let slot = r.target.expect("the reference has a target");
                return self.set_slot(slot, child);
            }
            ItemKind::Cache(ItemCache { example: one, .. })
            | ItemKind::DefaultValue(Some(one))
            | ItemKind::InsertValue(one)
            | ItemKind::ValuesColumn(one)
            | ItemKind::Subselect(ItemSubselect {
                kind: SubselectKind::In { left: one } | SubselectKind::AllAny { left: one, .. },
                ..
            }) => one,
            ItemKind::NameConst { name, value } => [name, value][i],
            _ => unreachable!("this kind of item has no children"),
        };
        *place = child;
    }

    /// `WalkItem`: calls `f` for the item and all it stands on until it returns `true`, and returns whether it did.
    pub fn walk(&self, id: ItemId, order: Walk, f: &mut dyn FnMut(&Items, ItemId) -> bool) -> bool {
        order != Walk::Postfix && f(self, id)
            || self.children(id).into_iter().any(|child| self.walk(child, order, f))
            || order != Walk::Prefix && f(self, id)
    }

    /// `transform`: from the leaves up, `f` gives what stands in the place of each item.
    pub fn transform(
        &mut self,
        id: ItemId,
        f: &mut dyn FnMut(&mut Items, ItemId) -> Result<ItemId, Reported>,
    ) -> Result<ItemId, Reported> {
        self.compile(id, &mut |_, _| true, f)
    }

    /// `compile`: as `transform`, but only of the parts of those items for which `analyzer` says so on the way down.
    pub fn compile(
        &mut self,
        id: ItemId,
        analyzer: &mut dyn FnMut(&Items, ItemId) -> bool,
        f: &mut dyn FnMut(&mut Items, ItemId) -> Result<ItemId, Reported>,
    ) -> Result<ItemId, Reported> {
        if !analyzer(self, id) {
            return Ok(id);
        }
        for (i, child) in self.children(id).into_iter().enumerate() {
            let new = self.compile(child, analyzer, f)?;
            if new == child {
                continue;
            }
            // A reference gives way to what its target became.
            if matches!(self[id].kind, ItemKind::Ref(_)) {
                return Ok(new);
            }
            self.set_child(id, i, new);
        }
        f(self, id)
    }

    /// `real_item`: what a reference leads to.
    pub fn real_item(&self, mut id: ItemId) -> ItemId {
        loop {
            match &self[id].kind {
                ItemKind::Ref(ItemRef { target: Some(slot), .. }) => id = self.slot(*slot),
                ItemKind::ValuesColumn(target) => id = *target,
                _ => return id,
            }
        }
    }

    /// `unwrap_for_eq`: without references, caches and the wrappers of GROUP BY WITH ROLLUP.
    pub fn unwrap_for_eq(&self, mut id: ItemId) -> ItemId {
        loop {
            id = self.real_item(id);
            match &self[id].kind {
                ItemKind::Cache(c) => id = c.example,
                ItemKind::Func(f) if f.imp.functype() == Functype::RollupGroupItem => id = f.args[0],
                _ => return id,
            }
        }
    }

    /// `unwrap_rollup_group`
    pub fn unwrap_rollup_group(&self, id: ItemId) -> ItemId {
        match &self[id].kind {
            ItemKind::Func(f) if f.imp.functype() == Functype::RollupGroupItem => f.args[0],
            _ => id,
        }
    }

    /// `Item_sum::unwrap_sum`: the aggregate behind the switcher of GROUP BY WITH ROLLUP.
    pub fn unwrap_sum(&self, id: ItemId) -> ItemId {
        id
    }

    /// `ItemsAreEqual`
    pub fn are_equal(&self, a: ItemId, b: ItemId) -> bool {
        self.eq(self.unwrap_for_eq(a), self.unwrap_for_eq(b))
    }

    /// `Item::eq`: whether they always have the same value, as far as it can be told from their text.
    pub fn eq(&self, a: ItemId, b: ItemId) -> bool {
        a == b || self.eq_in(a, self, b, None)
    }

    /// The same for an expression of a generated column, whose items are its table's own; `table` is what that is called here.
    pub fn eq_in(&self, a: ItemId, other: &Items, b: ItemId, table: Option<TableId>) -> bool {
        use ItemKind::*;
        if table.is_none() && a == b {
            return true;
        }
        let (x, y) = (&self[a], &other[b]);
        let same = |a, b| self.eq_in(a, other, b, table);
        let collation = x.base.collation.collation;
        let all_equal = |s: &[ItemId], t: &[ItemId]| {
            let equal = |(&a, &b): (&ItemId, &ItemId)| same(self.unwrap_for_eq(a), other.unwrap_for_eq(b));
            s.len() == t.len() && s.iter().zip(t).all(equal)
        };
        match (&x.kind, &y.kind) {
            (Ref(r), Ref(s)) if matches!(r.kind, RefKind::View { .. }) => {
                matches!(s.kind, RefKind::View { .. }) && self.real_item(a) == other.real_item(b)
            }
            (Ref(r), _) => {
                let target = r.target.filter(|_| !matches!(r.kind, RefKind::View { .. }));
                target.is_some_and(|slot| same(self.slot(slot), other.real_item(b)))
            }
            (Field(_), Ref(_)) => same(a, other.real_item(b)),
            (Field(f), Field(g)) if x.base.fixed && y.base.fixed => {
                f.table == table.or(g.table)
                    && f.field_index == g.field_index
                    && collation == y.base.collation.collation
            }
            (Field(f), Field(g)) => {
                let cs = strings::my_charset_utf8mb3_general_ci;
                let named = |name: &[u8]| cs.strcasecmp(name, &f.ident.field_name) == 0;
                let same_table = match (&f.ident.table_name, &g.ident.table_name) {
                    (Some(s), Some(t)) => {
                        let same_db = match (&f.ident.db_name, &g.ident.db_name) {
                            (Some(s), Some(t)) => s == t,
                            _ => true,
                        };
                        cs.strcasecmp(s, t) == 0 && same_db
                    }
                    _ => true,
                };
                y.base.item_name.name.as_deref().is_some_and(named) && same_table
            }
            (Null, Null) => true,
            (HexBin(s), HexBin(t)) => strings::sortcmp(s, t, collation) == 0,
            (Literal(s), Literal(t)) => match (&s.value, &t.value) {
                (CachedValue::Int(v), CachedValue::Int(w)) => v == w && x.base.unsigned_flag == y.base.unsigned_flag,
                (CachedValue::Real(v), CachedValue::Real(w)) => v == w,
                (CachedValue::Decimal(v), CachedValue::Decimal(w)) => mysys::my_decimal::my_decimal_cmp(v, w).is_eq(),
                (CachedValue::String(v), CachedValue::String(w)) => {
                    collation == y.base.collation.collation && strings::sortcmp(v, w, collation) == 0
                }
                (CachedValue::Date(v), CachedValue::Date(w)) => v.for_comparison() == w.for_comparison(),
                (CachedValue::Time(v), CachedValue::Time(w)) => v.for_comparison() == w.for_comparison(),
                (CachedValue::Datetime(v), CachedValue::Datetime(w)) => {
                    mysys::my_time::my_time_compare(v, w).is_eq() && x.base.decimals == y.base.decimals
                }
                _ => false,
            },
            // `Item_func_json_extract::eq`: paths are equal in every collation of their character set.
            (Func(f), Func(g))
                if (f.imp.functype(), g.imp.functype()) == (Functype::JsonExtract, Functype::JsonExtract) =>
            {
                let equal = |(&a, &b): (&ItemId, &ItemId)| match (&self[a].kind, &other[b].kind) {
                    (Literal(s), Literal(t)) => match (&s.value, &t.value) {
                        (CachedValue::String(v), CachedValue::String(w)) => {
                            v.charset().csname == w.charset().csname && strings::stringcmp(v, w).is_eq()
                        }
                        _ => same(a, b),
                    },
                    _ => same(a, b),
                };
                f.args.len() == g.args.len() && f.args.iter().zip(&g.args).all(equal)
            }
            (Func(f), Func(g)) => {
                f.imp.functype() == g.imp.functype()
                    && f.imp.func_name().eq_ignore_ascii_case(g.imp.func_name())
                    && all_equal(&f.args, &g.args)
                    && f.imp.eq_specific(&*g.imp)
            }
            (Cond(c), Cond(d)) => c.is_and == d.is_and && all_equal(&c.list, &d.list),
            (Sum(s), Sum(t)) => {
                s.functype == t.functype
                    && s.window == t.window
                    && s.imp.func_name().eq_ignore_ascii_case(t.imp.func_name())
                    && s.imp.eq_specific(&*t.imp)
                    && all_equal(&s.args, &t.args)
            }
            (Param(_), _) | (Cache(_), _) | (_, Param(_)) | (_, Cache(_)) => false,
            (DefaultValue(Some(s)), DefaultValue(Some(t))) | (InsertValue(s), InsertValue(t)) => same(*s, *t),
            (
                TriggerField { new_row, name, .. },
                TriggerField {
                    new_row: n, name: m, ..
                },
            ) => new_row == n && name.eq_ignore_ascii_case(m),
            (s, t) => {
                std::mem::discriminant(s) == std::mem::discriminant(t) && x.base.item_name.eq_safe(&y.base.item_name)
            }
        }
    }

    /// `eq_by_collation`: equal when both are read in this collation.
    pub fn eq_by_collation(&mut self, a: ItemId, b: ItemId, cs: &'static strings::CharsetInfo) -> bool {
        let saved = [a, b].map(|id| std::mem::replace(&mut self[id].base.collation.collation, cs));
        let equal = self.eq(a, b);
        self[a].base.collation.collation = saved[0];
        self[b].base.collation.collation = saved[1];
        equal
    }

    /// `update_used_tables`: gathers the tables used, those that may not be NULL, and the properties again from the leaves up, after
    /// something below has changed: a table was found to be constant, or an item was replaced.
    pub fn update_used_tables(&mut self, id: ItemId) {
        // Of a reference to an outer query block the target is that block's.
        let outer = matches!(&self[id].kind, ItemKind::Ref(r) if r.ident.depended_from.is_some());
        let children = self.children(id);
        if !outer {
            children.iter().for_each(|&child| self.update_used_tables(child));
        }
        self.gather_used_tables(id);
    }

    /// The part of `update_used_tables` that is about the item itself.
    pub fn gather_used_tables(&mut self, id: ItemId) {
        let children = self.children(id);
        let (mut used, mut not_null, mut properties) = (0, 0, 0);
        for &child in &children {
            let base = &self[child].base;
            used |= base.used_tables;
            not_null |= base.not_null_tables;
            properties |= base.accum_properties;
        }
        let item = &self[id];
        let kept = item.base.accum_properties & PROP_HAS_GROUPING_SET_DEP;
        match &item.kind {
            ItemKind::Func(f) => {
                if !f.imp.null_on_null() {
                    not_null = 0;
                }
                not_null = f.imp.not_null_tables(self, &f.args).unwrap_or(not_null);
                properties |= match f.imp.functype() {
                    Functype::Grouping => PROP_GROUPING_FUNC | PROP_HAS_GROUPING_SET_DEP,
                    Functype::RollupGroupItem => PROP_HAS_GROUPING_SET_DEP,
                    Functype::FuncSp => PROP_STORED_PROGRAM,
                    Functype::Udf => PROP_LOADABLE_FUNCTION,
                    _ => 0,
                };
                used = f
                    .imp
                    .used_tables(self, &item.base, &f.args, used | f.imp.initial_pseudo_tables());
            }
            ItemKind::Cond(c) => not_null = self.cond_not_null_tables(c),
            ItemKind::Row(_) => {}
            ItemKind::Ref(r) if r.target.is_some() => (used, not_null) = self.ref_tables(r, kept != 0),
            ItemKind::DefaultValue(_) | ItemKind::InsertValue(_) => return,
            ItemKind::NameConst { .. } => used = 0,
            ItemKind::Cache(_) => {}
            // Another value for each row of the table value constructor.
            ItemKind::ValuesColumn(_) => used |= RAND_TABLE_BIT,
            // `Item_sum::update_used_tables`
            ItemKind::Sum(s) if s.forced_const => return,
            ItemKind::Sum(s) => {
                used |= s.aggr_tables;
                if used & !INNER_TABLE_BIT == 0 {
                    // Never a constant: it has no value before the group is complete.
                    used |= RAND_TABLE_BIT;
                }
                not_null = used;
                properties |= item.base.accum_properties & (PROP_AGGREGATION | PROP_WINDOW_FUNCTION);
            }
            ItemKind::Subselect(s) if matches!(s.kind, SubselectKind::In { .. } | SubselectKind::AllAny { .. }) => {
                used |= s.query_tables;
                // A row without them gives unknown, which is as good as false.
                if s.value_transform != BoolTest::IsTrue {
                    not_null = 0;
                }
                properties |= PROP_SUBQUERY | item.base.accum_properties;
            }
            // A column's belong to its table, a subquery's to the query: the crate above sets them.
            _ => return,
        }
        let base = &mut self[id].base;
        base.used_tables = used;
        base.not_null_tables = not_null;
        base.accum_properties = properties | kept;
    }

    /// `used_tables` and `not_null_tables` of `Item_ref` and its subclasses.
    fn ref_tables(&self, r: &ItemRef, has_grouping_set_dep: bool) -> (TableMap, TableMap) {
        let target = &self[self.ref_item(r)].base;
        if r.ident.depended_from.is_some() {
            return (OUTER_REF_TABLE_BIT, OUTER_REF_TABLE_BIT);
        }
        let (used, not_null) = (target.used_tables, target.not_null_tables);
        match r.kind {
            RefKind::Direct | RefKind::Aggregate if used == 0 && has_grouping_set_dep => (RAND_TABLE_BIT, not_null),
            RefKind::Direct | RefKind::Aggregate => (used, not_null),
            RefKind::View {
                first_inner_table: Some(_),
                inner_map,
            } if used & !INNER_TABLE_BIT == 0 => (inner_map, not_null),
            RefKind::View { .. } => (used, not_null),
            RefKind::Outer => (if used == 0 { 0 } else { OUTER_REF_TABLE_BIT }, 0),
            RefKind::NullHelper(_) => (used | RAND_TABLE_BIT, not_null),
        }
    }

    /// `Item_cond::update_used_tables`: a row where a table is all NULL is false for AND when it is for one operand, for OR when for each.
    fn cond_not_null_tables(&self, c: &ItemCond) -> TableMap {
        let mut tables = if c.is_and && c.ignore_unknown() { 0 } else { !0 };
        for &arg in &c.list {
            let of = self[arg].base.not_null_tables;
            if c.is_and && c.ignore_unknown() {
                tables |= of;
            } else {
                tables &= of;
            }
        }
        tables
    }

    /// `is_function_of_type`
    pub fn is_function_of_type(&self, id: ItemId, functype: Functype) -> bool {
        matches!(&self[id].kind, ItemKind::Func(f) if f.imp.functype() == functype)
    }

    /// `contains_function_of_type`
    pub fn contains_function_of_type(&self, id: ItemId, functype: Functype) -> bool {
        self.walk(id, Walk::Prefix, &mut |items, item| {
            items.is_function_of_type(item, functype)
        })
    }

    /// `cols()`
    pub fn cols(&self, id: ItemId) -> u32 {
        match &self[id].kind {
            ItemKind::Row(items) => items.len() as u32,
            ItemKind::Ref(r) if r.target.is_some() => self.cols(self.ref_item(r)),
            // The crate above fills it in when it resolves the query.
            ItemKind::Subselect(s) if s.kind == SubselectKind::SingleRow => s.columns.max(1),
            _ => 1,
        }
    }

    /// `element_index`: a column of a row.
    pub fn element_index(&self, id: ItemId, i: usize) -> ItemId {
        match &self[id].kind {
            ItemKind::Row(items) => items[i],
            ItemKind::Subselect(s) if s.kind == SubselectKind::SingleRow && s.columns > 1 => s.columns_of_row[i],
            ItemKind::Ref(r) if self[id].result_type() == handler::ItemResult::Row => {
                self.element_index(self.ref_item(r), i)
            }
            _ => id,
        }
    }
}
