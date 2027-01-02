// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_base.cc (setup_ftfuncs), sql/sql_resolver.cc (fulltext_uses_rollup_column,
// lift_fulltext_from_having_to_select_list), sql/item_func.cc (NonAggregatedFullTextSearchVisitor).

//! MATCH ... AGAINST in a query block.

use crate::optimizer_switch::*;
use crate::*;
use item::*;
use session::Reported;

/// `NonAggregatedFullTextSearchVisitor`: every MATCH in `item` that is in no aggregate and behind no reference, whose target is looked
/// at elsewhere.
pub(crate) fn non_aggregated_matches(items: &Items, item: ItemId, out: &mut Vec<ItemId>) {
    match &items[item].kind {
        ItemKind::Sum(_) => return,
        ItemKind::Ref(r) if !matches!(r.kind, RefKind::View { .. }) => return,
        ItemKind::Func(f) if f.imp.functype() == Functype::Ft => return out.push(item),
        _ => {}
    }
    for child in items.children(item) {
        non_aggregated_matches(items, child, out);
    }
}

/// The columns of a MATCH as they were resolved; its last argument is no column.
fn columns_of(items: &Items, item: ItemId) -> Vec<ItemId> {
    match &items[item].kind {
        ItemKind::Func(f) => f.args[..f.args.len() - 1].to_vec(),
        _ => Vec::new(),
    }
}

impl Resolver<'_> {
    /// `setup_ftfuncs`: finds the index of each MATCH, and lets equal ones share one search.
    pub fn setup_ftfuncs(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        let invisible = self.thd.optimizer_switch(OPTIMIZER_SWITCH_USE_INVISIBLE_INDEXES);
        let list = self.lex[block].ftfunc_list.clone();
        for (i, &id) in list.iter().enumerate() {
            let func = self.items.as_match(id).expect("the list has nothing else");
            if let Some(table) = func.table_ref.get() {
                let field = |&column: &ItemId| match &self.items
                    [self.items.real_item(self.items.unwrap_rollup_group(column))]
                .kind
                {
                    ItemKind::Field(f) => Some(f.field_index),
                    _ => None,
                };
                let columns: Vec<u16> = columns_of(self.items, id).iter().filter_map(field).collect();
                let in_use = self.lex[table].keys_in_use_for_query;
                func.fix_index(self.thd, self.tables, &columns, in_use, invisible)?;
            }
            for &other in &list[..i] {
                if func.master.get().is_none() && self.items.eq(id, other) {
                    self.items.set_match_master(other, id);
                }
            }
        }
        Ok(())
    }

    /// `fulltext_uses_rollup_column`: it cannot be computed for a row that stands for several groups.
    pub(super) fn fulltext_uses_rollup_column(&self, block: QueryBlockId) -> bool {
        let (items, b) = (&*self.items, &self.lex[block]);
        if b.ftfunc_list.is_empty() {
            return false;
        }
        let depends = |&id: &ItemId| items[id].base.has(PROP_HAS_GROUPING_SET_DEP);
        let is_grouped = |column: ItemId| self.lex.find_in_group_list(items, block, column).is_some();
        let uses_grouped = |order: &Order| {
            items.walk(items.slot(order.item), Walk::Prefix, &mut |items, id| {
                items.is_function_of_type(id, Functype::Ft) && columns_of(items, id).into_iter().any(is_grouped)
            })
        };
        b.ftfunc_list.iter().any(depends) || b.order_list.iter().chain(&b.group_list).any(uses_grouped)
    }

    /// `lift_fulltext_from_having_to_select_list`: a MATCH can be computed only while the row is current, which is before the rows are
    /// grouped. So that of HAVING becomes a hidden column of the select list.
    pub(super) fn lift_fulltext_from_having_to_select_list(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        let Some(having) = self.lex[block].having_cond else {
            return Ok(());
        };
        let mut found = Vec::new();
        non_aggregated_matches(self.items, having, &mut found);
        for id in found {
            let count = self.lex[block].fields.len();
            let slots = &self.lex[block].base_ref_items[..count];
            let slot = match slots.iter().find(|&&slot| self.items.slot(slot) == id) {
                Some(&slot) => slot,
                None => self.add_hidden_item(block, id),
            };
            let ident = ItemIdent {
                context: self.lex[block].context.expect("every block has one").0,
                field_name: b"<fulltext>"[..].into(),
                ..Default::default()
            };
            let reference = self.items.new_ref(slot, RefKind::Direct, ident);
            let having = self.lex[block].having_cond.expect("just asked");
            let is_plain_ref = |items: &Items, id| matches!(items[id].kind, ItemKind::Ref(_)) && id != reference;
            let new = self
                .items
                .compile(having, &mut |items, id| !is_plain_ref(items, id), &mut |_, item| {
                    Ok(if item == id { reference } else { item })
                })?;
            self.lex[block].having_cond = Some(new);
        }
        Ok(())
    }
}
