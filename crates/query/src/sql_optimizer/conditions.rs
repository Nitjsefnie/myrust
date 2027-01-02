// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_optimizer.cc (optimize_cond and what it calls, substitute_for_best_equal_field, make_cond_for_table),
// sql/item_cmpfunc.cc (Item_multi_eq), sql/item.cc (equal_fields_propagator, replace_equal_field, resolve_const_item).

//! Conditions before and after the order of the tables is known: columns that are equal are gathered in multiple equalities, constants
//! take the place of columns, and what is always true or false goes away.
//! Not here: JSON.

use super::{CondEqual, Optimizer};
use crate::Order;
use handler::{FieldType, ItemResult, ZEROFILL_FLAG};
use item::item_cmpfunc::{
    ItemFuncBetween, ItemFuncComparison, ItemFuncIn, ItemFuncLike, ItemFuncTrigCond, ItemMultiEq, TrigType,
};
use item::*;
use session::{Reported, STACK_MIN_SIZE};

/// `Item::cond_result`
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CondResult {
    #[default]
    Undef,
    Ok,
    True,
    False,
}

/// A comparison with a constant whose value replaces the column elsewhere (`COND_CMP`).
type Propagated = Vec<(ItemId, ItemId)>;

/// What is asked of the items of a query block, by the optimizer and by the range optimizer.
pub(crate) trait Conditions {
    fn items(&self) -> &Items;
    fn block(&self) -> QueryBlockId;

    fn kind(&self, id: ItemId) -> &ItemKind {
        &self.items()[id].kind
    }

    fn functype(&self, id: ItemId) -> Option<Functype> {
        match self.kind(id) {
            ItemKind::Func(f) => Some(f.imp.functype()),
            _ => None,
        }
    }

    fn args(&self, id: ItemId) -> Vec<ItemId> {
        self.items().children(id).into_iter().collect()
    }

    /// The columns and the constant of a multiple equality.
    fn multi_eq(&self, id: ItemId) -> (&[ItemId], Option<ItemId>) {
        match self.kind(id) {
            ItemKind::Func(f) => {
                let imp = f.imp.as_any().downcast_ref::<ItemMultiEq>();
                (&f.args, imp.and_then(|m| m.const_arg))
            }
            _ => (&[], None),
        }
    }

    fn compare_collation(&self, comparison: ItemId) -> Option<&'static strings::CharsetInfo> {
        let ItemKind::Func(f) = self.kind(comparison) else {
            return None;
        };
        let f = f.imp.as_any();
        match f.downcast_ref::<ItemFuncBetween>() {
            Some(between) => between.compare_collation(),
            None => f.downcast_ref::<ItemFuncComparison>()?.compare_collation(),
        }
    }

    /// `cost().IsExpensive()`: a stored function or a subquery is in it.
    fn is_expensive(&self, id: ItemId) -> bool {
        self.items()[id].base.has(PROP_STORED_PROGRAM | PROP_LOADABLE_FUNCTION)
    }

    fn imp<T: 'static>(&self, id: ItemId) -> Option<&T> {
        match self.kind(id) {
            ItemKind::Func(f) => f.imp.as_any().downcast_ref(),
            _ => None,
        }
    }

    /// The outer join a trigger condition belongs to, and what turns it on.
    fn trigger(&self, cond: ItemId) -> Option<(usize, TrigType)> {
        match self.kind(cond) {
            ItemKind::Func(f) => {
                let trig = f.imp.as_any().downcast_ref::<ItemFuncTrigCond>()?;
                Some((trig.idx, trig.trig_type))
            }
            _ => None,
        }
    }

    fn field_pos(&self, id: ItemId) -> (TableId, u16) {
        match self.kind(id) {
            ItemKind::Field(f) => (f.table.expect("it is resolved"), f.field_index),
            _ => unreachable!("the caller has a column"),
        }
    }

    /// `comparable_in_index`
    fn comparable_in_index(&self, column: ItemId, value: ItemId) -> bool {
        let field = self.items().field_of(column).unwrap();
        let v = &self.items()[value];
        let string = |r| r == ItemResult::String;
        let is_time = field.field_type() == FieldType::Time && v.base.data_type.is_temporal_with_date();
        let is_json = v.base.data_type == FieldType::Json && !v.basic_const_item();
        !(field.field_type().is_string() && v.base.data_type.is_temporal())
            && !is_time
            && !is_json
            && !(string(field.result_type()) && !string(v.result_type()) && field.cmp_type() != v.result_type())
    }

    /// `comparable_in_index` of the range optimizer: the collation of the comparison has to be that of the key, too.
    fn may_compare_in_index(&self, cond: ItemId, column: ItemId, op: Functype, value: ItemId) -> bool {
        let field = self.items().field_of(column).expect("it is a column");
        let is_text =
            field.result_type() == ItemResult::String && self.items()[value].result_type() == ItemResult::String;
        let collation = match self.functype(cond) {
            Some(Functype::Like) => self.imp(cond).and_then(ItemFuncLike::compare_collation),
            Some(Functype::In) => self.imp(cond).and_then(ItemFuncIn::compare_collation),
            _ => self.compare_collation(cond),
        };
        let of_field = field.sort_charset();
        if is_text
            && field.match_collation_to_optimize_range()
            && collation.is_some_and(|c| {
                !std::ptr::eq(c, of_field) && !(matches!(op, Functype::Eq | Functype::Equal) && c.is_binsort())
            })
        {
            return false;
        }
        self.comparable_in_index(column, value)
    }

    /// `is_simple_predicate`: the column, the constants that it is compared with, and whether the constant comes first
    fn is_simple_predicate(&self, cond: ItemId) -> Option<(ItemId, Vec<ItemId>, bool)> {
        let is_field = |id: ItemId| matches!(self.kind(id), ItemKind::Field(_));
        let is_const = |id: ItemId| self.items()[id].base.const_for_execution();
        if self.functype(cond) == Some(Functype::MultiEq) {
            let (fields, constant) = self.multi_eq(cond);
            return match (fields, constant) {
                (&[field], Some(value)) => Some((field, vec![value], false)),
                _ => None,
            };
        }
        match self.args(cond)[..] {
            [field, ref values @ ..] if is_field(field) && values.iter().all(|&v| is_const(v)) => {
                Some((field, values.to_vec(), false))
            }
            [value, field] if is_const(value) && is_field(field) => Some((field, vec![value], true)),
            _ => None,
        }
    }

    fn own_sums(&self, fields: &[ItemId]) -> Vec<ItemId> {
        let is_own = |&id: &ItemId| {
            matches!(&self.items()[id].kind,
                ItemKind::Sum(s) if s.window.is_none() && s.aggr_query_block.is_none_or(|b| b == self.block()))
                && !self.items()[id].base.const_item()
        };
        fields.iter().copied().filter(is_own).collect()
    }

    fn order_item(&self, order: &Order) -> ItemId {
        self.items().slot(order.item)
    }
}

impl Conditions for Optimizer<'_, '_> {
    fn items(&self) -> &Items {
        self.r.items
    }
    fn block(&self) -> QueryBlockId {
        self.block
    }
}

impl Optimizer<'_, '_> {
    /// The operands of an AND (`Some(true)`) or OR.
    fn cond_list(&self, id: ItemId) -> Option<(bool, Vec<ItemId>)> {
        match self.kind(id) {
            ItemKind::Cond(c) => Some((c.is_and, c.list.clone())),
            _ => None,
        }
    }

    fn set_cond_list(&mut self, id: ItemId, list: Vec<ItemId>) {
        if let ItemKind::Cond(c) = &mut self.r.items[id].kind {
            c.list = list;
        }
    }

    /// `Item_func_true`, `Item_func_false`
    pub(crate) fn bool_item(&mut self, value: bool) -> ItemId {
        self.r.items.add(Item::bool(value))
    }

    /// A new item that needs no resolving but its gathering (`quick_fix_field`, `update_used_tables`).
    pub(crate) fn quick_fix(&mut self, id: ItemId) {
        let nullable = self.args(id).iter().any(|&a| self.r.items[a].base.nullable);
        let base = &mut self.r.items[id].base;
        base.fixed = true;
        base.nullable |= nullable;
        self.r.items.gather_used_tables(id);
    }

    pub(crate) fn quick_cond(&mut self, is_and: bool, list: Vec<ItemId>) -> ItemId {
        let id = self.r.items.new_cond(is_and, list);
        self.r.items.apply_is_true(id);
        self.quick_fix(id);
        id
    }

    /// Resolves an item again after an argument was replaced: `set_cmp_func`, `update_used_tables`.
    pub(crate) fn refix(&mut self, id: ItemId) -> Result<(), Reported> {
        self.r.items[id].base.fixed = false;
        let mut same = id;
        self.r.fix_fields(&mut same)
    }

    fn new_multi_eq(&mut self, fields: Vec<ItemId>, constant: Option<ItemId>, always_false: bool) -> ItemId {
        let imp = ItemMultiEq::with(constant, always_false);
        self.r.items.add(Item::func(Box::new(imp), fields))
    }

    fn is_always_false(&self, multi_eq: ItemId) -> bool {
        matches!(self.kind(multi_eq), ItemKind::Func(f)
            if f.imp.as_any().downcast_ref::<ItemMultiEq>().is_some_and(|m| m.always_false))
    }

    fn change_multi_eq(&mut self, id: ItemId, fields: Vec<ItemId>, constant: Option<ItemId>, always_false: bool) {
        let imp = ItemMultiEq::with(constant, always_false);
        let name = self.r.items[id].base.item_name.clone();
        self.r.items[id] = Item::func(Box::new(imp), fields);
        self.r.items[id].base.item_name = name;
    }

    /// `Item_multi_eq::add` with a constant, `compare_const`: another one that differs makes it false.
    fn multi_eq_add_const(&mut self, id: ItemId, constant: ItemId) -> Result<(), Reported> {
        if self.is_always_false(id) {
            return Ok(());
        }
        let (fields, own) = self.multi_eq(id);
        let fields = fields.to_vec();
        let Some(own) = own else {
            self.change_multi_eq(id, fields, Some(constant), false);
            return Ok(());
        };
        let mut eq = self.r.items.new_eq(constant, own);
        self.r.fix_fields(&mut eq)?;
        let equal = self.r.eval_item(eq, |cx| cx.val_bool(eq))??.unwrap_or(false);
        self.r.thd.check_error()?;
        if !equal {
            self.change_multi_eq(id, fields, Some(own), true);
        }
        Ok(())
    }

    fn multi_eq_add_field(&mut self, id: ItemId, field: ItemId) {
        if let ItemKind::Func(f) = &mut self.r.items[id].kind {
            f.args.push(field);
        }
    }

    /// `Item_multi_eq::merge`
    fn multi_eq_merge(&mut self, id: ItemId, other: ItemId) -> Result<(), Reported> {
        let (fields, constant) = self.multi_eq(other);
        let (fields, always_false) = (fields.to_vec(), self.is_always_false(other));
        for field in fields {
            self.multi_eq_add_field(id, field);
        }
        if let Some(constant) = constant {
            self.multi_eq_add_const(id, constant)?;
        }
        if always_false {
            let (fields, constant) = self.multi_eq(id);
            let fields = fields.to_vec();
            self.change_multi_eq(id, fields, constant, true);
        }
        Ok(())
    }

    /// `resolve_type`, `update_used_tables` of a multiple equality that is complete.
    fn finish_multi_eq(&mut self, id: ItemId) -> Result<(), Reported> {
        self.refix(id)?;
        let members = self.multi_eq(id).0.len() as u32;
        let block = &mut self.r.lex[self.block];
        block.max_equal_elems = block.max_equal_elems.max(members);
        Ok(())
    }

    /// `Item_multi_eq::update_const`: a column of a table that is constant by now is the constant.
    pub(crate) fn multi_eq_update_const(&mut self, id: ItemId) -> Result<(), Reported> {
        let fields = self.multi_eq(id).0.to_vec();
        let is_const = |o: &Self, f: ItemId| o.r.items[f].base.const_item();
        let (constants, rest): (Vec<_>, Vec<_>) = fields.into_iter().partition(|&f| {
            // A column of a table on the inner side of an outer join may be NULL: then it stays.
            is_const(self, f)
        });
        if constants.is_empty() {
            return Ok(());
        }
        let (always_false, own) = (self.is_always_false(id), self.multi_eq(id).1);
        self.change_multi_eq(id, rest, own, always_false);
        for constant in constants {
            self.multi_eq_add_const(id, constant)?;
        }
        self.finish_multi_eq(id)
    }

    fn field_of(&self, id: ItemId) -> Option<(TableId, u16)> {
        match self.kind(id) {
            ItemKind::Field(f) => Some((f.table?, f.field_index)),
            _ => None,
        }
    }

    /// `find_item_equal`: the multiple equality that has the column, and whether it belongs to a condition further out.
    pub(crate) fn find_item_equal(&self, mut level: Option<usize>, field: ItemId) -> Option<(ItemId, bool)> {
        let field = self.field_of(field)?;
        let mut upper = false;
        while let Some(at) = level {
            let equals = &self.j.cond_equals[at];
            let has = |m: &&ItemId| self.multi_eq(**m).0.iter().any(|&f| self.field_of(f) == Some(field));
            if let Some(&found) = equals.current_level.iter().find(has) {
                return Some((found, upper));
            }
            upper = true;
            level = equals.upper;
        }
        None
    }

    /// The one to add to: that of this level, or a copy of one further out.
    fn own_item_equal(&mut self, level: usize, field: ItemId) -> Option<ItemId> {
        let (found, upper) = self.find_item_equal(Some(level), field)?;
        if !upper {
            return Some(found);
        }
        let (fields, constant) = self.multi_eq(found);
        let (fields, always_false) = (fields.to_vec(), self.is_always_false(found));
        let copy = self.new_multi_eq(fields, constant, always_false);
        self.j.cond_equals[level].current_level.push(copy);
        Some(copy)
    }

    /// The column behind an operand, unless it is one of an outer query (`depended_from`).
    fn own_column(&self, id: ItemId) -> Option<ItemId> {
        let id = match self.kind(id) {
            ItemKind::Ref(r) if matches!(r.kind, RefKind::View { .. }) && r.ident.depended_from.is_none() => {
                self.r.items.real_item(id)
            }
            _ => id,
        };
        matches!(self.kind(id), ItemKind::Field(f) if f.ident.depended_from.is_none()).then_some(id)
    }

    /// `evaluate_during_optimization`
    pub(crate) fn evaluate_during_optimization(&self, id: ItemId) -> bool {
        self.r.evaluate_during_optimization(id, self.block)
    }

    /// `check_simple_equality`: takes `left = right` into the multiple equalities, if it is one of two columns or of a column and a constant.
    fn check_simple_equality(
        &mut self,
        left: ItemId,
        right: ItemId,
        item: Option<ItemId>,
        level: usize,
    ) -> Result<bool, Reported> {
        let (l, r) = (self.own_column(left), self.own_column(right));
        if let (Some(l), Some(r)) = (l, r) {
            let (a, b) = (self.r.items.field_of(l).unwrap(), self.r.items.field_of(r).unwrap());
            if !a.eq_def(b) {
                return Ok(false);
            }
            if self.field_of(l) == self.field_of(r) {
                let nullable = self.r.items[l].base.nullable;
                return Ok(!nullable || self.find_item_equal(Some(level), l).is_some());
            }
            let found = |o: &Self, f| o.find_item_equal(Some(level), f).map(|(m, _)| m);
            if found(self, l).is_some() && found(self, l) == found(self, r) {
                return Ok(true);
            }
            match (self.own_item_equal(level, l), self.own_item_equal(level, r)) {
                (Some(a), Some(b)) => {
                    self.multi_eq_merge(a, b)?;
                    self.j.cond_equals[level].current_level.retain(|&m| m != b);
                }
                (Some(a), None) => self.multi_eq_add_field(a, r),
                (None, Some(b)) => self.multi_eq_add_field(b, l),
                (None, None) => {
                    let new = self.new_multi_eq(vec![l, r], None, false);
                    self.j.cond_equals[level].current_level.push(new);
                }
            }
            return Ok(true);
        }
        let items = &self.r.items;
        let (field, constant) = match (l, r) {
            (Some(l), _) if items[right].base.const_for_execution() => (l, right),
            (_, Some(r)) if items[left].base.const_for_execution() => (r, left),
            _ => return Ok(false),
        };
        if !self.evaluate_during_optimization(constant) {
            return Ok(false);
        }
        let (f, c) = (&items[field], &items[constant]);
        let result = f.result_type();
        if result != c.result_type()
            || result == ItemResult::Int
                && !matches!(&c.kind, ItemKind::Literal(l) if matches!(l.value, CachedValue::Int(_)))
                && f.base.unsigned_flag != c.base.unsigned_flag
            || result == ItemResult::Decimal && c.base.decimals > f.base.decimals
        {
            return Ok(false);
        }
        if result == ItemResult::String {
            let (cs, field_type, const_type) = (
                items.field_of(field).unwrap().charset,
                f.base.data_type,
                c.base.data_type,
            );
            let eq = match item {
                Some(item) => item,
                None => {
                    let mut eq = self.r.items.new_eq(left, right);
                    self.r.fix_fields(&mut eq)?;
                    eq
                }
            };
            if self.compare_collation(eq) != Some(cs) && !(field_type.is_temporal() && const_type.is_temporal())
                || !cs.propagate()
                || (field_type == FieldType::Json) != (const_type == FieldType::Json)
                || const_type.is_temporal()
                    && (!field_type.is_temporal()
                        || const_type.is_temporal_with_date() && !field_type.is_temporal_with_date())
            {
                return Ok(false);
            }
        }
        match self.own_item_equal(level, field) {
            Some(multi_eq) => {
                if let Some(own) = self.multi_eq(multi_eq).1 {
                    let mut collation = self.r.items[constant].base.collation;
                    let other = self.r.items[own].base.collation;
                    if !collation.aggregate(&other, MY_COLL_FOR_COMPARISON) || collation.derivation == Derivation::None
                    {
                        return Ok(false);
                    }
                }
                self.multi_eq_add_const(multi_eq, constant)?;
            }
            None => {
                let new = self.new_multi_eq(vec![field], Some(constant), false);
                self.j.cond_equals[level].current_level.push(new);
            }
        }
        Ok(true)
    }

    /// `check_equality`: whether a condition went into the multiple equalities of `level`.
    fn check_equality(&mut self, item: ItemId, level: usize) -> Result<bool, Reported> {
        if self.functype(item) != Some(Functype::Eq) {
            return Ok(false);
        }
        let args = self.args(item);
        // It has to be found again when the rows of the subquery are put into a table.
        if self.r.items[item].base.created_by_in2exists && !self.r.items[args[0]].base.const_item() {
            return Ok(false);
        }
        self.check_simple_equality(args[0], args[1], Some(item), level)
    }

    fn new_level(&mut self, upper: Option<usize>) -> usize {
        self.j.cond_equals.push(CondEqual {
            current_level: Vec::new(),
            upper,
        });
        self.j.cond_equals.len() - 1
    }

    /// `build_equal_items_for_cond`
    fn build_equal_items_for_cond(&mut self, cond: ItemId, mut inherited: Option<usize>) -> Result<ItemId, Reported> {
        self.r.thd.check_stack_overrun(STACK_MIN_SIZE)?;
        if let Some((is_and, mut list)) = self.cond_list(cond) {
            let level = self.new_level(inherited);
            if is_and {
                let mut rest = Vec::with_capacity(list.len());
                for item in list {
                    if !self.check_equality(item, level)? {
                        rest.push(item);
                    }
                }
                list = rest;
                let equals = self.j.cond_equals[level].current_level.clone();
                if list.is_empty() && equals.is_empty() {
                    return Ok(self.bool_item(true));
                }
                for &multi_eq in &equals {
                    self.finish_multi_eq(multi_eq)?;
                }
                self.j.and_equals.insert(cond, level);
                inherited = Some(level);
            }
            for item in &mut list {
                *item = self.build_equal_items_for_cond(*item, inherited)?;
            }
            if is_and {
                list.extend(&self.j.cond_equals[level].current_level);
            }
            self.set_cond_list(cond, list);
            return Ok(cond);
        }
        if !matches!(self.kind(cond), ItemKind::Func(_)) {
            return Ok(cond);
        }
        let level = self.new_level(inherited);
        if self.check_equality(cond, level)? {
            let Some(multi_eq) = self.j.cond_equals[level].current_level.pop() else {
                return Ok(self.bool_item(true));
            };
            self.finish_multi_eq(multi_eq)?;
            return Ok(multi_eq);
        }
        if let ItemKind::Func(f) = self.kind(cond)
            && f.imp.functype() == Functype::In
            && f.imp.as_any().is::<ItemFuncIn>()
        {
            // `set_no_constant_propagation`: a row of columns is looked up as it is.
            let first = f.args[0];
            if matches!(self.kind(first), ItemKind::Row(_)) {
                self.r.items.disable_constant_propagation(first);
            }
        }
        let cond = self.propagate_equal_fields(cond, inherited, true)?;
        self.r.items.update_used_tables(cond);
        Ok(cond)
    }

    /// `compile(subst_argument_checker, equal_fields_propagator)`: a column that is equal to a constant gives way to it. A string is only
    /// replaced where it is compared as a whole (`text`).
    fn propagate_equal_fields(&mut self, id: ItemId, level: Option<usize>, text: bool) -> Result<ItemId, Reported> {
        let text = match self.kind(id) {
            ItemKind::Field(f) => {
                if f.no_constant_propagation || !text && self.r.items[id].result_type() == ItemResult::String {
                    return Ok(id);
                }
                return self.equal_field(id, level);
            }
            ItemKind::Ref(r) if matches!(r.kind, RefKind::Aggregate) || r.ident.depended_from.is_some() => {
                return Ok(id);
            }
            ItemKind::Func(f) => f.imp.as_any().is::<ItemFuncComparison>() || f.imp.functype() == Functype::Between,
            ItemKind::Cond(_) => true,
            ItemKind::Subselect(_) | ItemKind::Sum(_) => return Ok(id),
            _ => false,
        };
        let mut changed = false;
        for (i, child) in self.args(id).into_iter().enumerate() {
            let new = self.propagate_equal_fields(child, level, text)?;
            if new != child {
                if matches!(self.kind(id), ItemKind::Ref(_)) {
                    return Ok(new);
                }
                self.r.items.set_child(id, i, new);
                changed = true;
            }
        }
        if changed && matches!(self.kind(id), ItemKind::Func(_)) {
            self.r.items.gather_used_tables(id);
        }
        Ok(id)
    }

    /// `Item_field::equal_fields_propagator`
    fn equal_field(&mut self, id: ItemId, level: Option<usize>) -> Result<ItemId, Reported> {
        let Some((multi_eq, _)) = self.find_item_equal(level, id) else {
            return Ok(id);
        };
        if let ItemKind::Field(f) = &mut self.r.items[id].kind {
            f.item_equal = Some(multi_eq);
        }
        let Some(constant) = self.multi_eq(multi_eq).1 else {
            return Ok(id);
        };
        let (own, other) = (&self.r.items[id], &self.r.items[constant]);
        if other.base.nullable && !own.base.nullable || !has_compatible_context(own, other) {
            return Ok(id);
        }
        let field = self.r.items.field_of(id).unwrap();
        if field.flags & ZEROFILL_FLAG != 0 && own.base.cmp_context == Some(ItemResult::String) {
            // `convert_zerofill_number_to_string` is not ported: the column stays.
            return Ok(id);
        }
        Ok(constant)
    }

    /// `build_equal_items`: of a condition, and of those of the joins in `nest`, which know what it says.
    fn build_equal_items(
        &mut self,
        cond: Option<ItemId>,
        mut inherited: Option<usize>,
        nest: &[TableId],
    ) -> Result<(Option<ItemId>, Option<usize>), Reported> {
        let mut own = None;
        let mut result = None;
        if let Some(cond) = cond {
            let cond = self.build_equal_items_for_cond(cond, inherited)?;
            self.r.items.update_used_tables(cond);
            self.r.thd.check_error()?;
            result = Some(cond);
            if let Some(&level) = self.j.and_equals.get(&cond) {
                own = Some(level);
            } else if self.functype(cond) == Some(Functype::MultiEq) {
                let level = self.new_level(inherited);
                self.j.cond_equals[level].current_level.push(cond);
                own = Some(level);
            }
        }
        if let Some(level) = own {
            self.j.cond_equals[level].upper = inherited;
            inherited = own;
        }
        for &table in nest {
            if let Some(join_cond) = self.r.lex[table].join_cond {
                let inner = self.r.lex[table].nested_join.as_ref().map(|n| n.tables.clone());
                let (join_cond, equals) =
                    self.build_equal_items(Some(join_cond), inherited, &inner.unwrap_or_default())?;
                self.r.lex[table].join_cond = join_cond;
                if let Some(level) = equals {
                    self.j.table_cond_equal.insert(table, level);
                }
            }
        }
        Ok((result, own))
    }

    /// `optimize_cond`; `nest`: the condition is WHERE, and these are the tables.
    pub(crate) fn optimize_cond(
        &mut self,
        cond: &mut Option<ItemId>,
        nest: Option<&[TableId]>,
    ) -> Result<CondResult, Reported> {
        if let Some(nest) = nest {
            let (new, equals) = self.build_equal_items(*cond, None, nest)?;
            (*cond, self.j.cond_equal) = (new, equals);
        }
        let Some(item) = *cond else {
            return Ok(CondResult::Undef);
        };
        self.propagate_cond_constants(None, item, item, &mut Vec::new())?;
        let (new, value) = self.remove_eq_conds(item)?;
        *cond = new;
        self.r.thd.check_error()?;
        Ok(value)
    }

    /// `propagate_cond_constants`: `a = b AND b = 1` is `a = 1 AND b = 1` where the multiple equalities did not take them.
    fn propagate_cond_constants(
        &mut self,
        save: Option<&mut Propagated>,
        and_father: ItemId,
        cond: ItemId,
        marked: &mut Vec<ItemId>,
    ) -> Result<(), Reported> {
        let mut unused = Vec::new();
        let save = save.unwrap_or(&mut unused);
        if let Some((is_and, list)) = self.cond_list(cond) {
            let mut inner = Vec::new();
            for item in list {
                self.propagate_cond_constants(Some(&mut inner), if is_and { cond } else { item }, item, marked)?;
            }
            let mut i = 0;
            while is_and && i < inner.len() {
                let (level, func) = inner[i];
                let args = self.args(func);
                if !self.r.items[args[0]].base.const_item() {
                    self.change_cond_ref_to_const(&mut inner, level, level, args[0], args[1], marked)?;
                }
                i += 1;
            }
            return Ok(());
        }
        let is_equality = matches!(self.functype(cond), Some(Functype::Eq | Functype::Equal));
        if and_father == cond || marked.contains(&cond) || !is_equality {
            return Ok(());
        }
        let args = self.args(cond);
        let is_const = |o: &Self, i: usize| o.r.items[args[i]].base.const_item();
        let (left, right) = (is_const(self, 0), is_const(self, 1));
        if left && right || self.r.items[args[0]].result_type() != self.r.items[args[1]].result_type() {
            return Ok(());
        }
        let (constant, other) = match (left, right) {
            (_, true) => (1, 0),
            (true, _) => (0, 1),
            _ => return Ok(()),
        };
        let value = self.resolve_const_item(args[constant], args[other])?;
        self.r.items.set_child(cond, constant, value);
        self.r.items.gather_used_tables(cond);
        self.change_cond_ref_to_const(save, and_father, and_father, args[other], value, marked)
    }

    /// `resolve_const_item`: the value of a constant as a literal.
    fn resolve_const_item(&mut self, item: ItemId, other: ItemId) -> Result<ItemId, Reported> {
        if self.r.items[item].basic_const_item() || self.r.items[item].result_type() == ItemResult::Row {
            return Ok(item);
        }
        let string = |r| r == ItemResult::String;
        if string(self.r.items[item].result_type()) && string(self.r.items[other].result_type())
            || self.r.items[item].result_type() == self.r.items[other].result_type()
        {
            let value = self.r.eval_item(item, |cx| cx.val_native(item))??;
            self.r.thd.check_error()?;
            return Ok(self.r.items.add_value(item, value));
        }
        Ok(item)
    }

    /// `change_cond_ref_to_const`
    fn change_cond_ref_to_const(
        &mut self,
        save: &mut Propagated,
        and_father: ItemId,
        cond: ItemId,
        field: ItemId,
        value: ItemId,
        marked: &mut Vec<ItemId>,
    ) -> Result<(), Reported> {
        if let Some((is_and, list)) = self.cond_list(cond) {
            for item in list {
                self.change_cond_ref_to_const(save, if is_and { cond } else { item }, item, field, value, marked)?;
            }
            return Ok(());
        }
        if self.eq_cmp_result(cond) == CondResult::Ok {
            return Ok(());
        }
        let args = self.args(cond);
        let items = &self.r.items;
        let replaces = |at: usize| {
            let (own, other) = (args[at], args[1 - at]);
            let string = |i: ItemId| items[i].result_type() == ItemResult::String;
            items.eq(own, field)
                && other != value
                && items[own].base.cmp_context == items[field].base.cmp_context
                && (!string(other)
                    || !string(value)
                    || items[other].base.collation.collation == items[value].base.collation.collation)
        };
        let Some(at) = [1, 0].into_iter().find(|&at| replaces(at)) else {
            return Ok(());
        };
        let other = args[1 - at];
        let Some(clone) = self.r.items.clone_constant(value) else {
            return Ok(());
        };
        self.r.items[clone].base.collation = self.r.items[args[at]].base.collation;
        let equality = matches!(self.functype(cond), Some(Functype::Eq | Functype::Equal));
        self.r.items.set_child(cond, at, clone);
        if equality && and_father != cond && !self.r.items[other].base.const_item() {
            // The column stands on the left from now on.
            self.r.items.set_child(cond, 0, other);
            self.r.items.set_child(cond, 1, clone);
            marked.push(cond);
            save.push((and_father, cond));
        }
        self.refix(cond)
    }

    /// `eq_cmp_result`: what a comparison of a value with itself gives.
    fn eq_cmp_result(&self, id: ItemId) -> CondResult {
        match self.functype(id) {
            Some(Functype::Eq | Functype::Equal | Functype::Ge | Functype::Le) => CondResult::True,
            Some(Functype::Gt | Functype::Lt | Functype::Ne) => CondResult::False,
            _ => CondResult::Ok,
        }
    }

    fn can_evaluate_condition(&self, id: ItemId) -> bool {
        let base = &self.r.items[id].base;
        base.const_for_execution() && !self.is_expensive(id) && self.evaluate_during_optimization(id)
    }

    /// `remove_eq_conds`: without the parts that are always true or false; `None` when all of it is, as the result says.
    pub(crate) fn remove_eq_conds(&mut self, cond: ItemId) -> Result<(Option<ItemId>, CondResult), Reported> {
        if let Some((is_and, list)) = self.cond_list(cond) {
            let mut value = CondResult::Undef;
            let mut kept = Vec::with_capacity(list.len());
            for item in list {
                let (new, result) = self.remove_eq_conds(item)?;
                kept.extend(new);
                if value == CondResult::Undef {
                    value = result;
                }
                match result {
                    CondResult::Ok if is_and || value == CondResult::False => value = result,
                    CondResult::False if is_and => return Ok((None, result)),
                    CondResult::True if !is_and => return Ok((None, result)),
                    _ => {}
                }
            }
            let single = match kept[..] {
                [] => return Ok((None, value)),
                _ if value != CondResult::Ok => return Ok((None, value)),
                [one] => Some(one),
                _ => None,
            };
            self.set_cond_list(cond, kept);
            self.r.items.gather_used_tables(cond);
            return Ok((Some(single.unwrap_or(cond)), value));
        }
        if self.can_evaluate_condition(cond) {
            let value = self.r.eval_item(cond, |cx| cx.val_bool(cond))??.unwrap_or(false);
            self.r.thd.check_error()?;
            return Ok((None, if value { CondResult::True } else { CondResult::False }));
        }
        // The part of `fold_condition` about `not_null IS NOT NULL`.
        if self.functype(cond) == Some(Functype::Isnotnull) && !self.r.items[self.args(cond)[0]].base.nullable {
            return Ok((None, CondResult::True));
        }
        let result = self.eq_cmp_result(cond);
        if result != CondResult::Ok {
            let args = self.args(cond);
            let random = self.r.items[cond].base.used_tables & RAND_TABLE_BIT != 0;
            if self.r.items.eq(args[0], args[1])
                && !random
                && (!self.r.items[args[0]].base.nullable
                    || result == CondResult::False
                    || self.functype(cond) == Some(Functype::Equal))
            {
                return Ok((None, result));
            }
        }
        self.fold_condition_exec(cond)
    }

    /// `make_cond_for_table`: the part of a condition that can be tested once `tables` are read, but, where `used_table` is given, not before.
    pub(crate) fn make_cond_for_table(
        &mut self,
        cond: ItemId,
        tables: TableMap,
        used_table: TableMap,
        exclude_expensive: bool,
    ) -> Result<Option<ItemId>, Reported> {
        let used = self.r.items[cond].base.used_tables;
        let expensive = self.is_expensive(cond);
        if used_table != 0 && used & used_table == 0 && !(expensive && used_table == tables) {
            return Ok(None);
        }
        if let Some((is_and, list)) = self.cond_list(cond) {
            let mut kept = Vec::with_capacity(list.len());
            for item in list {
                let wanted = if is_and { used_table } else { 0 };
                match self.make_cond_for_table(item, tables, wanted, exclude_expensive)? {
                    Some(item) => kept.push(item),
                    None if is_and => {}
                    None => return Ok(None),
                }
            }
            return Ok(match kept[..] {
                [] => None,
                [one] if is_and => Some(one),
                _ => {
                    let mut new = self.r.items.new_cond(is_and, kept);
                    self.r.items.apply_is_true(new);
                    self.r.fix_fields(&mut new)?;
                    Some(new)
                }
            });
        }
        Ok((used & !tables == 0 && !(used_table == 0 && exclude_expensive && expensive)).then_some(cond))
    }

    /// `and_conditions`
    pub(crate) fn and_conditions(&mut self, a: Option<ItemId>, b: Option<ItemId>) -> Option<ItemId> {
        match (a, b) {
            (Some(a), Some(b)) => Some(self.quick_cond(true, vec![a, b])),
            (a, b) => a.or(b),
        }
    }

    /// `compare_fields_by_table_order`
    fn table_order(&self, field: ItemId) -> i64 {
        match self.kind(field) {
            ItemKind::Field(f) if f.ident.depended_from.is_some() => -1,
            ItemKind::Field(f) => {
                let tableno = self.r.lex[f.table.unwrap()].tableno as usize;
                self.j.map2table.get(tableno).map_or(0, |&t| self.j.tabs[t].idx as i64)
            }
            _ => 0,
        }
    }

    fn sort_multi_eq(&mut self, id: ItemId) {
        let mut fields = self.multi_eq(id).0.to_vec();
        fields.sort_by_key(|&f| self.table_order(f));
        for (i, field) in fields.into_iter().enumerate() {
            self.r.items.set_child(id, i, field);
        }
    }

    /// `substitute_for_best_equal_field`: every column becomes the one of the first table in the plan that is equal to it, and the multiple
    /// equalities become comparisons again.
    pub(crate) fn substitute_for_best_equal_field(
        &mut self,
        cond: ItemId,
        cond_equal: Option<usize>,
    ) -> Result<ItemId, Reported> {
        if let Some((is_and, mut list)) = self.cond_list(cond) {
            let mut level = cond_equal;
            let mut equals = Vec::new();
            if is_and && let Some(&own) = self.j.and_equals.get(&cond) {
                level = Some(own);
                self.j.cond_equals[own].current_level.retain(|m| list.contains(m));
                equals = self.j.cond_equals[own].current_level.clone();
                list.retain(|i| !equals.contains(i));
                equals.iter().for_each(|&m| self.sort_multi_eq(m));
            }
            for item in &mut list {
                *item = self.substitute_for_best_equal_field(*item, level)?;
            }
            self.set_cond_list(cond, list);
            let upper = level.filter(|_| is_and).and_then(|l| self.j.cond_equals[l].upper);
            let mut result = cond;
            for multi_eq in equals {
                result = self.eliminate_item_equal(Some(cond), upper, multi_eq)?;
                if result != cond {
                    return Ok(result);
                }
            }
            if self.cond_list(cond).unwrap().1.is_empty() {
                return Ok(self.bool_item(is_and));
            }
            self.r.items.gather_used_tables(cond);
            return Ok(result);
        }
        if self.functype(cond) == Some(Functype::MultiEq) {
            self.sort_multi_eq(cond);
            let mut level = cond_equal;
            if let Some(l) = level
                && self.j.cond_equals[l].current_level.first() == Some(&cond)
            {
                level = self.j.cond_equals[l].upper;
            }
            return self.eliminate_item_equal(None, level, cond);
        }
        self.replace_equal_fields(cond, None)?;
        Ok(cond)
    }

    /// `Item_field::replace_equal_field` for every column below `id`.
    fn replace_equal_fields(&mut self, id: ItemId, func: Option<ItemId>) -> Result<ItemId, Reported> {
        if let ItemKind::Field(f) = self.kind(id) {
            let (Some(multi_eq), Some(func)) = (f.item_equal, func) else {
                return Ok(id);
            };
            let (fields, constant) = self.multi_eq(multi_eq);
            let subst = constant.or(self.head_for(fields, id)).unwrap_or(id);
            if constant.is_none() && self.field_pos(subst).0 == self.field_pos(id).0 {
                return Ok(id);
            }
            let (own, other) = (&self.r.items[id], &self.r.items[subst]);
            // `allow_replacement`
            let ignores_unknown = matches!(self.kind(func), ItemKind::Func(f)
                if f.imp.as_any().downcast_ref::<ItemFuncComparison>().is_some_and(|c| c.ignore_unknown()));
            if !has_compatible_context(own, other) || !(ignores_unknown || own.base.nullable || !other.base.nullable) {
                return Ok(id);
            }
            return Ok(subst);
        }
        if matches!(self.kind(id), ItemKind::Subselect(_) | ItemKind::Sum(_))
            || matches!(self.kind(id), ItemKind::Ref(r) if r.ident.depended_from.is_some())
        {
            return Ok(id);
        }
        let func = if matches!(self.kind(id), ItemKind::Func(_)) {
            Some(id)
        } else {
            func
        };
        for (i, child) in self.args(id).into_iter().enumerate() {
            let new = self.replace_equal_fields(child, func)?;
            if new != child {
                if matches!(self.kind(id), ItemKind::Ref(_)) {
                    return Ok(new);
                }
                self.r.items.set_child(id, i, new);
            }
        }
        Ok(id)
    }

    /// `get_subst_item`: the first column of a multiple equality that can stand for `field`: of the tables of one materialized semijoin only
    /// each other's.
    fn head_for(&self, fields: &[ItemId], field: ItemId) -> Option<ItemId> {
        let own = self.nest_of_field(field);
        fields.iter().copied().find(|&f| self.nest_of_field(f) == own)
    }

    /// The semijoin into whose table the rows of a column's table are put.
    fn nest_of_field(&self, field: ItemId) -> Option<TableId> {
        let tab = self.tab_of(self.field_pos(field).0)?;
        self.j.tabs[tab].materialized_in
    }

    /// `eliminate_item_equal`: a comparison for each column of a multiple equality, with the constant or the first column; none for what
    /// the conditions further out say already.
    fn eliminate_item_equal(
        &mut self,
        cond: Option<ItemId>,
        upper: Option<usize>,
        multi_eq: ItemId,
    ) -> Result<ItemId, Reported> {
        if let Some(constant) = self.multi_eq(multi_eq).1 {
            self.r.eval_item(constant, |_| ())?;
        }
        if self.r.items[multi_eq].base.const_item()
            && self.r.eval_item(multi_eq, |cx| cx.val_int(multi_eq))??.unwrap_or(0) == 0
        {
            return Ok(self.bool_item(false));
        }
        let (fields, constant) = self.multi_eq(multi_eq);
        let fields = fields.to_vec();
        let mut list = Vec::new();
        for (i, &field) in fields.iter().enumerate() {
            let head = constant.or(self.head_for(&fields, field)).unwrap_or(field);
            if head == field {
                continue;
            }
            if let Some((above, _)) = self.find_item_equal(upper, field) {
                if constant.is_some() && self.multi_eq(above).1.is_some() {
                    continue;
                }
                let same = |&&f: &&ItemId| self.find_item_equal(upper, f).map(|(m, _)| m) == Some(above);
                let of_group = |&&f: &&ItemId| self.nest_of_field(f) == self.nest_of_field(field);
                if fields[..i].iter().filter(of_group).any(|f| same(&f)) {
                    continue;
                }
            }
            if constant.is_none()
                && let ItemKind::Field(f) = &mut self.r.items[head].kind
            {
                f.item_equal = Some(multi_eq);
            }
            let mut eq = self.r.items.new_eq(field, head);
            self.r.items.apply_is_true(eq);
            self.r.fix_fields(&mut eq)?;
            if constant.is_some() {
                eq = match self.fold_condition(eq, false)? {
                    (_, CondResult::False) => return Ok(self.bool_item(false)),
                    (Some(folded), _) => folded,
                    (None, _) => self.bool_item(true),
                };
            }
            list.push(eq);
        }
        let Some(cond) = cond else {
            return Ok(match list[..] {
                [] => self.bool_item(true),
                [one] => one,
                _ => self.quick_cond(true, list),
            });
        };
        list.extend(self.cond_list(cond).unwrap().1);
        self.set_cond_list(cond, list);
        self.quick_fix(cond);
        Ok(cond)
    }

    /// `get_best_field`
    pub(crate) fn get_best_field(&self, field: ItemId) -> ItemId {
        match self.find_item_equal(self.j.cond_equal, field) {
            Some((multi_eq, _)) => self.head_for(self.multi_eq(multi_eq).0, field).unwrap_or(field),
            None => field,
        }
    }

    /// `Item_func_trig_cond`: `cond` as it is to be tested in the outer join whose first inner table is number `idx` of the plan.
    pub(crate) fn trig_cond(&mut self, cond: ItemId, idx: usize, trig_type: TrigType) -> ItemId {
        let (first, last) = (idx, self.j.tabs[self.j.best_ref[idx]].last_inner.unwrap_or(idx));
        let inner = (first..=last).filter_map(|i| self.j.tabs[self.j.best_ref[i]].table);
        let tables = inner.clone().fold(0, |all, t| all | self.r.lex[t].map);
        let name = |t: TableId| String::from_utf8_lossy(&self.r.lex[t].alias).into_owned();
        // `get_table_range`
        let ends = inner.clone().take(1).chain(inner.skip(1).last());
        let names = ends.map(name).collect::<Vec<_>>().join("..");
        let note = match trig_type {
            TrigType::IsNotNullCompl => format!("is_not_null_compl({names})"),
            TrigType::FoundMatch => format!("found_match({names})"),
            TrigType::OuterFieldIsNotNull => "outer_field_is_not_null".to_owned(),
        };
        let imp = ItemFuncTrigCond {
            active: true.into(),
            trig_type,
            idx,
            tables,
            guard: None,
            note,
        };
        let id = self.r.items.add(Item::func(Box::new(imp), [cond]));
        self.quick_fix(id);
        id
    }

    /// `check_field_is_const`: WHERE says that the expression has one value only.
    pub(crate) fn check_field_is_const(&self, cond: ItemId, order_item: ItemId, constant: &mut Option<ItemId>) -> bool {
        let items = &self.r.items;
        if let Some((is_and, list)) = self.cond_list(cond) {
            for item in list {
                if self.check_field_is_const(item, order_item, constant) == is_and {
                    return is_and;
                }
            }
            return !is_and;
        }
        match self.functype(cond) {
            Some(Functype::Equal | Functype::Eq) => {
                let args = self.args(cond);
                // `equality_determines_uniqueness`
                let determines = |v: ItemId, c: ItemId| {
                    let (v, c) = (&items[v], &items[c]);
                    let string = v.result_type() == ItemResult::String;
                    let is_text = |t: FieldType| t.is_string();
                    c.base.const_for_execution()
                        && v.result_type() == c.result_type()
                        && (!string
                            || !(is_text(v.base.data_type) && c.base.data_type.is_temporal())
                                && (v.base.data_type.is_temporal()
                                    || self.compare_collation(cond) == Some(v.base.collation.collation)))
                };
                let candidate = if items.eq(args[0], order_item) {
                    determines(args[0], args[1]).then_some(args[1])
                } else if items.eq(args[1], order_item) {
                    determines(args[1], args[0]).then_some(args[0])
                } else {
                    None
                };
                let Some(candidate) = candidate else {
                    return false;
                };
                match *constant {
                    None => {
                        *constant = Some(candidate);
                        true
                    }
                    Some(c) if self.functype(c) == Some(Functype::Isnull) => {
                        matches!(items[candidate].kind, ItemKind::Null)
                    }
                    Some(c) => items.eq(candidate, c),
                }
            }
            Some(Functype::Isnull) => {
                let arg = self.args(cond)[0];
                if !items.eq(arg, order_item) {
                    return false;
                }
                match *constant {
                    None => {
                        *constant = Some(cond);
                        true
                    }
                    Some(c) => {
                        matches!(items[c].kind, ItemKind::Null)
                            || self.functype(c) == Some(Functype::Isnull) && items.eq(self.args(c)[0], order_item)
                    }
                }
            }
            _ => false,
        }
    }
}

/// `has_compatible_context`: both are compared in the same type.
fn has_compatible_context(own: &Item, other: &Item) -> bool {
    let context = |i: &Item| i.base.cmp_context.unwrap_or(i.result_type());
    let with_date = |i: &Item| i.base.data_type.is_temporal_with_date();
    let (a, b) = (context(own), context(other));
    a == b
        || if with_date(own) {
            with_date(other) || b == ItemResult::String
        } else {
            with_date(other) && a == ItemResult::String
        }
}
