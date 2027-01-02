// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_optimizer.cc (update_ref_and_keys and what it calls), sql/sql_select.cc (create_ref_for_key).

//! Which keys the conditions give values for.
//! Not here: full text, keys on arrays.

use super::Optimizer;
use crate::sql_opt_exec_shared::*;
use errors::ER_WARN_INDEX_NOT_APPLICABLE;
use handler::{FieldType, HA_FULLTEXT, HA_NOSAME, HA_NULL_PART_KEY, HA_SPATIAL, ItemResult, PART_KEY_FLAG, Record};
use item::item_cmpfunc::{ItemFuncBetween, ItemFuncTrigCond};
use item::*;
use session::query_options::OPTION_SAFE_UPDATES;
use session::{Reported, Severity};

/// `Key_field`: a condition that gives a column one value.
#[derive(Clone, Copy, Debug)]
struct KeyField {
    item_field: ItemId,
    val: ItemId,
    level: u32,
    optimize: u8,
    eq_func: bool,
    null_rejecting: bool,
    cond_guard: Option<(ItemId, usize)>,
    sj_pred_no: Option<u32>,
}

/// `SARGABLE_PARAM`: a condition that is one on a constant once other tables are.
#[derive(Clone, Debug)]
pub struct Sargable {
    field: (TableId, u16),
    values: Vec<ItemId>,
}

#[derive(Default)]
struct KeyFields {
    list: Vec<KeyField>,
    and_level: u32,
    sargables: Vec<Sargable>,
    /// `derived_key_list`: columns of derived tables that are compared, each with the table it is compared with.
    derived: Vec<(TableId, TableMap, u16)>,
}

impl Optimizer<'_, '_> {
    /// The column of a left operand of IN that turns a trigger condition.
    fn guard_of(&self, cond: ItemId) -> Option<(ItemId, usize)> {
        match self.kind(cond) {
            ItemKind::Func(f) => f.imp.as_any().downcast_ref::<ItemFuncTrigCond>()?.guard,
            _ => None,
        }
    }

    /// `get_semi_join_select_list_index`
    fn semijoin_column(&self, column: ItemId) -> Option<u32> {
        let nest = self.r.lex[self.field_pos(column).0].embedding?;
        let nest = Some(&self.r.lex[nest]).filter(|n| n.is_sj_or_aj_nest)?;
        let is_same =
            |&i: &ItemId| matches!(self.kind(i), ItemKind::Field(_)) && self.field_pos(i) == self.field_pos(column);
        let mut inner = nest.nested_join.as_ref()?.sj_inner_exprs.iter();
        inner.position(is_same).map(|i| i as u32)
    }

    /// `is_local_field`
    fn local_field(&self, id: ItemId) -> Option<ItemId> {
        let outer = |id: ItemId| match self.kind(id) {
            ItemKind::Field(f) => f.ident.depended_from.is_some(),
            ItemKind::Ref(r) => r.ident.depended_from.is_some() || r.kind == RefKind::Outer,
            _ => true,
        };
        let real = self.r.items.real_item(id);
        (matches!(self.kind(real), ItemKind::Field(_)) && !outer(id) && !outer(real)).then_some(real)
    }

    pub(crate) fn field_pos(&self, id: ItemId) -> (TableId, u16) {
        match self.kind(id) {
            ItemKind::Field(f) => (f.table.expect("it is resolved"), f.field_index),
            _ => unreachable!("the caller has a column"),
        }
    }

    /// `reginfo.join_tab`: the number of the table in the plan.
    pub(crate) fn tab_of(&self, table: TableId) -> Option<usize> {
        self.j.tabs.iter().position(|t| t.table == Some(table))
    }

    /// `comparable_in_index`
    pub(crate) fn comparable_in_index(&self, column: ItemId, value: ItemId) -> bool {
        let field = self.r.items.field_of(column).unwrap();
        let v = &self.r.items[value];
        let string = |r| r == ItemResult::String;
        let is_time = field.field_type() == FieldType::Time && v.base.data_type.is_temporal_with_date();
        let is_json = v.base.data_type == FieldType::Json && !v.basic_const_item();
        !(field.field_type().is_string() && v.base.data_type.is_temporal())
            && !is_time
            && !is_json
            && !(string(field.result_type()) && !string(v.result_type()) && field.cmp_type() != v.result_type())
    }

    /// `warn_index_not_applicable`: EXPLAIN and `--safe-updates` say that the keys do not help.
    pub(crate) fn warn_index_not_applicable(&mut self, how: &str, table: TableId, field: u16, keys: u64) {
        let thd = &mut *self.r.thd;
        if !self.r.lex.is_explain && thd.variables.option_bits & OPTION_SAFE_UPDATES == 0 {
            return;
        }
        let share = &self.r.tables[table].share;
        let name = &share.fields[field as usize].field_name;
        for (_, key) in share.keys.iter().enumerate().filter(|(i, _)| keys >> i & 1 != 0) {
            let args = [how.into(), (&key.name).into(), name.into()];
            thd.push_warning(Severity::Warning, ER_WARN_INDEX_NOT_APPLICABLE, &args);
        }
    }

    /// `add_key_field`
    fn add_key_field(
        &mut self,
        fields: &mut KeyFields,
        cond: ItemId,
        column: ItemId,
        eq_func: bool,
        values: &[ItemId],
        usable_tables: TableMap,
    ) {
        let pos = self.field_pos(column);
        let Some(tab) = self.tab_of(pos.0) else {
            return;
        };
        let table = &self.r.lex[pos.0];
        let (map, usable_keys) = (table.map, table.keys_in_use_for_query);
        let field = &self.r.tables[pos.0].share.fields[pos.1 as usize];
        // `update_derived_keys`: a table that is not filled yet gets the keys that conditions ask for.
        let mut gets_key = false;
        if table.uses_materialization() && !self.r.tables[pos.0].created && !field.is_blob() && field.field_length != 0
        {
            gets_key = true;
            for &value in values {
                let by = self.r.items[value].base.used_tables & !PSEUDO_TABLE_BITS;
                let is_column = matches!(self.kind(self.r.items.real_item(value)), ItemKind::Field(_));
                for bit in (0..64).filter(|b| is_column && by >> b & 1 != 0) {
                    fields.derived.push((pos.0, 1 << bit, pos.1));
                }
            }
            fields.derived.push((pos.0, 0, pos.1));
        }
        let is_null = matches!(self.kind(values[0]), ItemKind::Null);
        // `t.not_null IS NULL` finds the rows of an outer join without a match.
        let exists = eq_func && is_null && table.nullable && !field.is_nullable();
        let mut optimize = 0;
        if field.flags & PART_KEY_FLAG == 0 && !gets_key {
            if !exists {
                return;
            }
            optimize = KEY_OPTIMIZE_EXISTS;
        } else {
            let used = |v: &ItemId| self.r.items[*v].base.used_tables;
            if values.iter().all(|v| used(v) & (map | RAND_TABLE_BIT) != 0) {
                return;
            }
            if usable_tables & map == 0 {
                if !exists {
                    return;
                }
                optimize = KEY_OPTIMIZE_EXISTS;
            } else {
                let possible = field.key_start & usable_keys;
                let deps = values.iter().fold(0, |all, v| all | used(v));
                let is_const = values.iter().all(|&v| self.r.items[v].base.const_for_execution());
                let t = &mut self.j.tabs[tab];
                t.keys |= possible;
                t.key_dependent |= deps;
                if is_const {
                    t.const_keys |= possible;
                } else if !eq_func {
                    fields.sargables.push(Sargable {
                        field: pos,
                        values: values.to_vec(),
                    });
                }
                if !eq_func {
                    return;
                }
                let is_text = field.cmp_type() == ItemResult::String && field.field_type().is_string();
                if !self.comparable_in_index(column, values[0])
                    || is_text && self.compare_collation(cond).is_some_and(|cs| cs != field.charset)
                {
                    self.warn_index_not_applicable("ref", pos.0, pos.1, possible);
                    return;
                }
            }
        }
        let null_rejecting = !matches!(
            self.functype(cond),
            Some(Functype::Equal | Functype::Isnull | Functype::Isnotnull)
        );
        fields.list.push(KeyField {
            item_field: column,
            val: values[0],
            level: fields.and_level,
            optimize,
            eq_func,
            null_rejecting,
            cond_guard: None,
            sj_pred_no: self.semijoin_column(column),
        });
    }

    /// `add_key_equal_fields`: the same for the columns that are equal to it.
    fn add_key_equal_fields(
        &mut self,
        fields: &mut KeyFields,
        cond: ItemId,
        column: ItemId,
        eq_func: bool,
        values: &[ItemId],
        usable: TableMap,
    ) {
        self.add_key_field(fields, cond, column, eq_func, values, usable);
        let ItemKind::Field(f) = self.kind(column) else {
            return;
        };
        let Some(multi_eq) = f.item_equal else {
            return;
        };
        for other in self.multi_eq(multi_eq).0.to_vec() {
            if self.field_pos(other) != self.field_pos(column) {
                self.add_key_field(fields, cond, other, eq_func, values, usable);
            }
        }
    }

    /// `add_key_fields`
    fn add_key_fields(&mut self, fields: &mut KeyFields, cond: ItemId, usable: TableMap) {
        let func = match self.kind(cond) {
            ItemKind::Cond(c) => {
                let (is_and, list) = (c.is_and, c.list.clone());
                let start = fields.list.len();
                if is_and {
                    for item in list {
                        self.add_key_fields(fields, item, usable);
                    }
                    let level = fields.and_level;
                    fields.list[start..].iter_mut().for_each(|f| f.level = level);
                    return;
                }
                for (i, item) in list.into_iter().enumerate() {
                    let new = fields.list.len();
                    fields.and_level += 1;
                    self.add_key_fields(fields, item, usable);
                    if i > 0 {
                        fields.and_level += 1;
                        self.merge_key_fields(fields, start, new);
                    }
                }
                return;
            }
            ItemKind::Func(f) => f.imp.functype(),
            _ => return,
        };
        let args = self.args(cond);
        match func {
            Functype::TrigCond => {
                // A comparison that IN has put into its subquery: whether it counts is known for each row outside.
                let item = self.r.lex[self.expression].item.map(|i| self.kind(i));
                let is_in = matches!(item, Some(ItemKind::Subselect(s)) if matches!(s.kind, SubselectKind::In { .. }));
                let (Some(guard), true) = (self.guard_of(cond), is_in) else {
                    return;
                };
                if self.j.group_list.is_empty() && self.j.order.is_empty() && self.r.lex.is_simple(self.expression) {
                    let start = fields.list.len();
                    self.add_key_fields(fields, args[0], usable);
                    fields.list[start..].iter_mut().for_each(|f| f.cond_guard = Some(guard));
                }
            }
            // OPTIMIZE_KEY
            Functype::Between => {
                let ItemKind::Func(f) = self.kind(cond) else {
                    return;
                };
                let negated = f
                    .imp
                    .as_any()
                    .downcast_ref::<ItemFuncBetween>()
                    .is_some_and(|b| b.negated);
                let is_const = |i: usize| self.r.items[args[i]].base.const_item();
                let equal = !negated && !is_const(1) && !is_const(2) && self.r.items.eq(args[1], args[2]);
                let n = if equal { 1 } else { 2 };
                if let Some(column) = self.local_field(args[0]) {
                    self.add_key_equal_fields(fields, cond, column, equal, &args[1..=n], usable);
                }
                for &arg in &args[1..=n] {
                    if let Some(column) = self.local_field(arg) {
                        self.add_key_equal_fields(fields, cond, column, equal, &args[..1], usable);
                    }
                }
            }
            Functype::In | Functype::Ne => {
                let outer = self.r.items[cond].base.used_tables & OUTER_REF_TABLE_BIT != 0;
                if let Some(column) = self.local_field(args[0]).filter(|_| !outer) {
                    // `x <> y` of two columns is looked at from the right one's side.
                    let values = if func == Functype::Ne && self.local_field(args[1]).is_some() {
                        &args[..1]
                    } else {
                        &args[1..]
                    };
                    self.add_key_equal_fields(fields, cond, column, false, values, usable);
                } else if let ItemKind::Row(columns) = self.kind(args[0]) {
                    let Some(columns) = columns.iter().map(|&c| self.local_field(c)).collect::<Option<Vec<_>>>() else {
                        return;
                    };
                    // `is_row_of_local_columns`; only the keys are of use, a value of a list gives no lookup.
                    let kept = fields.list.len();
                    for (i, column) in columns.into_iter().enumerate() {
                        for &row in &args[1..] {
                            let ItemKind::Row(values) = self.kind(row) else {
                                return;
                            };
                            let value = values[i];
                            self.add_key_field(fields, cond, column, true, &[value], usable);
                            fields.list.truncate(kept);
                        }
                    }
                }
            }
            // OPTIMIZE_OP
            Functype::Eq
            | Functype::Equal
            | Functype::Lt
            | Functype::Le
            | Functype::Gt
            | Functype::Ge
            | Functype::Like
            | Functype::SpEquals
            | Functype::SpDisjoint
            | Functype::SpIntersects
            | Functype::SpTouches
            | Functype::SpCrosses
            | Functype::SpWithin
            | Functype::SpContains
            | Functype::SpCoveredby
            | Functype::SpCovers
            | Functype::SpOverlaps => {
                let equal = matches!(func, Functype::Eq | Functype::Equal);
                if let Some(column) = self.local_field(args[0]) {
                    self.add_key_equal_fields(fields, cond, column, equal, &args[1..2], usable);
                }
                if func != Functype::Like
                    && let Some(column) = self.local_field(args[1])
                {
                    self.add_key_equal_fields(fields, cond, column, equal, &args[..1], usable);
                }
            }
            // OPTIMIZE_NULL
            Functype::Isnull | Functype::Isnotnull => {
                if let Some(column) = self.local_field(args[0]) {
                    let null = self.r.items.add(Item::null());
                    let is_null = func == Functype::Isnull;
                    self.add_key_equal_fields(fields, cond, column, is_null, &[null], usable);
                }
            }
            // OPTIMIZE_EQUAL
            Functype::MultiEq => {
                let (columns, constant) = self.multi_eq(cond);
                let columns = columns.to_vec();
                if let Some(constant) = constant {
                    for column in columns {
                        self.add_key_field(fields, cond, column, true, &[constant], usable);
                    }
                    return;
                }
                for &outer in &columns {
                    for &inner in &columns {
                        if self.field_pos(outer) != self.field_pos(inner) {
                            self.add_key_field(fields, cond, outer, true, &[inner], usable);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// `merge_key_fields`: of two sides of an OR, only what both say.
    fn merge_key_fields(&mut self, fields: &mut KeyFields, start: usize, new: usize) {
        let added = fields.list.split_off(new);
        let level = fields.and_level;
        if start == new {
            return;
        }
        if added.is_empty() {
            fields.list.truncate(start);
            return;
        }
        let mut old: Vec<KeyField> = fields.list.split_off(start);
        for n in added {
            let mut i = 0;
            while i < old.len() {
                let o = old[i];
                if self.field_pos(o.item_field) != self.field_pos(n.item_field) {
                    i += 1;
                    continue;
                }
                let merged = |val, optimize, null_rejecting| KeyField {
                    level,
                    val,
                    optimize,
                    null_rejecting,
                    ..o
                };
                let both = o.optimize & n.optimize & KEY_OPTIMIZE_EXISTS
                    | (o.optimize | n.optimize) & KEY_OPTIMIZE_REF_OR_NULL;
                let eq = o.eq_func && n.eq_func;
                let charset = self.r.items.field_of(o.item_field).unwrap().charset;
                let null = [o.val, n.val].map(|i| matches!(self.r.items[i].kind, ItemKind::Null));
                if !self.r.items[n.val].base.const_item() {
                    if self.r.items.eq(o.val, n.val) {
                        old[i] = merged(o.val, both, o.null_rejecting && n.null_rejecting);
                    }
                } else if eq && self.r.items.eq_by_collation(o.val, n.val, charset) {
                    old[i] = merged(o.val, both, o.null_rejecting && n.null_rejecting);
                } else if eq && (null[0] || null[1]) {
                    let val = if null[0] { n.val } else { o.val };
                    old[i] = merged(val, KEY_OPTIMIZE_REF_OR_NULL, false);
                } else {
                    old.swap_remove(i);
                    continue;
                }
                i += 1;
            }
        }
        let mut i = 0;
        while i < old.len() {
            if old[i].level != level {
                old.swap_remove(i);
            } else {
                i += 1;
            }
        }
        fields.list.extend(old);
    }

    /// `add_key_fields_for_nj`: the conditions of an outer join over several tables.
    fn add_key_fields_for_nj(&mut self, fields: &mut KeyFields, nest: TableId) {
        let mut waiting = self.r.lex[nest].nested_join.as_ref().unwrap().tables.clone();
        waiting.reverse();
        let mut tables = 0;
        while let Some(table) = waiting.pop() {
            let t = &self.r.lex[table];
            match (&t.nested_join, t.join_cond) {
                (Some(inner), None) => waiting.extend(inner.tables.iter().rev()),
                (Some(_), Some(_)) => self.add_key_fields_for_nj(fields, table),
                (None, None) => tables |= t.map,
                (None, Some(_)) => {}
            }
        }
        if let Some(cond) = self.r.lex[nest].join_cond {
            self.add_key_fields(fields, cond, tables);
        }
    }

    /// `update_ref_and_keys`: fills `keyuses`, sorted by table, key and part, and gives the conditions that may become constant.
    pub(crate) fn update_ref_and_keys(&mut self, cond: Option<ItemId>, normal_tables: TableMap) -> Vec<Sargable> {
        let mut fields = KeyFields::default();
        if let Some(cond) = cond {
            self.add_key_fields(&mut fields, cond, normal_tables);
            for field in &fields.list {
                let is_null = matches!(self.kind(field.val), ItemKind::Null);
                if is_null && !self.r.items.field_of(field.item_field).unwrap().is_nullable() {
                    let table = self.field_pos(field.item_field).0;
                    self.j.not_exists_optimize.push(table);
                }
            }
        }
        for i in 0..self.j.tabs.len() {
            let table = self.j.tabs[i].table();
            if let Some(cond) = self.r.lex[table].join_cond {
                let map = self.r.lex[table].map;
                self.add_key_fields(&mut fields, cond, map);
            }
        }
        for table in self.r.lex[self.block].table_nest.clone() {
            if self.r.lex[table].nested_join.is_some() {
                self.add_key_fields_for_nj(&mut fields, table);
            }
        }
        let mut derived: Vec<TableId> = fields.derived.iter().map(|&(t, ..)| t).collect();
        derived.sort();
        derived.dedup();
        for &table in &derived {
            let own = fields.derived.iter().filter(|(t, ..)| *t == table);
            let wanted: Vec<_> = own.map(|&(_, by, column)| (by, column)).collect();
            self.r.generate_derived_keys(table, &wanted);
        }
        let mut uses = Vec::new();
        for field in &fields.list {
            self.add_key_part(&mut uses, field);
        }
        let tableno = |u: &KeyUse| self.r.lex[u.table_ref].tableno;
        uses.sort_by_key(|u: &KeyUse| {
            let depends = u.used_tables & !OUTER_REF_TABLE_BIT != 0;
            (
                tableno(u),
                u.key,
                u.keypart,
                depends,
                u.optimize & KEY_OPTIMIZE_REF_OR_NULL,
            )
        });
        let mut kept: Vec<KeyUse> = Vec::new();
        let mut found_eq_constant = false;
        for u in uses {
            let is_const = self.r.items[u.val].base.const_for_execution();
            let tab = self.tab_of(u.table_ref).expect("it is a table of this query");
            if is_const && u.optimize != KEY_OPTIMIZE_REF_OR_NULL {
                self.j.tabs[tab].set_const_key_part(u.key, u.keypart);
            }
            match kept.last() {
                Some(p) if p.key == u.key && p.table_ref == u.table_ref => {
                    if p.keypart + 1 < u.keypart || p.keypart == u.keypart && found_eq_constant {
                        continue;
                    }
                }
                _ if u.keypart != 0 => continue,
                _ => {}
            }
            found_eq_constant = is_const;
            let t = &mut self.j.tabs[tab];
            t.keyuse.get_or_insert(kept.len());
            t.checked_keys |= 1 << u.key;
            kept.push(u);
        }
        self.j.keyuses = kept;
        fields.sargables
    }

    /// `finalize_derived_keys`: the keys of derived tables that the plan does not use are dropped, and the others numbered anew.
    pub(crate) fn finalize_derived_keys(&mut self) {
        let mut done: Vec<TableId> = Vec::new();
        for i in 0..self.j.tables {
            let table = self.j.tabs[self.j.best_ref[i]].table();
            let open = &self.r.tables[table];
            let is_new = self.r.lex[table].uses_materialization()
                && !self.r.is_created_on_same_rows(table)
                && !done.contains(&table);
            let block = self.r.lex[table].query_block.map(|b| b.0);
            let Some((owner, before)) = open.share.owner_of_tmp_keys.filter(|_| is_new) else {
                continue;
            };
            if Some(owner) != block {
                continue;
            }
            let mut used: u64 = (open.share.keys.iter().enumerate())
                .filter(|(_, key)| key.flags & HA_NOSAME != 0)
                .fold(0, |used, (i, _)| used | 1 << i);
            used |= u64::from(open.hash_field.is_some());
            // The plans of other blocks use what was there before.
            used |= (1 << before) - 1;
            let all = self.r.tables_on_same_rows(table);
            let own: Vec<_> = all.iter().filter_map(|&t| Some((t, self.tab_of(t)?))).collect();
            let keyuse = |o: &Self, tab: usize| o.j.tabs[tab].position.as_ref().and_then(|p| p.key);
            for &(_, tab) in &own {
                if let Some(first) = keyuse(self, tab) {
                    used |= 1 << self.j.keyuses[first].key;
                }
            }
            let new_number = |old: u32| (used & ((1 << old) - 1)).count_ones();
            for &(t, tab) in &own {
                done.push(t);
                let (mut keys, mut const_keys) = (0, 0);
                if let Some(first) = keyuse(self, tab) {
                    let old = self.j.keyuses[first].key;
                    keys = 1 << new_number(old);
                    if self.j.tabs[tab].const_keys >> old & 1 != 0 {
                        const_keys = keys;
                    }
                    for u in self.uses_of(first) {
                        if self.j.keyuses[u].key == old {
                            self.j.keyuses[u].key = new_number(old);
                        }
                    }
                }
                (self.j.tabs[tab].keys, self.j.tabs[tab].const_keys) = (keys, const_keys);
            }
            self.r.tables[table].keep_tmp_keys(used);
            let share = self.r.tables[table].share.clone();
            for t in all {
                self.r.tables[t].share = share.clone();
                self.r.refresh_share(t);
                let count = share.keys.len();
                let r = &mut self.r.lex[t];
                r.keys_in_use_for_query = (1 << count) - 1;
                (r.keys_in_use_for_group_by, r.keys_in_use_for_order_by) =
                    (r.keys_in_use_for_query, r.keys_in_use_for_query);
                let covers = |k: &handler::Key| k.key_part.len() == share.fields.len();
                r.covering_keys =
                    (share.keys.iter().enumerate()).fold(0, |all, (i, k)| all | u64::from(covers(k)) << i);
            }
        }
    }

    fn add_key_part(&mut self, uses: &mut Vec<KeyUse>, field: &KeyField) {
        if !field.eq_func || field.optimize & KEY_OPTIMIZE_EXISTS != 0 {
            return;
        }
        let (table, index) = self.field_pos(field.item_field);
        let keys = self.r.lex[table].keys_in_use_for_query;
        for (key, info) in self.r.tables[table].share.keys.iter().enumerate() {
            if keys >> key & 1 == 0 || info.flags & (HA_FULLTEXT | HA_SPATIAL) != 0 {
                continue;
            }
            for (keypart, part) in info.key_part.iter().enumerate() {
                if part.field_index == index {
                    uses.push(KeyUse {
                        table_ref: table,
                        val: field.val,
                        used_tables: self.r.items[field.val].base.used_tables,
                        key: key as u32,
                        keypart: keypart as u32,
                        optimize: field.optimize & KEY_OPTIMIZE_REF_OR_NULL,
                        ref_table_rows: u64::MAX,
                        null_rejecting: field.null_rejecting,
                        cond_guard: field.cond_guard,
                        sj_pred_no: field.sj_pred_no,
                        bound_keyparts: 0,
                        fanout: 0.0,
                        read_cost: 0.0,
                    });
                }
            }
        }
    }

    /// `update_sargable_from_const`
    pub(crate) fn update_sargable_from_const(&mut self, sargables: &[Sargable]) {
        for s in sargables {
            if s.values.iter().all(|&v| self.r.items[v].base.const_item())
                && let Some(tab) = self.tab_of(s.field.0)
            {
                let field = &self.r.tables[s.field.0].share.fields[s.field.1 as usize];
                let possible = field.key_start & self.r.lex[s.field.0].keys_in_use_for_query;
                self.j.tabs[tab].const_keys |= possible;
                self.j.tabs[tab].keys |= possible;
            }
        }
    }

    /// The uses of a table from `first` on, which are those of one key until that changes.
    pub(crate) fn uses_of(&self, first: usize) -> impl Iterator<Item = usize> + use<> {
        let table = self.j.keyuses[first].table_ref;
        let rest = &self.j.keyuses[first..];
        let n = rest.iter().take_while(|u| u.table_ref == table).count();
        first..first + n
    }

    /// `calc_length_and_keyparts`: for each part of the key the use that is taken.
    fn choose_keyuses(&self, first: usize, used_tables: TableMap) -> Vec<usize> {
        let key = self.j.keyuses[first].key;
        let mut chosen = Vec::new();
        let mut ref_or_null = 0;
        for i in self.uses_of(first) {
            let u = &self.j.keyuses[i];
            if u.key != key {
                break;
            }
            if u.used_tables & !used_tables == 0 && u.keypart as usize == chosen.len() && ref_or_null & u.optimize == 0
            {
                chosen.push(i);
                ref_or_null |= u.optimize;
            }
        }
        chosen
    }

    /// `create_ref_for_key`: how the plan looks rows of table `tab` up in the key of `first`.
    pub(crate) fn create_ref_for_key(
        &mut self,
        tab: usize,
        first: usize,
        used_tables: TableMap,
    ) -> Result<(), Reported> {
        let key = self.j.keyuses[first].key;
        let chosen = self.choose_keyuses(first, used_tables);
        let table = self.j.tabs[tab].table();
        let share = self.r.tables[table].share.clone();
        let info = &share.keys[key as usize];
        let parts = &info.key_part[..chosen.len()];
        let length: u32 = parts.iter().map(|p| u32::from(p.store_length)).sum();
        let mut lookup = IndexLookup {
            key: Some(key),
            key_parts: chosen.len() as u32,
            key_length: length,
            key_buff: Record::new(length as usize, 0),
            ..Default::default()
        };
        let (mut no_tables, mut null_rejecting_key) = (true, true);
        let mut offset = 0;
        let table_nullable = self.r.lex[table].nullable;
        for (i, (&at, part)) in chosen.iter().zip(parts).enumerate() {
            if matches!(self.kind(self.j.keyuses[at].val), ItemKind::Field(_)) {
                let best = self.get_best_field(self.j.keyuses[at].val);
                self.j.keyuses[at].val = best;
                self.j.keyuses[at].used_tables = self.r.items[best].base.used_tables;
            }
            let u = self.j.keyuses[at].clone();
            let nullable = part.null_bit != 0;
            lookup.items.push(u.val);
            lookup.cond_guards.push(u.cond_guard);
            if u.null_rejecting && (nullable || self.r.items[u.val].base.nullable) {
                lookup.null_rejecting |= 1 << i;
            }
            let is_const = u.used_tables & !self.j.const_table_map == 0;
            let mut store = StoreKey::new(part, &share.fields, offset, u.val, is_const);
            let mut copy = true;
            if u.used_tables & !INNER_TABLE_BIT == 0 && self.evaluate_during_optimization(u.val) {
                self.r.eval_item(u.val, |cx| store.copy(cx, &mut lookup.key_buff))?;
                self.r.thd.check_error()?;
                copy = store.null_key;
            }
            lookup.key_copy.push(copy.then_some(store));
            no_tables &= u.used_tables == 0;
            if u.optimize & KEY_OPTIMIZE_REF_OR_NULL != 0 && nullable {
                lookup.null_ref_key = Some(offset);
            }
            let column_nullable = share.fields[part.field_index as usize].is_nullable();
            if (column_nullable || table_nullable) && (!u.null_rejecting || lookup.null_ref_key.is_some()) {
                null_rejecting_key = false;
            }
            offset += u32::from(part.store_length);
        }
        let ref_or_null = lookup.null_ref_key.is_some();
        let t = &mut self.j.tabs[tab];
        t.lookup = lookup;
        if t.join_type == JoinType::Const {
            return Ok(());
        }
        t.join_type = if info.actual_flags & HA_NOSAME == 0
            || info.actual_flags & HA_NULL_PART_KEY != 0 && !null_rejecting_key
            || chosen.len() != info.key_part.len()
        {
            if ref_or_null {
                JoinType::RefOrNull
            } else {
                JoinType::Ref
            }
        } else {
            t.pos_mut().rows_fetched = 1.0;
            if no_tables { JoinType::Const } else { JoinType::EqRef }
        };
        Ok(())
    }
}
