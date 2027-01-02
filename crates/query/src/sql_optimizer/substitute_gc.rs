// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_optimizer.cc (substitute_gc), sql/item_func.cc (get_gc_for_expr, substitute_gc_expression,
// Item_func::gc_subst_transformer).

//! An expression in WHERE, GROUP BY or ORDER BY that a generated column is computed with gives way to the column, so that an index on it is found.
//! Not here: MEMBER OF, JSON_CONTAINS and JSON_OVERLAPS, which want an index on a JSON array.

use super::Conditions;
use super::Optimizer;
use handler::{Field, ItemResult};
use item::{Functype, INNER_TABLE_BIT, ItemId, ItemKind, Items, OUTER_REF_TABLE_BIT, TableId};
use session::Reported;

/// A generated column that a key has.
type IndexedGc = (TableId, u16);

/// `can_be_substituted_for_gc` of what is no array
fn can_be_substituted(items: &Items, item: ItemId) -> bool {
    let real = items.real_item(item);
    matches!(items[real].kind, ItemKind::Func(_) | ItemKind::Cond(_))
}

fn functype(items: &Items, item: ItemId) -> Option<Functype> {
    match &items[item].kind {
        ItemKind::Func(f) => Some(f.imp.functype()),
        _ => None,
    }
}

impl Optimizer<'_, '_> {
    /// `substitute_gc`: whether ORDER BY or GROUP BY was changed.
    pub(crate) fn substitute_gc(&mut self, cond: Option<ItemId>) -> Result<bool, Reported> {
        let gcs = self.indexed_gcs();
        if gcs.is_empty() {
            return Ok(false);
        }
        if let Some(cond) = cond {
            self.substitute_in_cond(cond, &gcs)?;
        }
        let by_group = !self.j.group_list.is_empty();
        let list = if by_group { &self.j.group_list } else { &self.j.order };
        let (list, mut changed) = (list.clone(), false);
        for order in &list {
            let item = self.r.items.slot(order.item);
            if !can_be_substituted(self.r.items, item) {
                continue;
            }
            let found = gcs.iter().copied().find(|&gc| {
                let table = &self.r.lex[gc.0];
                let usable = match by_group {
                    true => table.keys_in_use_for_group_by,
                    false => table.keys_in_use_for_order_by,
                };
                let field = self.gc_field(gc);
                field.part_of_key & usable != 0 && self.is_gc_for_expr(item, gc, field.result_type())
            });
            if let Some(gc) = found {
                let field = self.gc_item(gc);
                self.r.add_hidden_item(self.block, field);
                // EXPLAIN goes on telling what was written.
                self.r.lex.expressions_of_gc_items.insert(field, item);
                // The select list and the other clause may have the expression in the same place.
                self.r.items.set_slot(order.item, field);
                self.j.fields.insert(0, field);
                changed = true;
            }
        }
        Ok(changed)
    }

    fn indexed_gcs(&self) -> Vec<IndexedGc> {
        let mut gcs = Vec::new();
        for &leaf in &self.r.lex[self.block].leaf_tables {
            let share = &self.r.tables[leaf].share;
            if share.vfields == 0 || share.keys.is_empty() {
                continue;
            }
            let in_key = |f: &&Field| f.is_gcol() && f.part_of_key | f.part_of_prefixkey != 0;
            let fields = share.fields.iter().filter(in_key).map(|f| (leaf, f.field_index));
            gcs.extend(fields.filter(|&gc| {
                self.gc_expression(gc)
                    .is_some_and(|(items, item)| can_be_substituted(items, item))
            }));
        }
        gcs
    }

    fn gc_field(&self, (table, column): IndexedGc) -> &Field {
        &self.r.tables[table].share.fields[column as usize]
    }

    fn gc_expression(&self, (table, column): IndexedGc) -> Option<(&Items, ItemId)> {
        let generators = self.r.tables[table].generators.as_ref()?;
        let (items, item) = generators.expression(column)?;
        Some((items.downcast_ref()?, ItemId(item)))
    }

    /// `new Item_field`, which the query reads.
    fn gc_item(&mut self, (table, column): IndexedGc) -> ItemId {
        self.r.mark_column_used(table, column, crate::MarkColumns::Read);
        let context = self.r.lex[self.block].context.expect("every block has one");
        self.r.new_field_item(context, table, column)
    }

    /// `get_gc_for_expr`
    fn is_gc_for_expr(&self, item: ItemId, gc: IndexedGc, wanted: ItemResult) -> bool {
        let Some((items, mut expr)) = self.gc_expression(gc) else {
            return false;
        };
        if wanted != self.gc_field(gc).result_type()
            || wanted == ItemResult::String && items[expr].base.data_type == handler::FieldType::Json
        {
            return false;
        }
        let item = self.r.items.real_item(item);
        let of_query = functype(self.r.items, item);
        for wrapper in [Functype::Collate, Functype::Typecast, Functype::JsonUnquote] {
            if functype(items, expr) == Some(wrapper) && of_query != Some(wrapper) {
                expr = items.children(expr)[0];
            }
        }
        can_be_substituted(items, expr) && self.r.items.eq_in(item, items, expr, Some(gc.0))
    }

    /// The conditions for which `gc_subst_analyzer` says yes, and `gc_subst_transformer` of each.
    fn substitute_in_cond(&mut self, cond: ItemId, gcs: &[IndexedGc]) -> Result<(), Reported> {
        if let ItemKind::Cond(c) = self.kind(cond) {
            return c
                .list
                .clone()
                .into_iter()
                .try_for_each(|c| self.substitute_in_cond(c, gcs));
        }
        let args = self.args(cond);
        let base = |item: ItemId| &self.r.items[item].base;
        let is_const = |item: ItemId| base(item).used_tables & !(OUTER_REF_TABLE_BIT | INNER_TABLE_BIT) == 0;
        let is_expr = |item: ItemId| can_be_substituted(self.r.items, item);
        let (place, wanted) = match self.functype(cond) {
            Some(Functype::Eq | Functype::Lt | Functype::Le | Functype::Ge | Functype::Gt) => {
                if is_expr(args[0]) && is_const(args[1]) {
                    (0, base(args[1]).result_type())
                } else if is_expr(args[1]) && is_const(args[0]) {
                    (1, base(args[0]).result_type())
                } else {
                    return Ok(());
                }
            }
            Some(Functype::Between | Functype::In) if is_expr(args[0]) => {
                let wanted = base(args[1]).result_type();
                if !args[1..]
                    .iter()
                    .all(|&a| is_const(a) && base(a).result_type() == wanted)
                {
                    return Ok(());
                }
                (0, wanted)
            }
            _ => return Ok(()),
        };
        // `substitute_gc_expression`
        let collation = base(args[place]).collation.collation;
        let found = gcs.iter().copied().find(|&gc| {
            let field = self.gc_field(gc);
            let keys = (field.part_of_key | field.part_of_prefixkey) & self.r.lex[gc.0].keys_in_use_for_query;
            // The index has its own order: with another collation it would give other rows.
            let other_order = field.is_field_for_functional_index()
                && field.match_collation_to_optimize_range()
                && !std::ptr::eq(collation, field.charset);
            keys != 0 && !field.is_array() && !other_order && self.is_gc_for_expr(args[place], gc, wanted)
        });
        let Some(gc) = found else {
            return Ok(());
        };
        let field = self.gc_item(gc);
        self.r.items.set_child(cond, place, field);
        self.refix(cond)
    }
}
