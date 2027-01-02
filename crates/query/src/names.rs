// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/item.cc (Item_field::fix_fields, Item_ref::fix_fields), sql/item_sum.cc (init_sum_func_check,
// check_sum_func), sql/sql_lex.cc (mark_as_dependent).

//! What a name means where it stands: a column of the block's tables, an expression of its select list, or something of a query
//! outside. And which query an aggregate belongs to.

use crate::Resolver;
use crate::sql_base::*;
use crate::sql_lex::*;
use errors::*;
use handler::{HA_PART_KEY_SEG, HA_PRIMARY_KEY_IN_READ_INDEX, KeyPart};
use item::item_func_var::is_same_variable;
use item::*;
use session::{Reported, SecurityContext, Severity, Thd};
use std::sync::Arc;

impl NameResolver for Lex {
    fn check_covering_prefix_keys(
        &mut self,
        items: &Items,
        tables: &OpenTables,
        field: ItemId,
        pattern: Option<(usize, bool)>,
    ) {
        let ItemKind::Field(ItemField {
            table: Some(id),
            field_index,
            ..
        }) = items[field].kind
        else {
            return;
        };
        let table = &tables[id];
        let field = &table.share.fields[field_index as usize];
        // InnoDB reads the whole column nevertheless (`build_template`). Another engine has only its beginning, which MySQL takes
        // for the whole text.
        let reads_whole = table.state.cached_table_flags & HA_PRIMARY_KEY_IN_READ_INDEX != 0;
        // shortcut: nobody computes a virtual column while only the index is read, so its beginning covers nothing here; MySQL's plan
        // differs for `LIKE 'abc%'` on such a column.
        let pattern = pattern.filter(|_| !field.is_virtual_gcol());
        let wanted = pattern.map(|(length, open_ended)| length + usize::from(!open_ended && !reads_whole));
        let is_short = |part: &KeyPart| {
            part.key_part_flag & HA_PART_KEY_SEG != 0
                && part.field_index == field_index
                && wanted.is_none_or(|n| usize::from(part.length) / (field.charset.mbmaxlen as usize) < n)
        };
        let keys = table.share.keys.iter().enumerate();
        let short = keys.filter(|(i, key)| field.part_of_prefixkey >> i & 1 != 0 && key.key_part.iter().any(is_short));
        let short = short.fold(0, |all, (i, _)| all | 1 << i);
        // An expression of the table itself (a generated column, a CHECK, a default) is resolved outside of a statement.
        if let Some(table) = self.table_refs.get_mut(id.0 as usize) {
            table.covering_keys &= !short;
        }
    }
    fn eval_with_subqueries(
        &mut self,
        thd: &mut Thd,
        items: &mut Items,
        tables: &mut OpenTables,
        ids: &[ItemId],
        f: &mut dyn FnMut(&mut EvalContext),
    ) -> Result<(), Reported> {
        let mut resolver = Resolver {
            thd,
            items,
            tables,
            lex: self,
        };
        ids.iter().try_for_each(|&id| resolver.optimize_subqueries(id))?;
        resolver.eval(f);
        Ok(())
    }

    fn security_ctx(&self, context: u32) -> Option<Arc<SecurityContext>> {
        self[ContextId(context)].security_ctx.clone()
    }

    fn check_grouping(&self, thd: &mut Thd, args: usize) -> Result<TableMap, Reported> {
        if args > 64 {
            return Err(thd.my_error(
                ER_INVALID_NO_OF_ARGS,
                &["GROUPING".into(), (args as i64).into(), "64".into()],
            ));
        }
        let block = &self[self.current()];
        let in_condition = matches!(block.resolve_place, ResolvePlace::JoinNest | ResolvePlace::Condition);
        if !block.is_explicitly_grouped() || in_condition {
            return Err(thd.my_error(ER_INVALID_GROUP_FUNC_USE, &[]));
        }
        Ok(block.all_tables_map())
    }

    fn in_condition(&self) -> bool {
        self[self.current()].resolve_place == ResolvePlace::Condition
    }

    fn is_where_cond(&self, item: ItemId) -> bool {
        self[self.current()].where_cond == Some(item)
    }

    fn is_outer_field(&self, items: &Items, field: ItemId) -> bool {
        matches!(&items[items.real_item(field)].kind, ItemKind::Field(f)
            if f.table.is_some_and(|t| self.is_inner_table_of_outer_join(t)))
    }

    fn mark_used_columns(&mut self, mark: MarkColumns) -> MarkColumns {
        std::mem::replace(&mut self.mark_used_columns, mark)
    }

    fn fulltext_searched(&mut self, tables: &mut OpenTables, table: TableId, columns: &[u16]) {
        let open = &mut tables[table];
        let doc_id = open.fts_doc_id_field();
        let read = doc_id.as_ref().map_or(columns, std::slice::from_ref);
        for &field_index in read {
            // `update_table_read_set`
            if !open.read_set.is_set(field_index.into()) {
                open.read_set.set(field_index.into());
                self[table].covering_keys &= open.share.fields[field_index as usize].part_of_key;
            }
        }
        let table = &mut self[table];
        table.fulltext_searched = true;
        if doc_id.is_none() {
            table.covering_keys = 0;
        }
    }

    fn assigns_variable(&self, name: &[u8]) -> bool {
        self.set_var_list.iter().any(|set| is_same_variable(set, name))
    }

    fn resolve_field(
        &mut self,
        thd: &mut Thd,
        items: &mut Items,
        tables: &mut OpenTables,
        item: &mut ItemId,
    ) -> Result<(), Reported> {
        let mut r = Resolver {
            thd,
            items,
            tables,
            lex: self,
        };
        match &r.items[*item].kind {
            ItemKind::Field(field) => {
                let Some(view) = r.lex[ContextId(field.ident.context)].view_error_handler_arg else {
                    return r.fix_field(item);
                };
                let handler = crate::view_error_handler(r.thd, r.lex, view);
                r.thd.push_internal_handler(handler);
                let result = r.fix_field(item);
                r.thd.pop_internal_handler();
                result
            }
            ItemKind::InsertValue(_) => r.fix_insert_value(item),
            _ => Err(r.not_supported("variables of stored programs")),
        }
    }

    fn resolve_ref(
        &mut self,
        thd: &mut Thd,
        items: &mut Items,
        tables: &mut OpenTables,
        item: &mut ItemId,
    ) -> Result<(), Reported> {
        Resolver {
            thd,
            items,
            tables,
            lex: self,
        }
        .fix_ref(item)
    }

    fn resolve_subquery(
        &mut self,
        thd: &mut Thd,
        items: &mut Items,
        tables: &mut OpenTables,
        item: &mut ItemId,
    ) -> Result<(), Reported> {
        Resolver {
            thd,
            items,
            tables,
            lex: self,
        }
        .fix_subselect(item)
    }

    fn init_sum_func_check(&mut self, thd: &mut Thd, items: &mut Items, item: ItemId) -> Result<(), Reported> {
        let block = self.current();
        let (is_window_function, name) = {
            let sum = sum_of(items, item);
            (sum.window.is_some(), sum.imp.func_name())
        };
        let mut in_sum_func = None;
        if is_window_function {
            if self.deny_window_function(block) {
                return Err(thd.my_error(ER_WINDOW_INVALID_WINDOW_FUNC_USE, &[name.into()]));
            }
        } else {
            if self.allow_sum_func == 0 {
                return Err(thd.my_error(ER_INVALID_GROUP_FUNC_USE, &[]));
            }
            in_sum_func = self.in_sum_func.replace(item);
        }
        self.saved_deny_window_func.push(self.deny_window_func);
        self.deny_window_func |= 1 << self[block].nest_level;
        let sum = sum_of(items, item);
        sum.base_query_block = Some(block);
        sum.in_sum_func = in_sum_func;
        sum.aggr_query_block = None;
        sum.max_aggr_level = -1;
        sum.max_sum_func_level = -1;
        items[item].base.used_tables = 0;
        Ok(())
    }

    fn check_sum_func(&mut self, thd: &mut Thd, items: &mut Items, item: &mut ItemId) -> Result<(), Reported> {
        let id = *item;
        let deny_window_func = self.saved_deny_window_func.pop().expect("init_sum_func_check ran");
        if sum_of(items, id).window.is_some() {
            let base = sum_of(items, id).base_query_block.unwrap();
            sum_of(items, id).aggr_tables = self[base].all_tables_map();
            self.deny_window_func = deny_window_func;
            return Ok(());
        }
        let sum = sum_of(items, id);
        let base = sum.base_query_block.unwrap();
        let base_level = self[base].nest_level;
        let max_aggr_level = sum.max_aggr_level as i32;
        let max_sum_func_level = sum.max_sum_func_level;
        let allowed_here = self.allow_sum_func & (1 << base_level) != 0;
        let mut aggr = None;
        if base_level == max_aggr_level {
            aggr = allowed_here.then_some(base);
        } else if max_aggr_level >= 0 || !allowed_here {
            // The outermost query whose columns it takes, or one outside where an aggregate may stand.
            let mut outer = self.outer_query_block(base);
            while let Some(block) = outer.filter(|&b| self[b].nest_level >= max_aggr_level) {
                if self.allow_sum_func & (1 << self[block].nest_level) != 0 {
                    aggr = Some(block);
                }
                outer = self.outer_query_block(block);
            }
        } else {
            aggr = Some(base);
        }
        if aggr.is_none() && allowed_here && thd.variables.sql_mode & session::MODE_ANSI == 0 {
            aggr = Some(base);
        }
        let Some(aggr) = aggr.filter(|&b| self[b].nest_level > max_sum_func_level as i32) else {
            return Err(thd.my_error(ER_INVALID_GROUP_FUNC_USE, &[]));
        };
        for arg in items.children(id) {
            let nested = items[arg].base.has(PROP_AGGREGATION)
                && self.walk_all(
                    items,
                    arg,
                    &mut |items, i| matches!(&items[i].kind, ItemKind::Sum(s) if s.aggr_query_block == Some(aggr)),
                );
            if nested {
                return Err(thd.my_error(ER_INVALID_GROUP_FUNC_USE, &[]));
            }
        }
        let expression = self[aggr].master.unwrap();
        if !self.is_simple(expression) && aggr == self.global_parameters(expression) {
            let number = self[aggr].current_order_by_number;
            return Err(thd.my_error(ER_AGGREGATE_ORDER_FOR_UNION, &[number.into()]));
        }
        if aggr != base {
            self[aggr].inner_sum_func_list.push(id);
            self[aggr].with_sum_func = true;
            let mut block = Some(base);
            while let Some(b) = block.filter(|&b| b != aggr) {
                if let Some(subquery) = self[self[b].master.unwrap()].item {
                    items[subquery].base.accum_properties |= PROP_AGGREGATION;
                }
                block = self.outer_query_block(b);
            }
            self.mark_as_dependent(base, aggr, true);
        }
        let aggr_level = self[aggr].nest_level;
        let in_sum_func = sum_of(items, id).in_sum_func;
        if let Some(outer) = in_sum_func {
            let outer_level = self[sum_of(items, outer).base_query_block.unwrap()].nest_level;
            let outer = sum_of(items, outer);
            if outer_level >= aggr_level {
                outer.max_sum_func_level = outer.max_sum_func_level.max(aggr_level as i8);
            }
            outer.max_sum_func_level = outer.max_sum_func_level.max(max_sum_func_level);
        }
        self[aggr].m_agg_func_used = true;
        let sum = sum_of(items, id);
        sum.aggr_query_block = Some(aggr);
        sum.aggr_level = aggr_level as i8;
        sum.aggr_tables = if aggr == base {
            self[base].all_tables_map()
        } else {
            OUTER_REF_TABLE_BIT
        };
        self.in_sum_func = in_sum_func;
        self.deny_window_func = deny_window_func;
        Ok(())
    }
}

fn sum_of(items: &mut Items, id: ItemId) -> &mut ItemSum {
    match &mut items[id].kind {
        ItemKind::Sum(sum) => sum,
        _ => unreachable!("an aggregate"),
    }
}

/// `select_alias_referencable`: whether a query in this clause may name an expression of the select list by its alias.
fn select_alias_referencable(place: ParsingContext) -> bool {
    use ParsingContext::*;
    matches!(place, SelectList | GroupBy | Having | Qualify | OrderBy)
}

impl Lex {
    /// `Query_block::mark_as_dependent`: this block and those between it and `last` have to be executed for each row of `last`.
    pub fn mark_as_dependent(&mut self, block: QueryBlockId, last: QueryBlockId, aggregate: bool) {
        let mut next = Some(block);
        while let Some(s) = next.filter(|&s| s != last) {
            let unit = self[s].master.unwrap();
            if self[s].uncacheable & UNCACHEABLE_DEPENDENT == 0 {
                self[s].uncacheable = self[s].uncacheable & !UNCACHEABLE_UNITED | UNCACHEABLE_DEPENDENT;
                self[unit].uncacheable = self[unit].uncacheable & !UNCACHEABLE_UNITED | UNCACHEABLE_DEPENDENT;
                for other in self[unit].query_blocks.clone() {
                    if other != s && self[other].uncacheable & (UNCACHEABLE_DEPENDENT | UNCACHEABLE_UNITED) == 0 {
                        self[other].uncacheable |= UNCACHEABLE_UNITED;
                    }
                }
            }
            next = self.outer_query_block(s);
            if aggregate {
                let map = if next == Some(last) {
                    self[last].all_tables_map()
                } else {
                    OUTER_REF_TABLE_BIT
                };
                self.accumulate_used_tables(unit, map);
            }
        }
    }

    /// `Query_expression::accumulate_used_tables`: tables outside that the query uses.
    pub fn accumulate_used_tables(&mut self, expression: QueryExpressionId, map: TableMap) {
        let e = &mut self[expression];
        if e.item.is_some() {
            e.subquery_used_tables |= map;
        } else if e.m_lateral_deps != 0 {
            e.m_lateral_deps |= map;
        }
    }
}

/// What `fix_outer_field` came to.
enum Outer {
    /// The item is resolved, or another stands for it.
    Complete,
    Field(TableId, u16),
}

impl Resolver<'_> {
    /// The static function `mark_as_dependent` of item.cc.
    fn mark_item_as_dependent(
        &mut self,
        last: QueryBlockId,
        current: QueryBlockId,
        resolved: ItemId,
        mark: Option<ItemId>,
    ) {
        for id in mark.into_iter().chain([resolved]) {
            match &mut self.items[id].kind {
                ItemKind::Field(f) => f.ident.depended_from = Some(last),
                ItemKind::Ref(r) => r.ident.depended_from = Some(last),
                _ => unreachable!("a name"),
            }
        }
        self.lex.mark_as_dependent(current, last, false);
        for id in mark.into_iter().chain([resolved]) {
            if self.items[id].base.fixed {
                self.items[id].base.used_tables = OUTER_REF_TABLE_BIT;
            }
        }
        if self.lex.is_explain {
            let ident = item_ident(self.items, resolved).unwrap().clone();
            let table = ident.table_name.unwrap_or_default();
            // The database is that of the table found, whether it was written or not.
            let tables = self.lex[last].table_list.iter().map(|&t| &self.lex[t]);
            let mut named = tables.filter(|t| t.is_base_table() && t.alias == table);
            let db = ident.db_name.filter(|db| !db.is_empty());
            let db = db.or_else(|| named.next().map(|t| t.db.clone())).unwrap_or_default();
            let dot = |name: &[u8]| if name.is_empty() { "" } else { "." };
            let expression = self.lex[last].master.unwrap();
            let is_set_operation_block =
                !self.lex.is_simple(expression) && self.lex.global_parameters(expression) == last;
            let shown = if is_set_operation_block {
                self.lex[expression].query_blocks[0]
            } else {
                last
            };
            let numbers = (self.lex[current].select_number, self.lex[shown].select_number);
            self.thd.push_warning(
                Severity::Note,
                ER_WARN_FIELD_RESOLVED,
                &[
                    (&db[..]).into(),
                    dot(&db).into(),
                    (&table[..]).into(),
                    dot(&table).into(),
                    (&ident.field_name[..]).into(),
                    numbers.0.into(),
                    numbers.1.into(),
                ],
            );
        }
    }

    /// `find_field_in_group_list`: the grouping expression a name means, the best match if there are several.
    fn find_field_in_group_list(&mut self, find: ItemId, block: QueryBlockId) -> Result<Option<SlotId>, Reported> {
        let ident = item_ident(self.items, find).expect("a name").clone();
        let mut found: Option<SlotId> = None;
        let mut found_degree = 0;
        for group in self.lex[block].group_list.iter().map(|o| o.item).collect::<Vec<_>>() {
            let item = self.items.slot(group);
            let real = self.items.real_item(item);
            if !matches!(self.items[real].kind, ItemKind::Field(_)) {
                continue;
            }
            let Some(column) = item_ident(self.items, item) else {
                continue;
            };
            if !same_name(&column.field_name, &ident.field_name) {
                continue;
            }
            let mut degree = 1;
            if let (Some(a), Some(b)) = (&column.table_name, &ident.table_name) {
                if !same_table_name(a, b) {
                    return Ok(None);
                }
                degree += 1;
                if let (Some(a), Some(b)) = (&column.db_name, &ident.db_name) {
                    if a != b {
                        return Ok(None);
                    }
                    degree += 1;
                }
            }
            if degree > found_degree {
                found_degree = degree;
                found = Some(group);
            } else if degree == found_degree
                && let Some(f) = found
                && !self.items.eq(self.items.slot(f), item)
            {
                let name = full_name(&ident);
                return Err(self
                    .thd
                    .my_error(ER_NON_UNIQ_ERROR, &[(&name[..]).into(), self.lex.where_.into()]));
            }
        }
        Ok(found)
    }

    /// `resolve_ref_in_select_and_group`
    fn resolve_ref_in_select_and_group(
        &mut self,
        name: ItemId,
        block: QueryBlockId,
    ) -> Result<Option<SlotId>, Reported> {
        if self.lex[block].base_ref_items.is_empty() {
            return Ok(None);
        }
        let fields = self.lex[block].fields.clone();
        let select_ref = self.find_item_in_list(name, &fields)?;
        if let Some((_, _, Resolution::ResolvedAgainstAlias)) = select_ref {
            self.set_alias_of_expr(name);
        }
        let b = &self.lex[block];
        if b.having_fix_field && !self.items[name].base.has(PROP_AGGREGATION) && !b.group_list.is_empty() {
            let group = self.find_field_in_group_list(name, block)?;
            if let Some(group) = group {
                if let Some((place, ..)) = select_ref
                    && !self.items.eq(self.items.slot(group), fields[place])
                {
                    let name = item_full_name(self.items, name);
                    self.warn_non_unique(&name);
                }
                return Ok(Some(group));
            }
        }
        let Some((place, counter, _)) = select_ref else {
            return Ok(None);
        };
        if self.items[fields[place]].base.has(PROP_WINDOW_FUNCTION) && self.lex.deny_window_function(block) {
            let name = item_ident(self.items, name).unwrap().field_name.clone();
            return Err(self
                .thd
                .my_error(ER_WINDOW_INVALID_WINDOW_FUNC_ALIAS_USE, &[(&name[..]).into()]));
        }
        if counter >= self.lex[block].resolved_fields {
            let name = self.items[name].base.item_name.as_bytes().to_vec();
            return Err(self.thd.my_error(
                ER_ILLEGAL_REFERENCE,
                &[(&name).into(), "forward reference in item list".into()],
            ));
        }
        Ok(Some(self.lex[block].base_ref_items[counter]))
    }

    pub(crate) fn warn_non_unique(&mut self, name: &[u8]) {
        let place = self.lex.where_;
        self.thd
            .push_warning(Severity::Warning, ER_NON_UNIQ_ERROR, &[name.into(), place.into()]);
    }

    fn set_alias_of_expr(&mut self, id: ItemId) {
        match &mut self.items[id].kind {
            ItemKind::Field(f) => f.ident.alias_of_expr = true,
            ItemKind::Ref(r) => r.ident.alias_of_expr = true,
            _ => {}
        }
    }

    /// `is_null_on_empty_table`: an aggregate without GROUP BY makes a row even of no rows, in which each column is NULL.
    pub(crate) fn is_null_on_empty_table(&self, item: ItemId) -> bool {
        let ident = item_ident(self.items, item).expect("a name");
        let block = &self.lex[self.lex[ContextId(ident.context)].query_block.unwrap()];
        if let Some(outer) = ident.depended_from {
            let outer = &self.lex[outer];
            return outer.resolve_place == ResolvePlace::SelectList
                && (((block.with_sum_func || outer.with_sum_func) && outer.group_list.is_empty())
                    || outer.olap == OlapType::Rollup);
        }
        block.resolve_place == ResolvePlace::SelectList
            && ((block.with_sum_func && block.group_list.is_empty() && self.lex.in_sum_func.is_none())
                || block.olap == OlapType::Rollup)
    }

    /// Raises `max_aggr_level` of the aggregate being resolved: it takes a column of a query at `level`.
    fn note_aggregated_level(&mut self, level: i32, same_level_only: bool) {
        let Some(sum) = self.lex.in_sum_func else { return };
        let base = sum_of(self.items, sum).base_query_block.unwrap();
        let base_level = self.lex[base].nest_level;
        if if same_level_only {
            base_level == level
        } else {
            base_level >= level
        } {
            let sum = sum_of(self.items, sum);
            sum.max_aggr_level = sum.max_aggr_level.max(level as i8);
        }
    }

    /// `Item_field::fix_fields`
    fn fix_field(&mut self, item: &mut ItemId) -> Result<(), Reported> {
        let ItemKind::Field(f) = &self.items[*item].kind else {
            unreachable!("the caller looked");
        };
        let ident = f.ident.clone();
        let context = ContextId(ident.context);
        let block = self.lex.current();
        let report = if self.lex.use_only_table_context {
            REPORT_ALL_ERRORS
        } else {
            REPORT_NON_UNIQUE
        };
        let (first, last) = {
            let c = &self.lex[context];
            (c.first_name_resolution_table, c.last_name_resolution_table)
        };
        let mut found = self.find_field_in_tables(*item, first, last, report)?;
        if found == Found::Nothing {
            if self.lex[block].is_item_list_lookup {
                // ORDER BY and the like: an alias of the select list.
                let fields = self.lex[block].fields.clone();
                if let Some((place, counter, resolution)) = self.find_item_in_list(*item, &fields)? {
                    let against_alias = resolution == Resolution::ResolvedAgainstAlias;
                    if against_alias {
                        self.set_alias_of_expr(*item);
                    }
                    if let ItemKind::Field(other) = &self.items[fields[place]].kind {
                        let (table, i) = (other.table.expect("it is resolved"), other.field_index);
                        let depended_from = other.ident.depended_from;
                        self.set_field(*item, table, i);
                        if let Some(outer) = depended_from {
                            let current = self.lex[context].query_block.unwrap();
                            self.mark_item_as_dependent(outer, current, *item, Some(*item));
                        }
                        return Ok(());
                    }
                    let slot = if against_alias {
                        self.lex[block].base_ref_items[counter]
                    } else {
                        self.items.add_slot(fields[place])
                    };
                    if against_alias
                        && self.items[fields[place]].base.has(PROP_WINDOW_FUNCTION)
                        && self.lex.deny_window_function(block)
                    {
                        let name = &ident.field_name[..];
                        return Err(self
                            .thd
                            .my_error(ER_WINDOW_INVALID_WINDOW_FUNC_ALIAS_USE, &[name.into()]));
                    }
                    let ident = ItemIdent {
                        alias_of_expr: against_alias,
                        ..ident
                    };
                    *item = self.items.new_ref(slot, RefKind::Direct, ident);
                    return Ok(());
                }
            }
            let outer = self.fix_outer_field(item)?;
            if self.lex[block].window_order_fix_field {
                let name = full_name(&ident);
                return Err(self.thd.my_error(ER_INVALID_OUTER_REFERENCE, &[(&name[..]).into()]));
            }
            match outer {
                Outer::Complete => return Ok(()),
                Outer::Field(table, i) => found = Found::BaseField(table, i),
            }
        }
        let own_block = self.lex[context].query_block.unwrap();
        self.note_aggregated_level(self.lex[own_block].nest_level, true);
        match found {
            Found::Nothing => unreachable!("an error was reported"),
            Found::ViewField(view_item) => {
                if self.is_null_on_empty_table(*item) {
                    self.items[view_item].base.nullable = true;
                    let real = self.items.real_item(view_item);
                    if let ItemKind::Field(f) = &self.items[real].kind {
                        let table = f.table.unwrap();
                        self.lex[table].nullable = true;
                    }
                }
                *item = view_item;
            }
            Found::BaseField(table, i) => {
                if self.table(table).share.fields[i as usize].is_hidden_by_system() {
                    let name = ident.field_name.clone();
                    return Err(self.bad_field(&name));
                }
                let depended_from = item_ident(self.items, *item).unwrap().depended_from;
                self.set_field(*item, table, i);
                if depended_from.is_some() {
                    self.items[*item].base.used_tables = OUTER_REF_TABLE_BIT;
                }
                if self.is_null_on_empty_table(*item) {
                    self.items[*item].base.nullable = true;
                    self.lex[table].nullable = true;
                }
            }
        }
        Ok(())
    }

    /// `Item_insert_value::fix_fields`: outside of ON DUPLICATE KEY UPDATE it is NULL.
    fn fix_insert_value(&mut self, item: &mut ItemId) -> Result<(), Reported> {
        let id = *item;
        let mut arg = self.items.children(id)[0];
        // That of an alias of the row is resolved, and is no function in the text.
        let is_values_function = !self.items[arg].base.fixed;
        if is_values_function {
            let ident = item_ident(self.items, arg).expect("the grammar asks for a name");
            let context = ContextId(ident.context);
            let first = self.lex[context].first_name_resolution_table;
            let last = std::mem::replace(&mut self.lex[context].last_name_resolution_table, first);
            let fixed = self.fix_fields(&mut arg);
            self.lex[context].last_name_resolution_table = last;
            fixed?;
        }
        let arg = self.items.real_item(arg);
        let ItemKind::Field(f) = &self.items[arg].kind else {
            let args = ["".into(), "VALUES() function".into()];
            return Err(self.thd.my_error(ER_BAD_FIELD_ERROR, &args));
        };
        let table = f.table.expect("it is resolved");
        if self.lex.in_update_value_clause && self.tables[table].insert_values.is_some() {
            let from = self.items[arg].base.clone();
            self.items[id].kind = ItemKind::InsertValue(arg);
            let base = &mut self.items[id].base;
            let name = base.item_name.clone();
            *base = from;
            base.item_name = name;
            if is_values_function && !self.thd.is_resolved_again {
                let args = [
                    "VALUES function".into(),
                    "an alias (INSERT INTO ... VALUES (...) AS alias) and replace VALUES(col) in the ON DUPLICATE KEY \
                     UPDATE clause with alias.col"
                        .into(),
                ];
                self.thd
                    .push_warning(Severity::Warning, ER_WARN_DEPRECATED_SYNTAX, &args);
            }
            return Ok(());
        }
        let mut null = Item::null();
        null.base.item_name = self.items[id].base.item_name.clone();
        *item = self.items.add(null);
        if self.lex.in_update_value_clause {
            let language = self.thd.message_language;
            let text = errors::text_in(ER_WARN_DEPRECATED_VALUES_FUNCTION_ALWAYS_NULL, language);
            self.thd
                .push_warning_text(Severity::Warning, ER_WARN_DEPRECATED_SYNTAX, text.into());
        } else {
            let args = ["VALUES function".into()];
            self.thd
                .push_warning(Severity::Warning, ER_WARN_DEPRECATED_SYNTAX_NO_REPLACEMENT, &args);
        }
        Ok(())
    }

    /// Steps out from `block` to the query expression right below `target`, noting on the way that those between use tables outside.
    fn step_out(&mut self, block: &mut Option<QueryBlockId>, target: QueryBlockId) -> Option<QueryExpressionId> {
        loop {
            let expression = self.lex[(*block)?].master.unwrap();
            let outer = self.lex[expression].outer_query_block;
            if outer == Some(target) {
                return Some(expression);
            }
            self.lex.accumulate_used_tables(expression, OUTER_REF_TABLE_BIT);
            *block = outer;
        }
    }

    /// `Query_expression::place`
    fn place(&self, expression: QueryExpressionId) -> ParsingContext {
        let e = &self.lex[expression];
        if e.item.is_some() {
            e.place
        } else {
            ParsingContext::Derived
        }
    }

    /// An `Item_outer_ref` to `target`: a column of a grouped query outside.
    fn new_outer_ref(&mut self, slot: SlotId, ident: ItemIdent) -> ItemId {
        let id = self.items.new_ref(slot, RefKind::Outer, ident);
        if let ItemKind::Ref(r) = &mut self.items[id].kind {
            r.in_sum_func = self.lex.in_sum_func;
        }
        id
    }

    /// `Item_field::fix_outer_field`: looks for the column in the queries around this one, the nearest first.
    fn fix_outer_field(&mut self, item: &mut ItemId) -> Result<Outer, Reported> {
        let ident = item_ident(self.items, *item).unwrap().clone();
        let context = ContextId(ident.context);
        let own_block = self.lex[context].query_block.unwrap();
        let mut outer_context = self.lex[context].outer_context;
        let had_outer_context = outer_context.is_some();
        let mut block = Some(own_block);
        while let Some(outer) = outer_context {
            let c = self.lex[outer].clone();
            outer_context = c.outer_context;
            let select = c.query_block.unwrap();
            let Some(expression) = self.step_out(&mut block, select) else {
                continue;
            };
            let place = self.place(expression);
            if place == ParsingContext::Derived && self.lex[select].end_lateral_table.is_none() {
                continue;
            }
            let level = self.lex[select].nest_level;
            let grouped = self.lex[select].is_explicitly_grouped();
            let having = self.lex[select].having_fix_field;
            let (first, last) = (c.first_name_resolution_table, c.last_name_resolution_table);
            match self.find_field_in_tables(*item, first, last, REPORT_NON_UNIQUE)? {
                Found::BaseField(table, i) => {
                    let map = self.lex[table].map;
                    self.lex.accumulate_used_tables(expression, map);
                    let mut reference = None;
                    if !having && grouped && matches!(place, ParsingContext::SelectList | ParsingContext::Having) {
                        self.set_field(*item, table, i);
                        let slot = self.items.add_slot(*item);
                        reference = Some(self.new_outer_ref(slot, ident.clone()));
                    }
                    let in_outer_aggregate = self.lex.in_sum_func.is_some_and(|sum| {
                        let base = sum_of(self.items, sum).base_query_block.unwrap();
                        self.lex[base].nest_level >= level
                    });
                    if in_outer_aggregate {
                        self.note_aggregated_level(level, false);
                        self.set_field(*item, table, i);
                        self.mark_item_as_dependent(select, own_block, *item, reference);
                        *item = reference.unwrap_or(*item);
                        return Ok(Outer::Complete);
                    }
                    self.mark_item_as_dependent(select, own_block, *item, reference);
                    if having {
                        self.set_field(*item, table, i);
                        self.items[*item].base.used_tables = OUTER_REF_TABLE_BIT;
                        let slot = self.add_hidden_item(select, *item);
                        let name = ItemIdent {
                            context: context.0,
                            field_name: ident.field_name.clone(),
                            ..Default::default()
                        };
                        *item = self.items.new_ref(slot, RefKind::Direct, name);
                        return Ok(Outer::Complete);
                    }
                    if let Some(reference) = reference {
                        *item = reference;
                        return Ok(Outer::Complete);
                    }
                    return Ok(Outer::Field(table, i));
                }
                Found::ViewField(mut view_item) => {
                    let map = self.used_tables_for_level(view_item, select);
                    self.lex.accumulate_used_tables(expression, map);
                    if grouped && matches!(place, ParsingContext::Having | ParsingContext::Qualify) {
                        let slot = self.items.add_slot(view_item);
                        view_item = self.new_outer_ref(slot, ident.clone());
                    }
                    self.note_aggregated_level(level, false);
                    if self.items[view_item].base.used_tables != 0 {
                        self.mark_item_as_dependent(select, own_block, *item, Some(view_item));
                    }
                    *item = view_item;
                    return Ok(Outer::Complete);
                }
                Found::Nothing => {}
            }
            if select_alias_referencable(place)
                && ident.table_name.is_none()
                && c.resolve_in_select_list
                && let Some(slot) = self.resolve_ref_in_select_and_group(*item, select)?
            {
                let used = self.items[self.items.slot(slot)].base.used_tables;
                self.lex.accumulate_used_tables(expression, used);
                let ident = item_ident(self.items, *item).unwrap().clone();
                let plain = place == ParsingContext::Having || self.lex[select].group_list.is_empty();
                let reference = if plain {
                    self.items.new_ref(slot, RefKind::Direct, ident)
                } else {
                    self.new_outer_ref(slot, ident)
                };
                self.check_cols(self.items.slot(slot), 1)?;
                if self.items[reference].base.used_tables != 0 {
                    self.mark_item_as_dependent(select, own_block, *item, Some(reference));
                }
                *item = reference;
                return Ok(Outer::Complete);
            }
            self.lex.accumulate_used_tables(expression, OUTER_REF_TABLE_BIT);
        }
        if had_outer_context {
            return Err(self.bad_field(&full_name(&ident)));
        }
        // Once more, for the error that fits best.
        let c = &self.lex[context];
        let (first, last) = (c.first_name_resolution_table, c.last_name_resolution_table);
        self.find_field_in_tables(*item, first, last, REPORT_ALL_ERRORS)?;
        Err(self.bad_field(&full_name(&ident)))
    }

    /// `Item::used_tables_for_level` over an expression: the tables of `block` in it.
    pub(crate) fn used_tables_for_level(&self, item: ItemId, block: QueryBlockId) -> TableMap {
        let mut map = 0;
        self.walk_all(item, &mut |items, id| {
            if let ItemKind::Field(f) = &items[id].kind
                && let Some(table) = f.table
                && self.lex[table].query_block == Some(block)
            {
                map |= self.lex[table].map;
            }
            false
        });
        map
    }

    /// `Item_ref::fix_fields` of a name in HAVING: the select list and GROUP BY come first, then the queries outside.
    fn fix_ref(&mut self, item: &mut ItemId) -> Result<(), Reported> {
        let ident = item_ident(self.items, *item).unwrap().clone();
        let context = ContextId(ident.context);
        let block = self.lex[context].query_block.unwrap();
        let mut target = self.resolve_ref_in_select_and_group(*item, block)?;
        if target.is_none() && self.lex[block].resolve_place == ResolvePlace::Qualify {
            let c = &self.lex[context];
            let (first, last) = (c.first_name_resolution_table, c.last_name_resolution_table);
            target = match self.find_field_in_tables(*item, first, last, REPORT_NON_UNIQUE)? {
                Found::Nothing => None,
                Found::ViewField(i) => Some(self.add_hidden_item(block, i)),
                Found::BaseField(table, i) => {
                    let field = self.new_field_item(context, table, i);
                    Some(self.add_hidden_item(block, field))
                }
            };
        }
        if target.is_none() {
            target = match self.fix_outer_ref(item, &ident, context, block)? {
                Some(slot) => Some(slot),
                None => return Ok(()),
            };
        }
        let slot = target.unwrap();
        if let ItemKind::Ref(r) = &mut self.items[*item].kind {
            r.target = Some(slot);
        }
        let b = &self.lex[self.lex.current()];
        let aggregate_allowed = b.having_fix_field || b.resolve_place == ResolvePlace::Qualify;
        let aggregate = self.items[self.items.slot(slot)].base.has(PROP_AGGREGATION);
        if aggregate && (!aggregate_allowed || b.group_fix_field) {
            let name = full_name(&ident);
            return Err(self.thd.my_error(
                ER_ILLEGAL_REFERENCE,
                &[(&name[..]).into(), "reference to group function".into()],
            ));
        }
        if ident.depended_from.is_some() {
            self.items.set_ref_properties(*item);
        }
        Ok(())
    }

    /// The part of `Item_ref::fix_fields` that looks outside. `None`: another item stands for it now.
    fn fix_outer_ref(
        &mut self,
        item: &mut ItemId,
        ident: &ItemIdent,
        context: ContextId,
        own_block: QueryBlockId,
    ) -> Result<Option<SlotId>, Reported> {
        let mut outer_context = self.lex[context].outer_context;
        let mut block = Some(own_block);
        while let Some(outer) = outer_context {
            let c = self.lex[outer].clone();
            outer_context = c.outer_context;
            let select = c.query_block.unwrap();
            let Some(expression) = self.step_out(&mut block, select) else {
                continue;
            };
            let place = self.place(expression);
            if place == ParsingContext::Derived && self.lex[select].end_lateral_table.is_none() {
                continue;
            }
            let level = self.lex[select].nest_level;
            if select_alias_referencable(place)
                && ident.table_name.is_none()
                && c.resolve_in_select_list
                && let Some(slot) = self.resolve_ref_in_select_and_group(*item, select)?
            {
                let used = self.items[self.items.slot(slot)].base.used_tables;
                self.lex.accumulate_used_tables(expression, used);
                self.mark_item_as_dependent(select, own_block, *item, None);
                self.note_aggregated_level(level, false);
                return Ok(Some(slot));
            }
            let s = &self.lex[select];
            if place != ParsingContext::Having || (!s.with_sum_func && s.group_list.is_empty() && !s.is_distinct()) {
                let (first, last) = (c.first_name_resolution_table, c.last_name_resolution_table);
                match self.find_field_in_tables(*item, first, last, REPORT_NON_UNIQUE)? {
                    Found::ViewField(view_item) => {
                        let used = self.items[view_item].base.used_tables;
                        self.lex.accumulate_used_tables(expression, used);
                        self.mark_item_as_dependent(select, own_block, *item, Some(view_item));
                        *item = view_item;
                        return Ok(None);
                    }
                    Found::BaseField(table, i) => {
                        let map = self.lex[table].map;
                        self.lex.accumulate_used_tables(expression, map);
                        let field = self.new_field_item(context, table, i);
                        self.mark_item_as_dependent(select, own_block, *item, Some(field));
                        self.note_aggregated_level(level, false);
                        *item = field;
                        return Ok(None);
                    }
                    Found::Nothing => {}
                }
            }
            self.lex.accumulate_used_tables(expression, OUTER_REF_TABLE_BIT);
        }
        Err(self.bad_field(&full_name(ident)))
    }
}
