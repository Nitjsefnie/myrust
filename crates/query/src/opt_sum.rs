// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/opt_sum.cc (optimize_aggregated_query).

//! COUNT(*), MIN and MAX that need no scan: the engine knows the number of rows, and an index has the least and the greatest value at its ends.
//! A condition on the columns before it in the index, or on itself, tells where to look.
//! Not here: COUNT(*) of an engine that has to count: that is read as others are.

use crate::range_optimizer::{NEAR_MAX, NEAR_MIN, NO_MAX_RANGE, NO_MIN_RANGE};
use crate::sql_optimizer::Optimizer;
use errors::HaError;
use handler::*;
use item::item_cmpfunc::ItemFuncBetween;
use item::*;
use session::Reported;

/// `aggregate_evaluated`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AggregateEvaluated {
    Regular,
    /// The whole result is known.
    Complete,
    /// There is no row at all.
    Empty,
    /// The engines count the rows when the statement runs.
    Delayed,
}

/// Where MIN or MAX is found: what `find_key_for_maxmin` gives.
struct EndOfRange {
    key: u32,
    /// The place of the column in it.
    part: usize,
    buff: Vec<u8>,
    /// How much of `buff` is looked up, and how many parts that is.
    length: usize,
    parts: u32,
    /// The part of it that all rows of the group have.
    prefix_len: usize,
    /// `range_fl`: of `NO_MIN_RANGE` and its like.
    flag: u32,
}

impl Optimizer<'_, '_> {
    pub(crate) fn optimize_aggregated_query(&mut self) -> Result<AggregateEvaluated, Reported> {
        let cond = self.j.where_cond;
        let where_tables = cond.map_or(0, |c| self.r.items[c].base.used_tables);
        if where_tables & (OUTER_REF_TABLE_BIT | RAND_TABLE_BIT) != 0 || !self.r.lex[self.block].sj_nests.is_empty() {
            return Ok(AggregateEvaluated::Regular);
        }
        let (mut row_count, mut exact, mut tables_filled) = (1u64, true, true);
        let (mut delay, mut delayed) = (false, false);
        let (mut inner_tables, mut used_tables, mut removed_tables) = (0, 0, 0);
        for table in self.r.lex[self.block].leaf_tables.clone() {
            let t = &self.r.lex[table];
            if self.r.lex.is_inner_table_of_outer_join(table) {
                inner_tables |= t.map;
                if t.map & where_tables != 0 {
                    return Ok(AggregateEvaluated::Regular);
                }
            } else {
                used_tables |= t.map;
            }
            let (is_materialized, is_forced) = (t.uses_materialization(), t.force_index);
            let open = &mut self.r.tables[table];
            tables_filled &= !is_materialized;
            let flags = open.state.cached_table_flags;
            if flags & HA_STATS_RECORDS_IS_EXACT == 0 || !tables_filled || is_forced {
                delay |= flags & HA_COUNT_ROWS_INSTANT == 0 || is_forced;
                exact = false;
                continue;
            }
            let flags = HA_STATUS_VARIABLE | HA_STATUS_NO_LOCK | HA_STATUS_CONST_WHEN_UPDATED;
            if let Err(e) = open.info(self.r.thd, flags) {
                return Err(open.print_error(self.r.thd, e));
            }
            row_count = row_count.wrapping_mul(open.file.stats().records);
        }
        let mut constants = Vec::new();
        let mut impossible = false;
        for id in self.j.fields.clone() {
            let ItemKind::Sum(sum) = self.kind(id) else {
                impossible |= !self.r.items[id].base.const_for_execution() && !self.is_known(id, &constants);
                continue;
            };
            let (functype, own) = (sum.functype, sum.aggr_query_block.is_none_or(|b| b == self.block));
            let arg = sum.args.first().map(|&a| self.r.items.real_item(a));
            let Some(arg) = arg.filter(|_| own && sum.window.is_none()) else {
                impossible = true;
                continue;
            };
            let value = match functype {
                Sumfunctype::Count => {
                    if cond.is_some() || self.r.items[arg].base.nullable || inner_tables != 0 || !tables_filled {
                        impossible = true;
                        continue;
                    }
                    if delay || !exact {
                        delayed = true;
                        continue;
                    }
                    CachedValue::Int(row_count as i64)
                }
                Sumfunctype::Min | Sumfunctype::Max => {
                    if matches!(self.kind(arg), ItemKind::Field(_)) {
                        let (table, field) = self.field_pos(arg);
                        let map = self.r.lex[table].map;
                        let is_max = functype == Sumfunctype::Max;
                        let found = match inner_tables & map {
                            0 => self.find_key_for_maxmin(is_max, table, field, cond)?,
                            _ => None,
                        };
                        let Some(found) = found else {
                            impossible = true;
                            continue;
                        };
                        if !self.read_end_of_range(table, field, &found, is_max)?
                            || self.reckey_in_range(is_max, table, &found, cond)?
                        {
                            return Ok(AggregateEvaluated::Empty);
                        }
                        removed_tables |= map;
                    } else if !self.r.items[arg].base.const_for_execution() || cond.is_some() || !exact {
                        impossible = true;
                        continue;
                    }
                    let empty = exact && row_count == 0 && inner_tables == 0;
                    self.r.eval(|cx| {
                        if let ItemKind::Sum(sum) = &cx.items[id].kind {
                            sum.imp.clear();
                        }
                        if !empty {
                            cx.add_row(id)?;
                        }
                        cx.val_native(id)
                    })?
                }
                _ => {
                    impossible = true;
                    continue;
                }
            };
            constants.push((id, value));
        }
        self.r.thd.check_error()?;
        if removed_tables != 0 && used_tables != removed_tables {
            impossible = true;
        }
        if impossible {
            return Ok(AggregateEvaluated::Regular);
        }
        // `make_const`
        for (id, value) in constants {
            let Item { base, kind } = &mut self.r.items[id];
            (base.used_tables, base.not_null_tables) = (0, 0);
            if let ItemKind::Sum(sum) = kind {
                sum.forced_const = true;
                sum.hold(Some(value));
            }
        }
        // MIN() and MAX() are constants beside a COUNT() that is still to come.
        Ok(if delayed {
            AggregateEvaluated::Delayed
        } else {
            AggregateEvaluated::Complete
        })
    }

    /// Whether an expression of the select list stands on aggregates only that are known by now.
    fn is_known(&self, id: ItemId, constants: &[(ItemId, CachedValue)]) -> bool {
        !self
            .r
            .items
            .walk(id, Walk::Postfix, &mut |items, id| match &items[id].kind {
                ItemKind::Sum(_) => !constants.iter().any(|c| c.0 == id),
                ItemKind::Field(_) => !items[id].base.const_item() && !self.is_argument(id, constants),
                ItemKind::Subselect(_) | ItemKind::SpLocal { .. } => true,
                _ => false,
            })
    }

    fn is_argument(&self, field: ItemId, constants: &[(ItemId, CachedValue)]) -> bool {
        constants.iter().any(|&(sum, _)| {
            let is_field = &mut |_: &Items, id: ItemId| id == field;
            self.r.items.walk(sum, Walk::Postfix, is_field)
        })
    }

    /// `find_key_for_maxmin`: an index that has the column behind others that are constants by `cond`.
    fn find_key_for_maxmin(
        &mut self,
        is_max: bool,
        table: TableId,
        field: u16,
        cond: Option<ItemId>,
    ) -> Result<Option<EndOfRange>, Reported> {
        let share = self.r.tables[table].share.clone();
        for (i, key) in share.keys.iter().enumerate() {
            if self.r.lex[table].keys_in_use_for_query >> i & 1 == 0 {
                continue;
            }
            for (at, part) in key.key_part[..key.actual_key_parts()].iter().enumerate() {
                let file = &self.r.tables[table].file;
                if file.index_flags(&share, i as u32, at as u32, false) & HA_READ_ORDER == 0 {
                    return Ok(None);
                }
                // Not the field of the key part: that one is as short as the part is.
                let column = &share.fields[part.field_index as usize];
                if part.is_reverse() || column.flags & BLOB_FLAG != 0 || u32::from(part.length) < column.key_length() {
                    break;
                }
                if part.field_index != field {
                    continue;
                }
                let mut found = EndOfRange {
                    key: i as u32,
                    part: at,
                    buff: vec![0; key.key_length as usize],
                    length: 0,
                    parts: 0,
                    prefix_len: 0,
                    flag: NO_MIN_RANGE | NO_MAX_RANGE,
                };
                let (mut used, before) = (0, (1 << at) - 1);
                let suits = match cond {
                    Some(cond) => self.matching_cond(is_max, table, cond, &mut found, &mut used)?,
                    None => true,
                };
                if !suits || before & !used != 0 {
                    continue;
                }
                if !is_max && used == before && part.null_bit != 0 {
                    // The first row whose value is not NULL: the next one after NULL.
                    found.buff[found.length] = 1;
                    found.length += usize::from(part.store_length);
                    found.parts += 1;
                    found.flag = found.flag & !NO_MIN_RANGE | NEAR_MIN;
                }
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// `is_simple_predicate`: a column, the constants it is compared with, and whether the constant stands on the left.
    fn simple_predicate(&self, cond: ItemId) -> Option<(ItemId, Vec<ItemId>, bool)> {
        let is_field = |i: ItemId| matches!(self.kind(i), ItemKind::Field(_));
        let is_const = |i: &ItemId| self.r.items[*i].base.const_for_execution();
        if self.functype(cond) == Some(Functype::MultiEq) {
            return match self.multi_eq(cond) {
                (&[field], Some(constant)) => Some((field, vec![constant], false)),
                _ => None,
            };
        }
        let args = self.args(cond);
        match args[..] {
            [first, ref rest @ ..] if is_field(first) => {
                (rest.iter().all(is_const)).then(|| (first, rest.to_vec(), false))
            }
            [constant, field] if is_const(&constant) && is_field(field) => Some((field, vec![constant], true)),
            _ => None,
        }
    }

    /// `move_endpoint`: whether the value found so far is not within `cond`.
    fn move_endpoint(&mut self, is_max: bool, cond: ItemId) -> Result<bool, Reported> {
        let mut test = cond;
        if self.functype(cond) == Some(Functype::Between) {
            let args = self.args(cond);
            let (op, end) = match is_max {
                true => (Functype::Le, args[2]),
                false => (Functype::Ge, args[1]),
            };
            test = self.r.items.new_comparison(self.r.thd, op, args[0], end)?;
            self.r.fix_fields(&mut test)?;
        }
        Ok(self.r.eval_item(test, |cx| cx.val_bool(test))?? != Some(true))
    }

    /// `matching_cond`: whether `cond` is made of comparisons with constants that fit the index, whose values go into the key. The ends are tried
    /// in the row of the table itself.
    fn matching_cond(
        &mut self,
        is_max: bool,
        table: TableId,
        cond: ItemId,
        found: &mut EndOfRange,
        used: &mut KeyPartMap,
    ) -> Result<bool, Reported> {
        if self.r.items[cond].base.used_tables & self.r.lex[table].map == 0 {
            return Ok(true);
        }
        if let ItemKind::Cond(c) = self.kind(cond) {
            if !c.is_and {
                return Ok(false);
            }
            for item in c.list.clone() {
                if !self.matching_cond(is_max, table, item, found, used)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        let Some(functype) = self.functype(cond) else {
            return Ok(false);
        };
        let (is_eq, is_strict, mut is_less) = match functype {
            Functype::Isnull | Functype::Eq | Functype::Equal | Functype::MultiEq => (true, false, false),
            Functype::Lt => (false, true, true),
            Functype::Le => (false, false, true),
            Functype::Gt => (false, true, false),
            Functype::Ge | Functype::Between => (false, false, false),
            _ => return Ok(false),
        };
        let (is_null, is_between) = (functype == Functype::Isnull, functype == Functype::Between);
        if let ItemKind::Func(f) = self.kind(cond)
            && f.imp
                .as_any()
                .downcast_ref()
                .is_some_and(|b: &ItemFuncBetween| b.negated)
        {
            return Ok(false);
        }
        let Some((column, values, constant_first)) = self.simple_predicate(cond) else {
            return Ok(false);
        };
        if !values.iter().all(|&v| self.comparable_in_index(column, v)) {
            return Ok(false);
        }
        let mut value_is_null = false;
        for &value in &values {
            value_is_null |= self.r.eval_item(value, |cx| cx.is_null(value))??;
        }
        if value_is_null && functype != Functype::Equal {
            return Ok(false);
        }
        is_less ^= constant_first && !is_eq;
        let share = self.r.tables[table].share.clone();
        let parts = &share.keys[found.key as usize].key_part;
        let pos = self.field_pos(column);
        let Some(at) = parts[..=found.part].iter().position(|p| pos == (table, p.field_index)) else {
            return Ok(false);
        };
        let is_field_part = at == found.part;
        if !is_field_part && !is_eq {
            return Ok(false);
        }
        let (part, field) = (&parts[at], parts[at].field(&share.fields));
        let start: usize = parts[..at].iter().map(|p| usize::from(p.store_length)).sum();
        let limits = is_eq || is_between || is_max == is_less;
        let old_used = *used;
        if limits {
            let length = start + usize::from(part.store_length);
            if found.length < length {
                (found.length, found.parts) = (length, at as u32 + 1);
            }
            if found.prefix_len == 0 && at + 1 == found.part {
                found.prefix_len = length;
            }
            if is_field_part && is_eq {
                found.prefix_len = found.length;
            }
            *used |= 1 << at;
        }
        let is_new = old_used != *used;
        if !is_new && (is_eq || found.flag == 0) {
            return Ok(false);
        }
        let (no_end, near_end) = match is_max {
            true => (NO_MAX_RANGE, NEAR_MAX),
            false => (NO_MIN_RANGE, NEAR_MIN),
        };
        if is_new || is_field_part && limits && self.move_endpoint(is_max, cond)? {
            let buff = &mut found.buff[start..];
            if is_null || value_is_null {
                if !field.is_nullable() {
                    return Ok(false);
                }
                field.set_null(self.r.thd, &mut self.r.tables[table].record[0]);
                buff[0] = 1;
            } else {
                let value = values[usize::from(is_between && is_max)];
                if field.is_nullable() {
                    field.set_notnull(&mut self.r.tables[table].record[0]);
                }
                let status = self.r.eval_item(value, |cx| {
                    cx.save_in_field_no_warnings(value, field, Place::Table(table, 0), true)
                })?;
                let only_spaces = status == TypeConversionStatus::NoteTruncated
                    && field.is_text_key_type()
                    && field.charset.pad_attribute == strings::Pad::PadSpace;
                if status != TypeConversionStatus::Ok && !only_spaces {
                    return Ok(false);
                }
                let row = &self.r.tables[table].record[0];
                let nulls = usize::from(part.null_bit != 0);
                if nulls > 0 {
                    buff[0] = field.is_null(row).into();
                }
                field.get_key_image(row, &mut buff[nulls..], part.length.into());
            }
            if is_field_part {
                if is_between || is_eq {
                    found.flag &= !(NO_MAX_RANGE | NO_MIN_RANGE | NEAR_MAX | NEAR_MIN);
                } else {
                    found.flag &= !(no_end | near_end);
                    found.flag |= if is_strict { near_end } else { 0 };
                }
            }
        } else if is_eq {
            // A second equality on the same column.
            return Ok(if is_null {
                field.is_null(&self.r.tables[table].record[0])
            } else {
                self.r.eval_item(cond, |cx| cx.val_bool(cond))?? == Some(true)
            });
        } else if is_field_part {
            found.flag &= !if is_max { NO_MIN_RANGE } else { NO_MAX_RANGE };
        }
        Ok(true)
    }

    /// `get_index_min_value`, `get_index_max_value`: `false`: there is no such row.
    fn read_end_of_range(
        &mut self,
        id: TableId,
        field: u16,
        found: &EndOfRange,
        is_max: bool,
    ) -> Result<bool, Reported> {
        let table = &mut self.r.tables[id];
        let thd = &mut *self.r.thd;
        let share = table.share.clone();
        let info = &share.keys[found.key as usize];
        let is_covering = share.fields[field as usize].part_of_key >> found.key & 1 != 0;
        table.set_keyread(is_covering);
        let all_columns = table.read_set.clone();
        table.read_set.clear_all();
        if found.parts > 0 {
            table.mark_columns_used_by_index(found.key, found.parts);
        }
        table.read_set.set(field.into());
        let range = |flag| info.range(&found.buff, make_prev_keypart_map(found.parts), flag);
        let result = table.ha_index_init(thd, found.key, true).and_then(|()| {
            use RkeyFunction::*;
            match (is_max, found.length) {
                (true, 0) => table.ha_index_last(thd),
                (false, 0) => table.ha_index_first(thd),
                (true, _) if found.flag & NEAR_MAX != 0 => table.ha_index_read(thd, range(ReadBeforeKey)),
                (true, _) => table.ha_index_read(thd, range(ReadPrefixLastOrPrev)),
                (false, _) if found.flag & NEAR_MIN == 0 => table.ha_index_read(thd, range(ReadKeyOrNext)),
                _ => {
                    let read = table.ha_index_read(thd, range(ReadAfterKey));
                    let (sql_mode, prefix) = (thd.variables.sql_mode, &found.buff[..found.prefix_len]);
                    // Only NULL may be left in the group; it is the answer then.
                    let is_past = match read {
                        Err(HaError::KEY_NOT_FOUND) => true,
                        _ => key_cmp_if_same(sql_mode, &table.record[0], &share.fields, info, prefix),
                    };
                    let is_nullable = share.fields[field as usize].is_nullable();
                    match is_nullable && found.buff[found.prefix_len] == 1 && is_past {
                        true => table.ha_index_read(thd, range(ReadKeyExact)),
                        false => read,
                    }
                }
            }
        });
        table.read_set = all_columns;
        table.set_keyread(false);
        let _ = table.ha_index_or_rnd_end();
        match result {
            Ok(()) => Ok(true),
            Err(HaError::KEY_NOT_FOUND | HaError::END_OF_FILE) => Ok(false),
            Err(e) => Err(table.print_error(thd, e)),
        }
    }

    /// `reckey_in_range`: `true`: the row found is outside of what the condition lets through.
    fn reckey_in_range(
        &mut self,
        is_max: bool,
        table: TableId,
        found: &EndOfRange,
        cond: Option<ItemId>,
    ) -> Result<bool, Reported> {
        let open = &self.r.tables[table];
        let (share, sql_mode) = (&open.share, self.r.thd.variables.sql_mode);
        let (key, prefix) = (&share.keys[found.key as usize], &found.buff[..found.prefix_len]);
        if key_cmp_if_same(sql_mode, &open.record[0], &share.fields, key, prefix) {
            return Ok(true);
        }
        let Some(cond) = cond else {
            return Ok(false);
        };
        if self.r.items[cond].base.const_for_execution() {
            return Ok(self.r.eval_item(cond, |cx| cx.val_bool(cond))?? != Some(true));
        }
        if found.flag & if is_max { NO_MIN_RANGE } else { NO_MAX_RANGE } != 0 {
            return Ok(false);
        }
        self.maxmin_in_range(is_max, self.r.lex[table].map, cond)
    }

    /// `maxmin_in_range`
    fn maxmin_in_range(&mut self, is_max: bool, map: TableMap, cond: ItemId) -> Result<bool, Reported> {
        if let ItemKind::Cond(c) = self.kind(cond) {
            for item in c.list.clone() {
                if self.maxmin_in_range(is_max, map, item)? {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        if self.r.items[cond].base.used_tables & map == 0 {
            return Ok(false);
        }
        let is_less = match self.functype(cond) {
            Some(Functype::Between) => is_max,
            Some(Functype::Lt | Functype::Le) => true,
            Some(Functype::Gt | Functype::Ge) => false,
            _ => return Ok(false),
        };
        let is_between = self.functype(cond) == Some(Functype::Between);
        let constant_first = !self.r.items[self.args(cond)[1]].base.const_for_execution();
        // The end that was looked for holds already.
        if !is_between && is_max == (is_less != constant_first) {
            return Ok(false);
        }
        Ok(self.r.eval_item(cond, |cx| cx.val_bool(cond))?? != Some(true))
    }
}
