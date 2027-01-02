// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/aggregate_check.cc, sql/aggregate_check.h, sql/item.cc (Item_ident::local_column and the checks).

//! ONLY_FULL_GROUP_BY: whether each column outside of an aggregate has one value in a group. It has if GROUP BY determines it, by a unique
//! key, an equality of WHERE or of a join, or through a derived table.

use crate::sql_base::item_full_name;
use crate::{Order, Resolver, TableRef};
use errors::*;
use item::*;
use session::Reported;

const PSEUDO_TABLE_BITS: TableMap = INNER_TABLE_BIT | OUTER_REF_TABLE_BIT | RAND_TABLE_BIT;
/// `group_in_fd`: all expressions of GROUP BY are determined.
const ALL: u64 = u64::MAX;

/// `Group_check::enum_ident_check`, and the check of DISTINCT.
#[derive(Clone, Copy, PartialEq)]
enum Check {
    /// `CHECK_GROUP`
    Group,
    /// `CHECK_STRONG_SIDE_COLUMN`, with the map of the strong tables.
    StrongSideColumn(TableMap),
    /// `CHECK_COLUMN`
    Column,
}

/// `Group_check`
struct GroupCheck {
    select: QueryBlockId,
    /// `table`: the derived table whose query it looks at (`is_child`).
    table: Option<TableId>,
    search_in_underlying: bool,
    non_null_in_source: bool,
    /// Which expressions of GROUP BY are determined by `fd`, bit by place.
    group_in_fd: u64,
    /// The columns that the source determines, and the tables of which it determines all columns.
    fd: Vec<ItemId>,
    whole_tables_fd: TableMap,
    recheck_nullable_keys: TableMap,
    /// `MARKER_FUNC_DEP_NOT_NULL`: columns that cannot be NULL here, though they are nullable.
    not_null: Vec<ItemId>,
    mat_tables: Vec<GroupCheck>,
    failed_ident: Option<ItemId>,
}

impl Resolver<'_> {
    /// `Query_block::check_only_full_group_by`
    pub(crate) fn check_only_full_group_by(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        if self.lex[block].is_grouped() {
            GroupCheck::new(block, None).check_query(self)?;
        }
        match self.lex[block].is_distinct() {
            true => self.check_distinct(block),
            false => Ok(()),
        }
    }

    /// `Distinct_check::check_query`
    fn check_distinct(&mut self, block: QueryBlockId) -> Result<(), Reported> {
        for i in 0..self.lex[block].order_list.len() {
            let order = &self.lex[block].order_list[i];
            if order.in_field_list {
                continue;
            }
            let item = self.items.slot(order.item);
            let fields = self.lex[block].fields.clone();
            if self.find_item_in_list(item, &fields)?.is_some() {
                continue;
            }
            let number = i as u32 + 1;
            match self.aggregate_check_distinct(item, block, &fields)? {
                Distinct::Fine => {}
                Distinct::Column(item) => {
                    let name = item_full_name(self.items, item);
                    let args = [number.into(), name.as_slice().into(), "DISTINCT".into()];
                    return Err(self.thd.my_error(ER_FIELD_IN_ORDER_NOT_SELECT, &args));
                }
                Distinct::Aggregate => {
                    let args = [number.into(), "DISTINCT".into()];
                    return Err(self.thd.my_error(ER_AGGREGATE_IN_ORDER_NOT_SELECT, &args));
                }
            }
        }
        Ok(())
    }

    /// `aggregate_check_distinct` of an item and all it stands on.
    fn aggregate_check_distinct(
        &mut self,
        item: ItemId,
        block: QueryBlockId,
        fields: &[ItemId],
    ) -> Result<Distinct, Reported> {
        match &self.items[item].kind {
            ItemKind::Sum(sum) if sum.aggr_query_block == Some(block) => return Ok(Distinct::Aggregate),
            ItemKind::Func(f) if f.imp.functype() == Functype::AnyValue => return Ok(Distinct::Fine),
            ItemKind::Field(_) | ItemKind::Ref(_) => match self.local_column(item, block) {
                Some(false) => return Ok(Distinct::Fine),
                Some(true) => {
                    return Ok(match self.find_item_in_list(item, fields)? {
                        Some(_) => Distinct::Fine,
                        None => Distinct::Column(item),
                    });
                }
                None => {}
            },
            _ => {}
        }
        for part in self.lex.parts(self.items, item) {
            match self.aggregate_check_distinct(part, block, fields)? {
                Distinct::Fine => {}
                failed => return Ok(failed),
            }
        }
        Ok(Distinct::Fine)
    }

    /// `Item::local_column`: whether it is a column of this query block. `None`: what it stands on has to be asked.
    fn local_column(&self, item: ItemId, block: QueryBlockId) -> Option<bool> {
        let ident = match &self.items[item].kind {
            ItemKind::Field(f) => &f.ident,
            ItemKind::Ref(r) if r.ident.alias_of_expr || matches!(r.kind, RefKind::View { .. }) => &r.ident,
            ItemKind::Ref(_) => return None,
            _ => return Some(false),
        };
        let context = &self.lex.contexts[ident.context as usize];
        Some(!ident.alias_of_expr && ident.depended_from.or(context.query_block) == Some(block))
    }

    fn is_local_column(&self, item: ItemId, block: QueryBlockId) -> bool {
        self.local_column(item, block) == Some(true)
    }

    /// `is_inner_table_of_outer_join`
    fn is_inner_table_of_outer_join(&self, table: TableId) -> bool {
        let t = &self.lex[table];
        t.outer_join || t.embedding.is_some_and(|nest| self.is_inner_table_of_outer_join(nest))
    }

    /// The table and field of a column.
    fn field_place(&self, item: ItemId) -> Option<(TableId, u16)> {
        match &self.items[self.items.real_item(item)].kind {
            ItemKind::Field(f) => Some((f.table?, f.field_index)),
            _ => None,
        }
    }
}

/// What the check of DISTINCT found.
enum Distinct {
    Fine,
    Column(ItemId),
    Aggregate,
}

impl GroupCheck {
    fn new(select: QueryBlockId, table: Option<TableId>) -> GroupCheck {
        GroupCheck {
            select,
            table,
            search_in_underlying: false,
            non_null_in_source: false,
            group_in_fd: if table.is_some() { 0 } else { ALL },
            fd: Vec::new(),
            whole_tables_fd: 0,
            recheck_nullable_keys: 0,
            not_null: Vec::new(),
            mat_tables: Vec::new(),
            failed_ident: None,
        }
    }

    /// `check_query`
    fn check_query(&mut self, q: &mut Resolver) -> Result<(), Reported> {
        let block = &q.lex[self.select];
        let visible = block.fields.iter().filter(|&&i| !q.items[i].base.hidden);
        let mut list: Vec<_> = visible.zip(1..).map(|(&i, n)| (i, n, "SELECT list")).collect();
        let in_select_list = list.len();
        let ordered = block.order_list.iter().zip(1..).filter(|(o, _)| !o.in_field_list);
        list.extend(ordered.map(|(o, n)| (q.items.slot(o.item), n, "ORDER BY clause")));
        list.extend(block.having_cond.map(|i| (i, 1, "HAVING clause")));
        list.extend(block.qualify_cond.map(|i| (i, 1, "QUALIFY clause")));
        for (i, (item, number, place)) in list.into_iter().enumerate() {
            if self.check_expression(q, item, i < in_select_list)? {
                return Err(self.report(q, number, place));
            }
        }
        for i in 0..q.lex[self.select].windows.len() {
            let window = &q.lex.windows[q.lex[self.select].windows[i] as usize];
            let name = window.name.clone().unwrap_or_else(|| b"<unnamed window>"[..].into());
            for list in [window.partition_by.clone(), window.order_by.clone()] {
                for (order, number) in list.iter().zip(1..) {
                    if self.check_expression(q, q.items.slot(order.item), false)? {
                        let name = String::from_utf8_lossy(&name);
                        let place = format!("PARTITION BY or ORDER BY clause of window '{name}'");
                        return Err(self.report(q, number, &place));
                    }
                }
            }
        }
        Ok(())
    }

    fn report(&self, q: &mut Resolver, number: u32, place: &str) -> Reported {
        let (code, text) = match q.lex[self.select].is_explicitly_grouped() {
            true => (ER_WRONG_FIELD_WITH_GROUP, ER_WRONG_FIELD_WITH_GROUP_V2),
            false => (ER_MIX_OF_GROUP_FUNC_AND_FIELDS, ER_MIX_OF_GROUP_FUNC_AND_FIELDS_V2),
        };
        let failed = self.failed_ident.expect("a column was refused");
        let name = item_full_name(q.items, failed);
        let args = [number.into(), place.into(), name.as_slice().into()];
        let text = session::message(text, q.thd.message_language, &args);
        q.thd.my_message(code, text)
    }

    /// `check_expression`: `true` if it is refused.
    fn check_expression(&mut self, q: &mut Resolver, item: ItemId, in_select_list: bool) -> Result<bool, Reported> {
        if !in_select_list {
            let fields = q.lex[self.select].fields.clone();
            if q.find_item_in_list(item, &fields)?.is_some() {
                return Ok(false);
            }
        }
        let expr = match &q.items[item].kind {
            ItemKind::Func(f) if f.imp.functype() == Functype::RollupGroupItem => f.args[0],
            _ => item,
        };
        Ok(!self.is_group_expression(q, expr) && self.check(q, expr, Check::Group))
    }

    fn group_list<'a>(&self, q: &'a Resolver) -> &'a [Order] {
        &q.lex[self.select].group_list
    }

    fn is_group_expression(&self, q: &Resolver, item: ItemId) -> bool {
        let mut group = self.group_list(q).iter();
        group.any(|g| q.items.eq(q.items.slot(g.item), item))
    }

    /// `Item::walk` with one of the checks: `true` if a column is refused.
    fn check(&mut self, q: &Resolver, item: ItemId, check: Check) -> bool {
        match &q.items[item].kind {
            ItemKind::Sum(sum) if check == Check::Group && sum.aggr_query_block == Some(self.select) => {
                return !self.is_fd_on_source(q, item);
            }
            ItemKind::Func(f) if check == Check::Group && f.imp.functype() == Functype::AnyValue => return false,
            ItemKind::Field(_) | ItemKind::Ref(_) => match q.local_column(item, self.select) {
                Some(false) => return false,
                Some(true) => return self.check_ident(q, item, check),
                None => {}
            },
            _ => {}
        }
        let mut parts = q.lex.parts(q.items, item).into_iter();
        parts.any(|part| self.check(q, part, check))
    }

    /// `do_ident_check` of a column of this query block.
    fn check_ident(&mut self, q: &Resolver, item: ItemId, check: Check) -> bool {
        match check {
            Check::Group => {
                // What was a scalar subquery has one row for each row, and cannot be refused.
                let place = match &q.items[item].kind {
                    ItemKind::Field(f) => f.table,
                    _ => None,
                };
                if place.is_some_and(|t| q.lex[t].was_scalar_subquery) || self.is_fd_on_source(q, item) {
                    return false;
                }
                if self.table.is_none() {
                    self.failed_ident = Some(item);
                }
                true
            }
            Check::StrongSideColumn(strong) => {
                q.used_tables_for_level(item, self.select) & strong != 0 && !self.is_in_fd(q, item)
            }
            Check::Column => !self.is_in_fd(q, item),
        }
    }

    /// `is_fd_on_source`: looks for more and more that the source determines, until the item is among it or nothing new is found.
    fn is_fd_on_source(&mut self, q: &Resolver, item: ItemId) -> bool {
        if self.is_in_fd(q, item) {
            return true;
        }
        if self.table.is_none() && self.fd.is_empty() {
            if self.is_group_expression(q, item) {
                return true;
            }
            for g in self.group_list(q) {
                let expr = q.items.slot(g.item);
                self.add_to_fd(q, expr, q.is_local_column(expr, self.select), true);
            }
        }
        if q.lex[self.select].is_non_primitive_grouped() {
            return false;
        }
        let mut tested_for_keys = self.whole_tables_fd;
        self.recheck_nullable_keys = 0;
        loop {
            let last_whole_tables = self.whole_tables_fd;
            self.find_whole_tables(q, &mut tested_for_keys);
            if last_whole_tables != self.whole_tables_fd && self.is_in_fd(q, item) {
                return true;
            }
            let last_fd = self.fd.len();
            let block = &q.lex[self.select];
            self.find_fd_in_joined_table(q, &block.table_nest);
            if let Some(cond) = block.where_cond {
                self.find_fd_in_cond(q, cond, 0, false);
            }
            let mut new_fds = std::mem::take(&mut self.recheck_nullable_keys);
            for &column in &self.fd[last_fd..] {
                new_fds |= q.items[column].base.used_tables;
            }
            new_fds &= !PSEUDO_TABLE_BITS;
            if new_fds != 0 {
                if self.is_in_fd(q, item) {
                    return true;
                }
                tested_for_keys &= !new_fds;
            } else {
                if self.search_in_underlying {
                    return false;
                }
                self.search_in_underlying = true;
                if self.is_in_fd(q, item) {
                    return true;
                }
            }
        }
    }

    /// The part of `is_fd_on_source` about unique keys: one whose columns are all determined determines the whole row.
    fn find_whole_tables(&mut self, q: &Resolver, tested: &mut TableMap) {
        let mut j = 0;
        while j < self.fd.len() {
            let place = q.field_place(self.fd[j]);
            j += 1;
            let Some((table, _)) = place else { continue };
            let map = q.lex[table].map;
            if *tested & map != 0 {
                continue;
            }
            *tested |= map;
            let determined = |field: u16| {
                let nullable = q.table(table).share.fields[field as usize].is_nullable();
                self.fd
                    .iter()
                    .any(|&c| q.field_place(c) == Some((table, field)) && (!nullable || self.is_marked_not_null(q, c)))
            };
            let mut keys = q.table(table).share.keys.iter();
            if keys.any(|key| {
                let parts = &key.key_part[..key.user_defined_key_parts as usize];
                key.flags & handler::HA_NOSAME != 0
                    && parts
                        .iter()
                        .all(|p| p.prefix_field.is_none() && determined(p.field_index))
            }) {
                self.add_table_to_fd(q, map);
            }
        }
    }

    fn is_marked_not_null(&self, q: &Resolver, item: ItemId) -> bool {
        self.not_null.contains(&item) || self.not_null.contains(&q.items.real_item(item))
    }

    /// `add_to_fd(table_map)`
    fn add_table_to_fd(&mut self, q: &Resolver, map: TableMap) {
        self.whole_tables_fd |= map;
        self.find_group_in_fd(q, None);
    }

    /// `add_to_fd(Item *, bool, bool)`
    fn add_to_fd(&mut self, q: &Resolver, item: ItemId, local_column: bool, add_to_mat_table: bool) {
        self.find_group_in_fd(q, Some(item));
        if !local_column {
            return;
        }
        self.fd.push(item);
        if add_to_mat_table
            && let Some((table, field_index)) = q.field_place(item)
            && Self::is_materialized(&q.lex[table])
        {
            self.add_to_source_of_mat_table(q, table, field_index);
        }
    }

    fn is_materialized(table: &TableRef) -> bool {
        table.uses_materialization() && table.table_function.is_none()
    }

    /// `find_group_in_fd`: which expressions of GROUP BY are determined now, `item` being one more that is.
    fn find_group_in_fd(&mut self, q: &Resolver, item: Option<ItemId>) {
        if self.group_in_fd == ALL || !q.lex[self.select].is_grouped() {
            return;
        }
        let mut missing = false;
        for (j, g) in self.group_list(q).iter().enumerate() {
            let expr = q.items.slot(g.item);
            let whole = q.items[expr].base.used_tables & !self.whole_tables_fd == 0;
            let same = || item.is_some_and(|i| q.items.eq(expr, i));
            if self.group_in_fd >> j & 1 != 0 {
                continue;
            }
            if q.is_local_column(expr, self.select) && whole || same() {
                self.group_in_fd |= 1 << j;
            } else {
                missing = true;
            }
        }
        if !missing {
            self.group_in_fd = ALL;
        }
    }

    /// `select_expression`
    fn select_expression(&self, q: &Resolver, index: u16) -> ItemId {
        let mut visible = q.lex[self.select].fields.iter().filter(|&&i| !q.items[i].base.hidden);
        *visible.nth(index as usize).expect("the table has a column for it")
    }

    /// The query of a derived table, unless it is a set operation.
    fn query_of(q: &Resolver, table: TableId) -> (QueryBlockId, bool) {
        let expression = q.lex[table].derived.expect("a materialized table has a query");
        (q.lex[expression].query_blocks[0], q.lex.is_simple(expression))
    }

    /// `add_to_source_of_mat_table`: a column of a derived table is determined, so what it is computed from is in the query of that table.
    fn add_to_source_of_mat_table(&mut self, q: &Resolver, table: TableId, field_index: u16) {
        let (block, simple) = Self::query_of(q, table);
        if !simple || q.lex[block].is_non_primitive_grouped() {
            return;
        }
        let known = self.mat_tables.iter().position(|m| m.select == block);
        let place = known.unwrap_or_else(|| {
            self.mat_tables.push(GroupCheck::new(block, Some(table)));
            self.mat_tables.len() - 1
        });
        let inner = &mut self.mat_tables[place];
        let under = inner.select_expression(q, field_index);
        if !q.items[under].base.nullable {
            inner.non_null_in_source = true;
        }
        inner.add_to_fd(q, under, q.is_local_column(under, block), true);
        if inner.group_in_fd == ALL && self.is_usable(q, place) {
            self.add_table_to_fd(q, q.lex[table].map);
        }
    }

    /// Whether rows that an outer join adds cannot be taken for rows of this derived table.
    fn is_usable(&self, q: &Resolver, place: usize) -> bool {
        let inner = &self.mat_tables[place];
        let map = q.lex[inner.table.expect("it is a child")].map;
        map & q.lex[self.select].outer_join == 0 || inner.non_null_in_source
    }

    /// `is_in_fd`
    fn is_in_fd(&mut self, q: &Resolver, item: ItemId) -> bool {
        match &q.items[item].kind {
            ItemKind::Sum(sum) if sum.window.is_none() => return self.group_in_fd == ALL,
            _ => {}
        }
        debug_assert!(q.is_local_column(item, self.select));
        q.used_tables_for_level(item, self.select) & !self.whole_tables_fd == 0
            || self.get_fd_equal(q, item).is_some()
            || self.search_in_underlying && self.is_in_fd_of_underlying(q, item)
    }

    /// `get_fd_equal`
    fn get_fd_equal(&self, q: &Resolver, item: ItemId) -> Option<ItemId> {
        let mut fd = self.fd.iter().copied();
        fd.find(|&column| {
            let real = q.items.real_item(column);
            q.items.eq(column, item) || real != column && q.items.eq(real, item)
        })
    }

    /// `is_in_fd_of_underlying`: a column of a view, of a derived table or a generated one, by the expression it is computed with.
    fn is_in_fd_of_underlying(&mut self, q: &Resolver, item: ItemId) -> bool {
        match &q.items[item].kind {
            ItemKind::Ref(r) => {
                let RefKind::View { first_inner_table, .. } = r.kind else {
                    unreachable!("only that kind of reference is a column");
                };
                if q.items[item].base.used_tables & RAND_TABLE_BIT != 0 {
                    return false;
                }
                let real = q.items.real_item(item);
                let used = q.used_tables_for_level(item, self.select);
                if (first_inner_table.is_none() || used & q.items[real].base.not_null_tables != 0)
                    && !self.check(q, real, Check::Column)
                {
                    self.add_to_fd(q, item, true, true);
                    return true;
                }
            }
            ItemKind::Field(f) => {
                let table = f.table.expect("it is resolved");
                if Self::is_materialized(&q.lex[table]) {
                    let (block, _) = Self::query_of(q, table);
                    let Some(place) = self.mat_tables.iter().position(|m| m.select == block) else {
                        return false;
                    };
                    let under = self.mat_tables[place].select_expression(q, f.field_index);
                    if q.items[under].base.used_tables & RAND_TABLE_BIT == 0
                        && self.is_usable(q, place)
                        && !self.mat_tables[place].check(q, under, Check::Group)
                    {
                        self.add_to_fd(q, item, true, false);
                        return true;
                    }
                } else if let Some(generator) = &q.table(table).share.fields[f.field_index as usize].gcol_info
                    // shortcut: the expression has no items here, so it is not known whether it is NULL when its columns are; matters for
                    // tables on the inner side of an outer join.
                    && !q.is_inner_table_of_outer_join(table)
                    && self.is_computed_from_fd(q, table, generator)
                {
                    self.add_to_fd(q, item, true, true);
                    return true;
                }
            }
            _ => unreachable!("only columns come here"),
        }
        false
    }

    /// Whether each column in the expression of a generated one is known, or computed from such columns itself.
    fn is_computed_from_fd(&self, q: &Resolver, table: TableId, generator: &handler::ValueGenerator) -> bool {
        generator.named_columns.iter().all(|column| {
            let place = Some((table, column as u16));
            let of_column = &q.table(table).share.fields[column as usize].gcol_info;
            self.fd.iter().any(|&c| q.field_place(c) == place)
                || (of_column.as_ref()).is_some_and(|g| self.is_computed_from_fd(q, table, g))
        })
    }

    /// `find_fd_in_joined_table`
    fn find_fd_in_joined_table(&mut self, q: &Resolver, nest: &[TableId]) {
        for &t in nest {
            let table = &q.lex[t];
            if table.is_sj_or_aj_nest {
                continue;
            }
            let used_tables = match &table.nested_join {
                Some(inner) => {
                    self.find_fd_in_joined_table(q, &inner.tables);
                    inner.used_tables
                }
                None => table.map,
            };
            if let Some(cond) = table.join_cond {
                let weak_side_upwards = table.embedding.is_some_and(|e| q.is_inner_table_of_outer_join(e));
                self.find_fd_in_cond(q, cond, used_tables, weak_side_upwards);
            }
        }
    }

    /// `find_fd_in_cond`
    fn find_fd_in_cond(&mut self, q: &Resolver, cond: ItemId, weak_tables: TableMap, weak_side_upwards: bool) {
        match &q.items[cond].kind {
            ItemKind::Cond(ItemCond { is_and: false, .. }) => {}
            ItemKind::Cond(ItemCond { list, .. }) => {
                for &item in list {
                    self.analyze_conjunct(q, cond, item, weak_tables, weak_side_upwards);
                }
            }
            _ => self.analyze_conjunct(q, cond, cond, weak_tables, weak_side_upwards),
        }
    }

    /// `analyze_conjunct`
    fn analyze_conjunct(&mut self, q: &Resolver, cond: ItemId, conjunct: ItemId, weak: TableMap, weak_upwards: bool) {
        let ItemKind::Func(func) = &q.items[conjunct].kind else {
            return;
        };
        let mut func = func;
        if func.imp.functype() == Functype::Eq {
            let (left, right) = (func.args[0], func.args[1]);
            match (&q.items[left].kind, &q.items[right].kind) {
                (ItemKind::Row(l), ItemKind::Row(r)) => {
                    for (&l, &r) in l.iter().zip(r).rev() {
                        self.analyze_scalar_eq(q, cond, l, r, weak, weak_upwards);
                    }
                }
                _ => self.analyze_scalar_eq(q, cond, left, right, weak, weak_upwards),
            }
        }
        let not_null_tables = q.items[conjunct].base.not_null_tables;
        if not_null_tables == 0 {
            return;
        }
        if matches!(func.imp.functype(), Functype::Not | Functype::Istruth) {
            let ItemKind::Func(inner) = &q.items[func.args[0]].kind else {
                return;
            };
            func = inner;
        }
        for &arg in &func.args {
            let used_tables = q.items[arg].base.used_tables;
            if used_tables & not_null_tables == 0
                || weak != 0 && used_tables & weak == 0
                || !q.is_local_column(arg, self.select)
            {
                continue;
            }
            let Some(column) = self.get_fd_equal(q, arg) else {
                continue;
            };
            if !self.not_null.contains(&column) {
                self.not_null.extend([column, q.items.real_item(column)]);
                self.recheck_nullable_keys |= used_tables;
            }
        }
    }

    /// `analyze_scalar_eq`: of two equal things one determines the other.
    fn analyze_scalar_eq(
        &mut self,
        q: &Resolver,
        cond: ItemId,
        mut left: ItemId,
        mut right: ItemId,
        weak: TableMap,
        weak_side_upwards: bool,
    ) {
        let tables = |item: ItemId| q.items[item].base.used_tables;
        let mut may_be_added = |item: ItemId| {
            q.is_local_column(item, self.select) && (weak == 0 || weak & tables(item) != 0) && !self.is_in_fd(q, item)
        };
        if !may_be_added(right) {
            if !may_be_added(left) {
                return;
            }
            std::mem::swap(&mut left, &mut right);
        }
        let left_is_column = q.is_local_column(left, self.select);
        if left_is_column && weak & tables(left) != 0 && self.is_in_fd(q, left) {
            self.add_to_fd(q, right, true, true);
            return;
        }
        let strong = !weak & !PSEUDO_TABLE_BITS;
        let base = &q.items[left].base;
        if left_is_column && strong & tables(left) != 0 && self.is_in_fd(q, left)
            || base.const_item()
            || base.used_tables & OUTER_REF_TABLE_BIT != 0
        {
            if weak != 0 {
                let whole = &q.items[cond].base;
                if whole.used_tables & RAND_TABLE_BIT != 0
                    || weak_side_upwards && strong & whole.not_null_tables == 0
                    || self.check(q, cond, Check::StrongSideColumn(strong))
                {
                    return;
                }
            }
            self.add_to_fd(q, right, true, true);
        }
    }
}
