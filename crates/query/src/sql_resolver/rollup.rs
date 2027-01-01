// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_resolver.cc (resolve_rollup and what it calls).

//! GROUP BY ... WITH ROLLUP: expressions of the group are wrapped, so that they are NULL in the rows of the levels above, and each aggregate
//! gets a state for every level.

use crate::sql_lex::*;
use crate::*;
use errors::ER_FIELD_IN_GROUPING_NOT_GROUP_BY;
use item::item_rollup::{ItemRollupGroupItem, RollupSum};
use item::*;
use session::Reported;

impl Lex {
    /// `find_in_group_list`: the place of the expression in GROUP BY; of several that are equal the one with the name of the item.
    pub(crate) fn find_in_group_list(&self, items: &Items, block: QueryBlockId, item: ItemId) -> Option<usize> {
        let mut real = items.real_item(item);
        if let ItemKind::Cache(cache) = &items[real].kind {
            real = cache.example;
        }
        let name = |i: ItemId| items[i].base.item_name.name.as_deref().map(<[u8]>::to_ascii_lowercase);
        let mut best = None;
        for (i, group) in self[block].group_list.iter().enumerate() {
            let of_group = items.slot(group.item);
            if items.eq(real, items.real_item(of_group)) {
                if name(item).is_some() && name(item) == name(of_group) {
                    return Some(i);
                }
                best = best.or(Some(i));
            }
        }
        best
    }
}

impl Resolver<'_> {
    fn is_own_sum(&self, block: QueryBlockId, item: ItemId) -> bool {
        let of_block = |s: &ItemSum| s.window.is_none() && s.aggr_query_block == Some(block) && !s.is_rollup();
        matches!(&self.items[item].kind, ItemKind::Sum(s) if of_block(s)) && !self.items[item].base.const_item()
    }

    /// `create_rollup_switcher`
    fn add_rollup_levels(&mut self, block: QueryBlockId, item: ItemId) -> Result<(), Reported> {
        let ItemKind::Sum(sum) = &self.items[item].kind else {
            unreachable!("the caller looked");
        };
        let (imp, mut args) = (sum.imp.boxed_clone(), sum.args.clone());
        let mut levels = Vec::new();
        for _ in 0..self.lex[block].group_list.len() {
            levels.push(imp.make_unique(&mut self.items_context(), &mut args)?);
        }
        levels.push(imp);
        if let ItemKind::Sum(sum) = &mut self.items[item].kind {
            sum.imp = Box::new(RollupSum::new(levels));
        }
        self.lex[block].rollup_items.push(item);
        Ok(())
    }

    /// `resolve_rollup`
    pub(super) fn resolve_rollup(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        for i in 0..self.lex[block].fields.len() {
            let item = self.lex[block].fields[i];
            if self.is_own_sum(block, item) {
                self.add_rollup_levels(block, item)?;
            } else {
                self.lex[block].fields[i] = self.resolve_rollup_item(block, item)?;
            }
        }
        Ok(())
    }

    /// Aggregates that were added to the select list since.
    pub(super) fn resolve_rollup_sums(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        for item in self.lex[block].fields.clone() {
            if self.is_own_sum(block, item) {
                self.add_rollup_levels(block, item)?;
            }
        }
        Ok(())
    }

    /// `resolve_rollup_wfs`
    pub(super) fn resolve_rollup_wfs(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        for i in 0..self.lex[block].fields.len() {
            let item = self.lex[block].fields[i];
            let new = self.resolve_rollup_item(block, item)?;
            self.lex[block].fields[i] = new;
            if self.items[new].base.nullable {
                continue;
            }
            let mut depending = Vec::new();
            self.items.walk(new, Walk::Postfix, &mut |items, id| {
                let real = items.real_item(id);
                if matches!(&items[real].kind, ItemKind::Sum(s) if s.window.is_some() && s.functype != Sumfunctype::Count)
                    && items[id].base.has(PROP_HAS_GROUPING_SET_DEP)
                {
                    depending.push(id);
                }
                false
            });
            for id in &depending {
                self.items[*id].base.nullable = true;
            }
            self.items[new].base.nullable |= !depending.is_empty();
        }
        Ok(())
    }

    /// `is_rollup_group_wrapper`
    fn is_rollup_wrapper(&self, item: ItemId) -> bool {
        self.items.is_function_of_type(item, Functype::RollupGroupItem)
    }

    /// `wrap_grouped_expressions_for_rollup`: `Some`: the item is settled, and this stands for it.
    fn wrap_grouped_expression(&mut self, block: QueryBlockId, item: ItemId) -> Result<Option<ItemId>, Reported> {
        if self.is_rollup_wrapper(self.items.real_item(item)) {
            return Ok(Some(item));
        }
        let Some(level) = self.lex.find_in_group_list(self.items, block, item) else {
            return Ok(None);
        };
        let (name, hidden) = {
            let base = &self.items[item].base;
            (base.item_name.clone(), base.hidden)
        };
        let mut new = self
            .items
            .add(Item::func(Box::new(ItemRollupGroupItem::new(level)), [item]));
        (self.items[new].base.item_name, self.items[new].base.hidden) = (name, hidden);
        self.fix_fields(&mut new)?;
        self.lex[block].rollup_items.push(new);
        self.lex[block].group_list[level].rollup_item.get_or_insert(new);
        Ok(Some(new))
    }

    /// `WalkAndReplace`: wraps what stands in the item; tells whether there was something.
    fn wrap_parts(&mut self, block: QueryBlockId, item: ItemId) -> Result<bool, Reported> {
        let of_children = match &self.items[item].kind {
            ItemKind::Sum(s) => s.window.is_some(),
            ItemKind::Func(_) | ItemKind::Row(_) | ItemKind::Cond(_) => true,
            ItemKind::Subselect(s) => !matches!(s.kind, SubselectKind::SingleRow | SubselectKind::Exists { .. }),
            _ => false,
        };
        if !of_children {
            return Ok(false);
        }
        let mut changed = false;
        for (i, child) in self.items.children(item).to_vec().into_iter().enumerate() {
            match self.wrap_grouped_expression(block, child)? {
                Some(new) if new != child => {
                    self.items.set_child(item, i, new);
                    changed = true;
                }
                Some(_) => {}
                None => changed |= self.wrap_parts(block, child)?,
            }
        }
        // IN compares with the left operand in items of its own.
        if let ItemKind::Subselect(s) = &self.items[item].kind {
            for comparison in s.comparisons.clone() {
                let left = self.items.children(comparison)[0];
                match self.wrap_grouped_expression(block, left)? {
                    Some(new) => self.items.set_child(comparison, 0, new),
                    None => changed |= self.wrap_parts(block, left)?,
                }
            }
        }
        Ok(changed)
    }

    /// `resolve_rollup_item`
    pub(super) fn resolve_rollup_item(&mut self, block: QueryBlockId, item: ItemId) -> Result<ItemId, Reported> {
        if let Some(new) = self.wrap_grouped_expression(block, item)? {
            if new != item {
                self.items[item].base.nullable = true;
            }
            return Ok(new);
        }
        if !self.wrap_parts(block, item)? {
            return Ok(item);
        }
        self.items.update_used_tables(item);
        let mut depending = Vec::new();
        self.items.walk(item, Walk::Prefix, &mut |items, id| {
            let is_count = matches!(&items[id].kind, ItemKind::Sum(s) if s.functype == Sumfunctype::Count);
            if items[id].base.has(PROP_HAS_GROUPING_SET_DEP) && !is_count {
                depending.push(id);
            }
            false
        });
        for id in depending {
            self.items[id].base.nullable = true;
        }
        Ok(item)
    }

    /// `check_args_found_in_group_by` of each GROUPING() in the select list.
    pub(super) fn check_grouping_args(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        let mut wrong = None;
        for &field in &self.lex[block].fields {
            self.items.walk(field, Walk::Prefix, &mut |items, id| {
                if let ItemKind::Func(f) = &items[id].kind
                    && f.imp.functype() == Functype::Grouping
                {
                    let is_grouped = |a: ItemId| {
                        let arg = items.unwrap_rollup_group(a);
                        self.lex.find_in_group_list(items, block, arg).is_some()
                    };
                    wrong = f.args.iter().position(|&a| !is_grouped(a));
                }
                wrong.is_some()
            });
            if let Some(at) = wrong {
                let args = [(at as i64 + 1).into()];
                return Err(self.thd.my_error(ER_FIELD_IN_GROUPING_NOT_GROUP_BY, &args));
            }
        }
        Ok(())
    }
}
