// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_optimizer.cc (optimize_distinct_group_order, test_skip_sort, remove_const and what they call),
// sql/sql_select.cc (test_if_cheaper_ordering, test_if_subpart).

//! GROUP BY, ORDER BY and DISTINCT: what of them is not needed, and whether an index gives the order.

use super::Conditions;
use super::{Optimizer, OrderedIndexUsage};
use crate::filtering_effect::{COND_FILTER_STALE, COND_FILTER_STALE_NO_CONST};
use crate::opt_costmodel::TableCosts;
use crate::opt_explain::{used_index, used_key_parts};
use crate::optimizer_switch::*;
use crate::range_optimizer::{RangeRequest, RangeResult};
use crate::sql_opt_exec_shared::*;
use crate::{AccessPath, AccessPathKind, Order, OrderDirection};
use handler::*;
use item::*;
use session::Reported;
use session::query_options::*;

/// Which list is meant: MySQL compares the pointers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Which {
    Order,
    Group,
}

/// `test_if_order_by_key`: the direction in which the index gives the order (0: it does not) and how many of its parts take part.
pub(crate) struct KeyOrder {
    pub direction: i32,
    pub used_key_parts: u32,
    pub skip_quick: bool,
}

/// `test_if_cheaper_ordering`
struct Cheaper {
    key: u32,
    direction: i32,
    select_limit: u64,
    used_key_parts: u32,
}

impl Optimizer<'_, '_> {
    fn list(&self, which: Which) -> &Vec<Order> {
        match which {
            Which::Order => &self.j.order,
            Which::Group => &self.j.group_list,
        }
    }

    /// `optimize_distinct_group_order`
    pub(crate) fn optimize_distinct_group_order(&mut self) -> Result<(), Reported> {
        let order = std::mem::take(&mut self.j.order);
        let had_order = !order.is_empty();
        let (order, simple) = self.remove_const(order, !self.j.rollup, false)?;
        (self.j.order, self.j.simple_order) = (order, simple);
        if self.j.order.is_empty() && had_order {
            self.j.skip_sort_order = true;
        }
        let single = self.j.plan_is_single_table();
        let tab = self.j.best_ref.get(self.j.const_tables).copied();
        let sums = self.j.tmp_table_param.sum_func_count;
        let has_groups = !self.j.group_list.is_empty() || self.j.select_distinct;
        if let Some(tab) =
            tab.filter(|&tab| single && has_groups && sums == 0 && self.j.tabs[tab].group_scan().is_none())
        {
            let of = |o: &Self, ids: Vec<ItemId>| {
                let real = ids.into_iter().map(|i| o.r.items.real_item(i));
                let fields = real.filter(|&i| matches!(o.kind(i), ItemKind::Field(_)));
                fields.map(|i| o.field_pos(i)).collect::<Vec<_>>()
            };
            let group = self.j.group_list.iter().map(|g| self.order_item(g)).collect();
            if !self.j.group_list.is_empty() && !self.j.rollup && self.contains_unique_index(tab, &of(self, group)) {
                self.j.group_list.clear();
                self.j.grouped = false;
            }
            let visible = self.j.fields.iter().copied();
            let visible = visible.filter(|&i| !self.r.items[i].base.hidden).collect();
            if self.j.select_distinct && self.contains_unique_index(tab, &of(self, visible)) {
                self.j.select_distinct = false;
            }
        }
        if let Some(tab) = tab.filter(|_| {
            self.j.group_list.is_empty()
                && !self.j.rollup
                && self.r.lex[self.block].windows.is_empty()
                && sums == 0
                && self.j.select_distinct
                && (single || self.r.lex[self.block].original_tables_map == 1)
        }) {
            let (mut order_idx, mut group_idx) = (None, None);
            let limit = self.j.select_limit;
            if !self.j.order.is_empty() {
                let keys = self.r.lex[self.j.tabs[tab].table()].keys_in_use_for_order_by;
                (self.j.skip_sort_order, order_idx) =
                    self.test_if_skip_sort_order(tab, Which::Order, limit, true, keys)?;
            }
            let (group, all_order_fields_used) = self.create_order_from_distinct(true);
            if !group.is_empty() {
                self.j.group_list = group;
                self.j.group_is_distinct = true;
                let mut skip_group = false;
                if self.j.skip_sort_order {
                    let keys = self.r.lex[self.j.tabs[tab].table()].keys_in_use_for_group_by;
                    (skip_group, group_idx) = self.test_if_skip_sort_order(tab, Which::Group, limit, true, keys)?;
                }
                if group_idx.is_some() && order_idx.is_some() && group_idx != order_idx {
                    self.j.skip_sort_order = false;
                }
                let has_order = !self.j.order.is_empty();
                if skip_group && all_order_fields_used || limit == HA_POS_ERROR || has_order && !self.j.skip_sort_order
                {
                    self.j.select_distinct = false;
                    if !has_order {
                        for g in &mut self.j.group_list {
                            g.direction = OrderDirection::NotRelevant;
                        }
                    }
                    if all_order_fields_used && self.j.skip_sort_order && has_order {
                        self.j.tmp_table_param.allow_group_via_temp_table = false;
                    }
                    self.j.grouped = true;
                } else {
                    self.j.group_list.clear();
                    self.j.group_is_distinct = false;
                }
            }
        }
        self.j.simple_group = false;
        let had_group = !self.j.group_list.is_empty();
        let group = std::mem::take(&mut self.j.group_list);
        let (group, simple) = self.remove_const(group, !self.j.rollup, true)?;
        (self.j.group_list, self.j.simple_group) = (group, simple);
        if had_group && self.j.group_list.is_empty() {
            self.j.select_distinct = false;
        }
        if self.j.group_list.is_empty() && self.j.grouped {
            self.j.order.clear();
            self.j.simple_order = true;
            self.j.select_distinct = false;
            self.j.group_optimized_away = true;
        }
        self.calc_group_buffer();
        if !self.j.rollup && !self.j.windows_sort && self.order_is_subpart()
            || self.j.group_list.is_empty() && self.j.tmp_table_param.sum_func_count > 0
        {
            self.j.order.clear();
        }
        Ok(())
    }

    /// `test_if_subpart(group_list, order)`: GROUP BY begins with ORDER BY, whose directions it then takes over.
    pub(crate) fn order_is_subpart(&mut self) -> bool {
        let same = |o: &Self, (g, b): (&Order, &Order)| o.r.items.eq(o.order_item(g), o.order_item(b));
        if self.j.order.len() > self.j.group_list.len()
            || !self.j.group_list.iter().zip(&self.j.order).all(|p| same(self, p))
        {
            return false;
        }
        for (g, o) in self.j.group_list.iter_mut().zip(&self.j.order) {
            g.direction = o.direction;
        }
        true
    }

    /// `list_contains_unique_index`: the columns have all of a unique key that is never NULL.
    fn contains_unique_index(&self, tab: usize, columns: &[(TableId, u16)]) -> bool {
        let table = self.j.tabs[tab].table();
        let share = &self.r.tables[table].share;
        !self.j.tabs[tab].is_inner_table_of_outer_join()
            && share.keys.iter().enumerate().any(|(i, key)| {
                (i as u32 == share.primary_key || key.flags & HA_NOSAME != 0)
                    && key.user_parts().iter().all(|p| {
                        let field = &share.fields[p.field_index as usize];
                        !field.is_nullable() && columns.contains(&(table, p.field_index))
                    })
            })
    }

    /// `create_order_from_distinct` for GROUP BY.
    fn create_order_from_distinct(&mut self, skip_aggregates: bool) -> (Vec<Order>, bool) {
        let (order, fields) = (self.j.order.clone(), self.j.fields.clone());
        self.order_from_distinct(&order, &fields, skip_aggregates)
    }

    /// `create_order_from_distinct`: the select list as GROUP BY, in the order of `list` as far as it goes; and whether that has more.
    pub(crate) fn order_from_distinct(
        &self,
        list: &[Order],
        fields: &[ItemId],
        skip_aggregates: bool,
    ) -> (Vec<Order>, bool) {
        let mut group: Vec<Order> = list.iter().filter(|o| o.in_field_list).cloned().collect();
        let all_used = group.len() == list.len();
        let visible = fields.iter().filter(|&&f| !self.r.items[f].base.hidden);
        for (&item, &slot) in visible.zip(&self.r.lex[self.block].base_ref_items) {
            let base = &self.r.items[item].base;
            let is_known = |g: &Order| {
                let of_group = self.r.items.slot(g.item);
                of_group == item || self.r.items.eq(of_group, item)
            };
            if base.const_item() || skip_aggregates && base.has(PROP_AGGREGATION) || group.iter().any(is_known) {
                continue;
            }
            group.push(Order {
                item: slot,
                item_initial: item,
                direction: OrderDirection::Asc,
                in_field_list: true,
                used_alias: None,
                is_explicit: false,
                depend_map: 0,
                rollup_item: None,
            });
        }
        (group, all_used)
    }

    /// `remove_const`: without expressions that have one value for all rows, or for all with the same values of those before. Tells, too,
    /// whether the rest can be sorted by before other tables are read (`simple_order`).
    pub(crate) fn remove_const(
        &mut self,
        list: Vec<Order>,
        change: bool,
        group_by: bool,
    ) -> Result<(Vec<Order>, bool), Reported> {
        if self.j.plan_is_const() {
            return Ok((if change { Vec::new() } else { list }, true));
        }
        let first_tab = self.j.best_ref[self.j.const_tables];
        let first_table = self.map_of(first_tab);
        let not_const = !self.j.const_table_map;
        let mut simple =
            self.join_cond(first_tab).is_none() && !(group_by && !self.r.lex[self.block].windows.is_empty());
        // The rows that a rollup adds to those of an outer join.
        let outer_rollup = self.j.primary_tables > 1 && self.j.rollup && self.r.lex[self.block].outer_join != 0;
        let mut list = list;
        // `update_depend_map`
        for order in &mut list {
            let item = self.r.items.slot(order.item);
            self.r.items.update_used_tables(item);
            let base = &self.r.items[item].base;
            let used = base.used_tables & !INNER_TABLE_BIT;
            order.depend_map = used;
            if used & (OUTER_REF_TABLE_BIT | RAND_TABLE_BIT) == 0 && !base.has(PROP_AGGREGATION) {
                order.depend_map |= self.depends_through(used);
            }
        }
        let mut kept: Vec<Order> = Vec::new();
        for order in list.iter() {
            let item = self.order_item(order);
            let base = &self.r.items[item].base;
            let used = base.used_tables;
            let is_same = |o: &Order| {
                let (a, b) = (self.order_item(o), item);
                self.r.items.eq(self.r.items.real_item(a), self.r.items.real_item(b))
            };
            if base.has(PROP_AGGREGATION | PROP_WINDOW_FUNCTION) || outer_rollup {
                simple = false;
            } else if used & not_const == 0 && self.evaluate_during_optimization(item) || kept.iter().any(is_same) {
                continue;
            } else if order.in_field_list && base.has(PROP_SUBQUERY)
                || used & (RAND_TABLE_BIT | OUTER_REF_TABLE_BIT) != 0
            {
                simple = false;
            } else {
                if self
                    .j
                    .where_cond
                    .is_some_and(|c| self.check_field_is_const(c, item, &mut None))
                {
                    continue;
                }
                let others = used & (not_const ^ first_table);
                if others != 0 {
                    if used & first_table == 0 && self.only_eq_ref_tables(&list, others) {
                        continue;
                    }
                    simple = false;
                }
            }
            kept.push(order.clone());
        }
        if kept.is_empty() {
            simple = true;
        }
        Ok((if change { kept } else { list }, simple))
    }

    /// `only_eq_ref_tables`, `eq_ref_table`: each of these tables has one row for the values of the expressions in the list.
    fn only_eq_ref_tables(&self, list: &[Order], tables: TableMap) -> bool {
        let tables = tables & !PSEUDO_TABLE_BITS;
        (0..self.j.map2table.len()).filter(|t| tables >> t & 1 != 0).all(|t| {
            let tab = self.j.map2table[t];
            let t = &self.j.tabs[tab];
            if t.join_type == JoinType::Const && t.first_inner.is_none() {
                return true;
            }
            if t.join_type != JoinType::EqRef || self.r.lex[t.table()].nullable {
                return false;
            }
            let map = self.map_of(tab);
            let mut used = vec![false; list.len()];
            for &item in &t.lookup.items {
                if self.r.items[item].base.const_item() {
                    continue;
                }
                let of_item = |o: &Order| self.r.items.eq(item, self.order_item(o));
                if let Some(at) = list.iter().position(of_item) {
                    used[at] = true;
                } else if !self.only_eq_ref_tables(list, self.r.items[item].base.used_tables) {
                    return false;
                }
            }
            // An expression with this table that stands before those that determine its row.
            let last = used.iter().rposition(|&u| u).unwrap_or(0);
            (0..last).all(|i| used[i] || list[i].depend_map & map == 0)
        })
    }

    /// `test_if_order_by_key`
    pub(crate) fn test_if_order_by_key(&self, list: &[Order], tab: usize, idx: u32) -> KeyOrder {
        let none = KeyOrder {
            direction: 0,
            used_key_parts: 0,
            skip_quick: false,
        };
        let table = self.j.tabs[tab].table();
        let open = &self.r.tables[table];
        let share = &open.share;
        let const_parts = |k: u32| self.j.tabs[tab].const_key_parts.get(k as usize).copied().unwrap_or(0);
        let mut key = idx;
        let mut on_pk_suffix = false;
        let (mut at, mut reverse, mut mixed) = (0, 0, false);
        let parts = |k: u32| share.keys[k as usize].user_parts();
        let first_reverse = parts(idx)[0].is_reverse();
        // `is_prefix_index`
        let has_prefix = || {
            let mut fields = parts(idx).iter().map(|p| &share.fields[p.field_index as usize]);
            fields.any(|f| f.part_of_prefixkey != 0)
        };
        // Parts with one value for all rows need not be in the list.
        let skip_const = |k: u32, mut at: usize, field: u16| {
            while at < parts(k).len() && const_parts(k) >> at & 1 != 0 && parts(k)[at].field_index != field {
                at += 1;
            }
            at
        };
        for order in list {
            let item = self.r.items.real_item(self.order_item(order));
            if !matches!(self.kind(item), ItemKind::Field(_)) {
                return none;
            }
            let (of, field) = self.field_pos(item);
            // A column of another table ends the search.
            let field = if of == table { field } else { u16::MAX };
            at = skip_const(key, at, field);
            // The parts of a partitioned table are merged by the whole key, of which only a beginning is known here.
            if open.part_info.is_some() && (at != 0 || on_pk_suffix) && at != parts(key).len() && has_prefix() {
                return none;
            }
            if at == parts(key).len() {
                let primary = share.primary_key;
                let has_suffix = open.state.cached_table_flags & HA_PRIMARY_KEY_IN_READ_INDEX != 0;
                if on_pk_suffix || !has_suffix || primary == MAX_KEY || primary == idx {
                    return none;
                }
                on_pk_suffix = true;
                key = primary;
                at = skip_const(key, 0, field);
                if at == parts(key).len() && reverse == 0 {
                    return KeyOrder { direction: 1, ..none };
                }
                if at == parts(key).len() {
                    return none;
                }
            }
            let part = &parts(key)[at];
            if part.field_index != field || share.fields[field as usize].part_of_sortkey >> idx & 1 == 0 {
                return none;
            }
            if order.direction != OrderDirection::NotRelevant {
                let of_part = if part.is_reverse() {
                    OrderDirection::Desc
                } else {
                    OrderDirection::Asc
                };
                let direction = if order.direction == of_part { 1 } else { -1 };
                if reverse != 0 && direction != reverse {
                    return none;
                }
                reverse = direction;
            }
            mixed |= first_reverse != part.is_reverse();
            at += 1;
        }
        let skip_quick = mixed && reverse < 0;
        if reverse == 0 {
            reverse = 1;
        }
        let can_go_back = |k: u32, used: usize| {
            open.file.index_flags(share, k, (used as u32).saturating_sub(1), true) & HA_READ_PREV != 0
        };
        let mut used = at;
        if on_pk_suffix {
            used += parts(idx).len();
            if reverse == -1 && !(can_go_back(idx, parts(idx).len()) && can_go_back(share.primary_key, at)) {
                reverse = 0;
            }
        } else if reverse == -1 && !can_go_back(idx, at) {
            reverse = 0;
        }
        KeyOrder {
            direction: reverse,
            used_key_parts: used as u32,
            skip_quick,
        }
    }

    /// `test_if_subkey`: another key that begins as the one a table is looked up by, and has the order.
    fn test_if_subkey(&self, list: &[Order], tab: usize, key: u32, key_parts: u32, usable: u64) -> Option<u32> {
        let table = self.j.tabs[tab].table();
        let keys = &self.r.tables[table].share.keys;
        let wanted = &keys[key as usize].key_part[..key_parts as usize];
        let fits = |k: &u32| {
            let info = &keys[*k as usize];
            usable >> k & 1 != 0
                && info.user_parts().len() >= wanted.len()
                && info
                    .key_part
                    .iter()
                    .zip(wanted)
                    .all(|(a, b)| a.field_index == b.field_index)
                && !self.is_ref_or_null_optimized(tab, *k)
                && {
                    let order = self.test_if_order_by_key(list, tab, *k);
                    order.direction != 0 && !order.skip_quick
                }
        };
        (0..keys.len() as u32)
            .filter(fits)
            .min_by_key(|&k| keys[k as usize].key_length)
    }

    fn is_ref_or_null_optimized(&self, tab: usize, key: u32) -> bool {
        self.j.tabs[tab].keyuse.is_some_and(|first| {
            self.uses_of(first).any(|i| {
                let u = &self.j.keyuses[i];
                u.key == key
                    && u.used_tables & !self.j.const_table_map == 0
                    && u.optimize & KEY_OPTIMIZE_REF_OR_NULL != 0
            })
        })
    }

    /// `test_if_skip_sort_order`: whether the rows of the table come in the order of the list, if need be by another index (`no_changes`: only
    /// tell). Gives the index as well.
    pub(crate) fn test_if_skip_sort_order(
        &mut self,
        tab: usize,
        which: Which,
        select_limit: u64,
        no_changes: bool,
        keys: u64,
    ) -> Result<(bool, Option<u32>), Reported> {
        let join_type = self.j.tabs[tab].join_type;
        if matches!(join_type, JoinType::EqRef | JoinType::Const | JoinType::System) {
            return Ok((true, None));
        }
        let table = self.j.tabs[tab].table();
        if let Some(how) = self.skip_sort_by_ft_index(tab, select_limit) {
            return Ok(how);
        }
        let list = self.list(which).clone();
        let mut usable = keys;
        for order in &list {
            let item = self.r.items.real_item(self.order_item(order));
            usable &= match self.r.items.field_of(item) {
                Some(field) => field.part_of_sortkey,
                None => 0,
            };
            if usable == 0 {
                return Ok((false, None));
            }
        }
        let mut ref_key = None;
        let mut ref_key_parts = 0;
        match join_type {
            JoinType::RefOrNull | JoinType::Ft => return Ok((false, None)),
            JoinType::Ref => {
                ref_key = self.j.tabs[tab].lookup.key;
                ref_key_parts = self.j.tabs[tab].lookup.key_parts;
            }
            JoinType::Range | JoinType::IndexMerge if self.j.tabs[tab].use_quick != QuickType::DynamicRange => {
                // Rows from several indexes are in the order of none.
                let range = self.j.tabs[tab].range_scan.as_ref().map(|r| &r.kind);
                let Some((key, range)) = range.and_then(|r| Some((used_index(r)?, r))) else {
                    return Ok((false, None));
                };
                (ref_key, ref_key_parts) = (Some(key), used_key_parts(range));
            }
            JoinType::IndexScan => {
                let index = self.j.tabs[tab].index;
                ref_key = Some(index);
                ref_key_parts = self.r.tables[table].share.keys[index as usize].key_part.len() as u32;
            }
            _ => {}
        }
        let covering = self.r.lex[table].covering_keys;
        let order_direction = list[0].direction;
        // `tab->range_scan()`, where it is no longer `save_range_scan`.
        let mut new_range: Option<Option<Box<AccessPath>>> = None;
        let mut set_up_ref = false;
        let mut changed_key = None;
        let (mut direction, mut used_parts) = (0, 0);
        if let Some(key) = ref_key {
            if usable >> key & 1 == 0 {
                if covering >> key & 1 != 0 {
                    usable &= covering;
                }
                if let Some(new) = self.test_if_subkey(&list, tab, key, ref_key_parts, usable) {
                    if join_type == JoinType::Ref {
                        set_up_ref = true;
                    } else if !no_changes {
                        let range = self.range_of_key(tab, new, order_direction, false)?;
                        if range.is_none() {
                            return Ok((false, ref_key));
                        }
                        new_range = Some(range);
                    }
                    (ref_key, changed_key) = (Some(new), Some(new));
                }
            }
            let key = ref_key.unwrap();
            if usable >> key & 1 != 0 {
                let order = self.test_if_order_by_key(&list, tab, key);
                (direction, used_parts) = (order.direction, order.used_key_parts);
            }
        }
        let mut best_key = None;
        let mut new_limit = select_limit;
        if ref_key.is_none() || direction <= 0 {
            let hint = ref_key.filter(|_| !(direction == 0 && join_type == JoinType::IndexScan));
            let mut cheaper = None;
            // `force_index` is on for an index that is forced for the order or the groups, too.
            let is_forced = self.r.lex[table].force_index;
            let prefers = self.r.thd.optimizer_switch(OPTIMIZER_SWITCH_PREFER_ORDERING_INDEX);
            if prefers || is_forced || ref_key.is_none() {
                cheaper = self.test_if_cheaper_ordering(tab, which, &list, usable, hint, select_limit);
            }
            match cheaper {
                None if direction < 0 => {}
                None => return Ok((false, ref_key)),
                Some(c) if direction < 0 && direction == c.direction => new_limit = c.select_limit,
                Some(c) => {
                    let more_tables = self.j.primary_tables > self.j.const_tables + 1;
                    let clustered = c.key == self.r.tables[table].share.primary_key
                        && self.r.tables[table].file.primary_key_is_clustered();
                    new_limit = c.select_limit;
                    let records = self.r.tables[table].file.stats().records;
                    if !is_forced && new_limit >= records && join_type == JoinType::All && more_tables && !clustered {
                        return Ok((false, Some(c.key)));
                    }
                    let t = &mut self.j.tabs[tab];
                    let untested = t.quick.keys & !t.quick_order_tested;
                    if untested >> c.key & 1 != 0 && ref_key != Some(c.key) {
                        t.quick_order_tested |= 1 << c.key;
                        new_range = Some(self.range_of_key(tab, c.key, order_direction, true)?);
                    }
                    (best_key, changed_key, direction, set_up_ref) = (Some(c.key), Some(c.key), c.direction, false);
                    used_parts = c.used_key_parts;
                }
            }
        }
        // `check_reverse_order`
        if direction == -1
            && let Some(range) = new_range.as_ref().unwrap_or(&self.j.tabs[tab].range_scan)
        {
            let is_reverse = matches!(&range.kind, AccessPathKind::IndexRangeScan(scan) if scan.reverse);
            let is_known = used_index(&range.kind).is_some_and(|key| self.j.tabs[tab].quick.keys >> key & 1 != 0);
            if is_reverse || !is_known || !matches!(range.kind, AccessPathKind::IndexRangeScan(_)) {
                return Ok((is_reverse, best_key.or(ref_key)));
            }
        }
        if !no_changes {
            if let Some(key) = changed_key.filter(|_| set_up_ref) {
                let first = self.j.tabs[tab].keyuse.unwrap();
                let first = self.uses_of(first).find(|&i| self.j.keyuses[i].key == key).unwrap();
                self.create_ref_for_key(tab, first, self.j.tabs[tab].prefix_tables)?;
                self.j.tabs[tab].pos_mut().filter_effect = COND_FILTER_STALE;
                if let Some(range) = self.range_longer_than_ref(tab, order_direction)? {
                    (new_range, set_up_ref, best_key) = (Some(Some(range)), false, Some(key));
                }
            }
            if let Some(key) = best_key.filter(|_| !set_up_ref) {
                if covering >> key & 1 == 0 {
                    self.r.tables[table].set_keyread(false);
                }
                let t = &mut self.j.tabs[tab];
                (t.lookup.key, t.lookup.key_parts) = (None, 0);
                t.pos_mut().filter_effect = COND_FILTER_STALE;
                match &new_range {
                    Some(Some(range)) => {
                        let is_group_skip = matches!(range.kind, AccessPathKind::GroupIndexSkipScan(_));
                        let is_skip = matches!(range.kind, AccessPathKind::IndexSkipScan(_));
                        (t.join_type, t.use_quick) = (JoinType::Range, QuickType::Range);
                        if is_group_skip || is_skip {
                            self.j.tmp_table_param.precomputed_group_by = true;
                        }
                    }
                    _ => {
                        new_range = Some(None);
                        (t.index, t.join_type) = (key, JoinType::IndexScan);
                    }
                }
            }
            if let Some(range) = new_range {
                self.j.tabs[tab].range_scan = range;
            }
            if self.j.tabs[tab].range_scan.is_some() {
                if direction == -1 {
                    self.make_reverse(tab, used_parts);
                    let t = &mut self.j.tabs[tab];
                    t.join_type = JoinType::Range;
                    t.pos_mut().filter_effect = COND_FILTER_STALE;
                } else if let Some(path) = &mut self.j.tabs[tab].range_scan
                    && let AccessPathKind::IndexRangeScan(scan) = &mut path.kind
                {
                    scan.sorted = true;
                }
            }
            let records = self.stats_records(tab);
            let t = &mut self.j.tabs[tab];
            if direction == -1
                && t.range_scan.is_none()
                && (t.join_type == JoinType::IndexScan
                    || t.join_type == JoinType::Ref && t.lookup.key_parts <= used_parts)
            {
                t.reversed_access = true;
            }
            if t.join_type == JoinType::IndexScan && new_limit < records {
                let p = t.pos_mut();
                p.rows_fetched = new_limit as f64;
                p.filter_effect = COND_FILTER_STALE_NO_CONST;
            }
        }
        Ok((true, best_key.or(ref_key)))
    }

    /// `test_quick_select` of one key, for the order it has.
    fn range_of_key(
        &mut self,
        tab: usize,
        key: u32,
        direction: OrderDirection,
        force_quick_range: bool,
    ) -> Result<Option<Box<AccessPath>>, Reported> {
        let cond = self.j.tabs[tab].condition;
        let request = RangeRequest {
            tab,
            keys_to_use: 1 << key,
            prev_tables: 0,
            read_tables: 0,
            limit: match self.j.calc_found_rows {
                true => HA_POS_ERROR,
                false => self.r.lex[self.expression].select_limit_cnt,
            },
            force_quick_range,
            direction,
        };
        Ok(match self.test_quick_select(request, cond)? {
            RangeResult::Path(path) => Some(path),
            _ => None,
        })
    }

    /// `can_switch_from_ref_to_range` with `recheck_range`: a range of the key of the reference that uses more of it.
    fn range_longer_than_ref(
        &mut self,
        tab: usize,
        direction: OrderDirection,
    ) -> Result<Option<Box<AccessPath>>, Reported> {
        let t = &self.j.tabs[tab];
        let key = t.lookup.key.expect("it was just made");
        let join_cond = t.join_cond_ref.and_then(|r| self.r.lex[r].join_cond);
        let request = RangeRequest {
            tab,
            keys_to_use: 1 << key,
            prev_tables: 0,
            read_tables: 0,
            limit: HA_POS_ERROR,
            force_quick_range: false,
            direction,
        };
        let range = self.test_quick_select(request, join_cond.or(self.j.where_cond))?;
        Ok(match range {
            RangeResult::Path(path) => match &path.kind {
                AccessPathKind::IndexRangeScan(scan) if self.range_uses_more_than_ref(tab, scan) => Some(path),
                _ => None,
            },
            _ => None,
        })
    }

    /// The same for a table that is read alone: the key and its direction.
    pub(crate) fn cheaper_ordering(
        &self,
        tab: usize,
        which: Which,
        list: &[Order],
        usable: u64,
        limit: u64,
    ) -> Option<(u32, i32)> {
        let found = self.test_if_cheaper_ordering(tab, which, list, usable, None, limit)?;
        Some((found.key, found.direction))
    }

    /// `test_if_cheaper_ordering`: an index that gives the order at less cost than the access method and a sort.
    fn test_if_cheaper_ordering(
        &self,
        tab: usize,
        which: Which,
        list: &[Order],
        usable: u64,
        ref_key: Option<u32>,
        select_limit: u64,
    ) -> Option<Cheaper> {
        let t = &self.j.tabs[tab];
        let table = t.table();
        let open = &self.r.tables[table];
        let table_records = open.file.stats().records;
        let rows = table_records as f64;
        let group = which == Which::Group && self.j.grouped;
        let has_limit = select_limit != HA_POS_ERROR;
        let mut limit = select_limit;
        let read_time = t.pos().read_cost;
        let mut fanout = 1.0;
        for i in t.idx + 1..self.j.primary_tables {
            let p = self.j.tabs[self.j.best_ref[i]].pos();
            fanout *= p.rows_fetched * f64::from(p.filter_effect);
            if fanout < 0.0 {
                break;
            }
        }
        // UPDATE and DELETE without a condition have not asked the range optimizer.
        let mut refkey_rows = match t.quick.condition_rows {
            0 => rows,
            known => known as f64,
        };
        if let Some(key) = ref_key.filter(|_| t.join_type == JoinType::Ref) {
            let part = t.lookup.key_parts as usize - 1;
            refkey_rows = 1.0;
            if open.has_records_per_key(key, part) {
                refkey_rows = open.records_per_key(key, part);
            }
        }
        let covering = self.r.lex[table].covering_keys;
        let forced = self.r.lex[table].force_index_order;
        let mut best: Option<(Cheaper, bool, u32, u64)> = None;
        for key in 0..open.share.keys.len() as u32 {
            if usable >> key & 1 == 0 {
                continue;
            }
            let order = self.test_if_order_by_key(list, tab, key);
            if order.direction == 0 {
                continue;
            }
            let is_covering =
                covering >> key & 1 != 0 || key == open.share.primary_key && open.file.primary_key_is_clustered();
            if !(is_covering || limit != HA_POS_ERROR || ref_key.is_none() && (group || forced)) {
                continue;
            }
            let info = &open.share.keys[key as usize];
            if limit == HA_POS_ERROR {
                limit = table_records;
            }
            if group {
                let used = order.used_key_parts as usize;
                let per_key = if used > 0 && used <= info.key_part.len() {
                    open.records_per_key(key, used - 1).max(1.0)
                } else {
                    1.0
                };
                limit = if limit as f64 > rows / per_key {
                    table_records
                } else {
                    (limit as f64 * per_key) as u64
                };
            }
            if fanout == 0.0 {
                limit = HA_POS_ERROR;
            } else if fanout >= 0.0 {
                limit = (limit as f64 / fanout).max(1.0) as u64;
            }
            if limit as f64 > refkey_rows {
                limit = table_records;
            } else if rows >= refkey_rows {
                limit = (limit as f64 * rows / refkey_rows) as u64;
            }
            let user_parts = u32::from(info.user_defined_key_parts);
            let per_key = open.records_per_key(key, user_parts as usize - 1).max(1.0);
            let scan_time = limit as f64 / per_key * open.page_read_cost(per_key).min(open.table_scan_cost());
            let scans = matches!(t.join_type, JoinType::All | JoinType::IndexScan);
            if !(scans && (is_covering || group || forced) || scan_time < read_time) {
                continue;
            }
            let refkey_limit = match ref_key {
                Some(k) if covering >> k & 1 != 0 => refkey_rows as u64,
                _ => HA_POS_ERROR,
            };
            let best_covering = best.as_ref().is_some_and(|b| b.1);
            if best_covering && !is_covering || is_covering && refkey_limit < limit {
                continue;
            }
            let better = best.as_ref().is_none_or(|(b, _, parts, records)| {
                let by_size = if limit <= table_records.min(*records) {
                    user_parts < *parts
                } else {
                    table_records < *records
                };
                by_size || order.direction > b.direction
            });
            if better {
                let found = Cheaper {
                    key,
                    direction: order.direction,
                    select_limit: if has_limit { limit } else { table_records },
                    used_key_parts: order.used_key_parts,
                };
                best = Some((found, is_covering, user_parts, table_records));
            }
        }
        best.map(|b| b.0).filter(|b| Some(b.key) != ref_key)
    }

    /// `test_skip_sort`: takes the order from an index where that is possible.
    pub(crate) fn test_skip_sort(&mut self) -> Result<(), Reported> {
        let tab = self.j.best_ref[self.j.const_tables];
        let table = self.j.tabs[tab].table();
        if !self.j.group_list.is_empty() {
            let has_big_result = self.r.lex[self.block].active_options & SELECT_BIG_RESULT != 0;
            if has_big_result && self.j.tabs[tab].group_scan().is_none() && self.fulltext_tables().is_empty() {
                return Ok(());
            }
            if self.j.simple_group && !self.j.select_distinct {
                let limit = if self.j.need_tmp_before_win {
                    HA_POS_ERROR
                } else {
                    self.j.select_limit
                };
                let keys = self.r.lex[table].keys_in_use_for_group_by;
                if self.test_if_skip_sort_order(tab, Which::Group, limit, false, keys)?.0 {
                    self.j.ordered_index_usage = OrderedIndexUsage::GroupBy;
                }
            }
            if self.j.ordered_index_usage != OrderedIndexUsage::GroupBy
                && (self.j.tmp_table_param.allow_group_via_temp_table
                    || self.j.tabs[tab].pos().sj_strategy == SjStrategy::LooseScan)
            {
                self.j.need_tmp_before_win = true;
                (self.j.simple_order, self.j.simple_group) = (false, false);
            }
        } else if !self.j.order.is_empty() && (self.j.simple_order || self.j.skip_sort_order) && !self.j.windows_sort {
            let (keys, limit) = (self.r.lex[table].keys_in_use_for_order_by, self.j.select_limit);
            self.j.skip_sort_order = self.test_if_skip_sort_order(tab, Which::Order, limit, false, keys)?.0;
            if self.j.skip_sort_order {
                self.j.ordered_index_usage = OrderedIndexUsage::OrderBy;
            }
        }
        Ok(())
    }

    /// `get_sort_by_table`: the only table whose columns the rows are sorted by.
    pub(crate) fn get_sort_by_table(&self) -> Option<TableId> {
        let (order, group) = (&self.j.order, &self.j.group_list);
        let (a, b) = match (order.is_empty(), group.is_empty()) {
            (true, _) => (group, group),
            (_, true) => (order, order),
            _ => (order, group),
        };
        let mut map = 0;
        for (a, b) in a.iter().zip(b) {
            if !self.r.items.eq(self.order_item(a), self.order_item(b)) {
                return None;
            }
            map |= self.r.items[self.order_item(a)].base.used_tables;
        }
        map &= !INNER_TABLE_BIT;
        let leaves = &self.r.lex[self.block].leaf_tables;
        leaves.iter().copied().find(|&t| self.r.lex[t].map == map)
    }
}
