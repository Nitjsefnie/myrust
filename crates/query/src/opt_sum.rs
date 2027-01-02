// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/opt_sum.cc (optimize_aggregated_query).

//! COUNT(*), MIN and MAX that need no scan: the engine knows the number of rows, and an index has the least and the greatest value at its ends,
//! or at those of the range that the condition leaves. Not here: COUNT(*) of an engine that has to count, which is read as others are.

use crate::range_optimizer::{NEAR_MAX, NEAR_MIN, NO_MAX_RANGE, NO_MIN_RANGE};
use crate::sql_optimizer::Conditions;
use crate::sql_optimizer::Optimizer;
use errors::HaError;
use handler::*;
use item::item_cmpfunc::ItemFuncBetween;
use item::*;
use session::Reported;
use strings::Pad;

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

/// `Index_lookup` with what goes with it: where in an index the least or greatest value of a column stands.
#[derive(Default)]
struct Endpoint {
    key: u32,
    key_buff: Vec<u8>,
    key_length: usize,
    key_parts: u32,
    /// `NO_MIN_RANGE`, `NEAR_MIN`, …
    range_fl: u32,
    /// Of the parts before the column, or with it if it is equal to a constant
    prefix_len: usize,
    key_part_used: KeyPartMap,
}

impl Optimizer<'_, '_> {
    pub(crate) fn optimize_aggregated_query(&mut self) -> Result<AggregateEvaluated, Reported> {
        let conds = self.j.where_cond;
        let where_tables = conds.map_or(0, |cond| self.r.items[cond].base.used_tables);
        // A subquery is optimized once and may run more often, each time with other rows.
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
            let is_materialized = t.uses_materialization();
            let forced = t.force_index;
            let open = &mut self.r.tables[table];
            tables_filled &= !is_materialized;
            let flags = open.state.cached_table_flags;
            if flags & HA_STATS_RECORDS_IS_EXACT == 0 || !tables_filled || forced {
                delay |= flags & HA_COUNT_ROWS_INSTANT == 0 || forced;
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
                    let nullable = self.r.items[arg].base.nullable;
                    if let Some(count) = conds
                        .filter(|_| !nullable)
                        .map(|c| self.count_of_match(c))
                        .transpose()?
                        .flatten()
                    {
                        constants.push((id, CachedValue::Int(count as i64)));
                        continue;
                    }
                    if conds.is_some() || nullable || inner_tables != 0 || !tables_filled {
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
                        let is_max = functype == Sumfunctype::Max;
                        let map = self.r.lex[self.field_pos(arg).0].map;
                        let end = match inner_tables & map {
                            0 => self.find_key_for_maxmin(is_max, arg, conds)?,
                            _ => None,
                        };
                        let Some(end) = end else {
                            impossible = true;
                            continue;
                        };
                        if !self.read_end_of_index(is_max, arg, &end, conds)? {
                            return Ok(AggregateEvaluated::Empty);
                        }
                        removed_tables |= map;
                    } else if !self.r.items[arg].base.const_for_execution() || conds.is_some() || !exact {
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

    /// The number of rows that the only condition, a MATCH, finds in the only table: its engine knows it once it has searched.
    fn count_of_match(&mut self, cond: ItemId) -> Result<Option<u64>, Reported> {
        let func = match self.functype(cond) {
            Some(Functype::Ft) => cond,
            Some(Functype::Match) => self.args(cond)[0],
            _ => return Ok(None),
        };
        let &[table] = &self.r.lex[self.block].leaf_tables[..] else {
            return Ok(None);
        };
        if self.r.tables[table].state.cached_table_flags & HA_CAN_FULLTEXT_EXT == 0 {
            return Ok(None);
        }
        self.r.items.match_master(func).1.set_hint_flag(FT_NO_RANKING);
        self.r.eval_item(func, |cx| cx.init_search(func))??;
        Ok(Some(self.r.items.match_master(func).1.get_count()))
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

    /// `cond->val_int() == 0`
    fn is_not_true(&mut self, cond: ItemId) -> Result<bool, Reported> {
        Ok(self.r.eval_item(cond, |cx| cx.val_int(cond))??.unwrap_or(0) == 0)
    }

    /// `move_endpoint`: whether the end that stands in the column is outside of this comparison, too.
    fn move_endpoint(&mut self, is_max: bool, cond: ItemId) -> Result<bool, Reported> {
        if self.functype(cond) != Some(Functype::Between) {
            return self.is_not_true(cond);
        }
        let args = self.args(cond);
        let (op, bound) = match is_max {
            true => (Functype::Le, args[2]),
            false => (Functype::Ge, args[1]),
        };
        let mut compare = self.r.items.new_comparison(self.r.thd, op, args[0], bound)?;
        self.r.fix_fields(&mut compare)?;
        self.is_not_true(compare)
    }

    /// `matching_cond`: whether the condition is a conjunction of comparisons of the parts of the key up to `field_part` with constants. The
    /// bound that it has found last stands in the column itself, where the next comparison is tried on it.
    fn matching_cond(
        &mut self,
        is_max: bool,
        end: &mut Endpoint,
        table: TableId,
        field_part: usize,
        cond: ItemId,
    ) -> Result<bool, Reported> {
        if self.r.items[cond].base.used_tables & self.r.lex[table].map == 0 {
            return Ok(true);
        }
        if let ItemKind::Cond(c) = self.kind(cond) {
            let (is_and, list) = (c.is_and, c.list.clone());
            if !is_and {
                return Ok(false);
            }
            for item in list {
                if !self.matching_cond(is_max, end, table, field_part, item)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        let Some(functype) = self.functype(cond) else {
            return Ok(false);
        };
        let is_null = functype == Functype::Isnull;
        let between = functype == Functype::Between;
        let is_strict = matches!(functype, Functype::Lt | Functype::Gt);
        let is_less = matches!(functype, Functype::Lt | Functype::Le);
        let eq_type = match functype {
            Functype::Isnull | Functype::Eq | Functype::Equal | Functype::MultiEq => true,
            Functype::Lt | Functype::Le | Functype::Gt | Functype::Ge => false,
            Functype::Between if self.imp::<ItemFuncBetween>(cond).is_some_and(|b| !b.negated) => false,
            _ => return Ok(false),
        };
        let Some((column, values, is_inverted)) = self.is_simple_predicate(cond) else {
            return Ok(false);
        };
        let mut nulls = false;
        for &value in &values {
            if !self.may_compare_in_index(cond, column, functype, value) {
                return Ok(false);
            }
        }
        for &value in &values {
            nulls |= self.r.eval_item(value, |cx| cx.is_null(value))??;
            if nulls && functype != Functype::Equal {
                return Ok(false);
            }
        }
        // `less_fl`: '<' becomes '>' where the constant comes first.
        let is_less = is_less != (is_inverted && !eq_type);
        let share = self.r.tables[table].share.clone();
        let parts = &share.keys[end.key as usize].key_part[..=field_part];
        let index = self.field_pos(column).1;
        let Some(number) = parts.iter().position(|part| part.field_index == index) else {
            return Ok(false);
        };
        let part = &parts[number];
        let is_field_part = number == field_part;
        if !is_field_part && !eq_type {
            return Ok(false);
        }
        let start: usize = parts[..number].iter().map(|p| usize::from(p.store_length)).sum();
        let bounds = eq_type || between || is_max == is_less;
        let used_before = end.key_part_used;
        if bounds {
            let length = start + usize::from(part.store_length);
            if end.key_length < length {
                (end.key_length, end.key_parts) = (length, number as u32 + 1);
            }
            if end.prefix_len == 0 && number + 1 == field_part {
                end.prefix_len = length;
            }
            if is_field_part && eq_type {
                end.prefix_len = end.key_length;
            }
            end.key_part_used |= 1 << number;
        }
        let is_new = used_before != end.key_part_used;
        // A second condition for a part: one that bounds the same side can be tried, all others are never true anyway.
        if !is_new && (eq_type || end.range_fl == 0) {
            return Ok(false);
        }
        let (no_bound, near) = match is_max {
            true => (NO_MAX_RANGE, NEAR_MAX),
            false => (NO_MIN_RANGE, NEAR_MIN),
        };
        if is_new || is_field_part && bounds && self.move_endpoint(is_max, cond)? {
            let field = &share.fields[index as usize];
            let image = &mut end.key_buff[start..start + usize::from(part.store_length)];
            if is_null || nulls {
                if !field.is_nullable() {
                    return Ok(false);
                }
                field.set_null(self.r.thd, &mut self.r.tables[table].record[0]);
                image[0] = 1;
            } else {
                // A value that does not go in as it is would find other rows; spaces at the end count only where the collation says so.
                let value = values[if between && is_max { 1 } else { 0 }];
                let place = Place::Table(table, 0);
                let saved = self
                    .r
                    .eval_item(value, |cx| cx.save_in_field_no_warnings(value, field, place, true))?;
                let is_padded = field.is_text_key_type() && field.charset.pad_attribute == Pad::PadSpace;
                if !(saved == TypeConversionStatus::Ok || saved == TypeConversionStatus::NoteTruncated && is_padded) {
                    return Ok(false);
                }
                let row = &self.r.tables[table].record[0];
                let null_bytes = usize::from(part.null_bit != 0);
                if null_bytes != 0 {
                    image[0] = field.is_null(row).into();
                }
                field.get_key_image(row, &mut image[null_bytes..], part.length.into());
            }
            if is_field_part {
                if between || eq_type {
                    end.range_fl = 0;
                } else {
                    end.range_fl &= !(no_bound | near);
                    end.range_fl |= if is_strict { near } else { 0 };
                }
            }
        } else if eq_type {
            return Ok(false);
        } else if is_field_part {
            end.range_fl &= !if is_max { NO_MIN_RANGE } else { NO_MAX_RANGE };
        }
        Ok(true)
    }

    /// `find_key_for_maxmin`: an index in order that has the column behind parts that are equal to constants
    fn find_key_for_maxmin(
        &mut self,
        is_max: bool,
        column: ItemId,
        cond: Option<ItemId>,
    ) -> Result<Option<Endpoint>, Reported> {
        let (table, field) = self.field_pos(column);
        let open = &self.r.tables[table];
        if self.r.lex[table].uses_materialization() && !open.materialized {
            return Ok(None);
        }
        let share = open.share.clone();
        if share.fields[field as usize].flags & PART_KEY_FLAG == 0 {
            return Ok(None);
        }
        for (i, key) in share.keys.iter().enumerate() {
            if self.r.lex[table].keys_in_use_for_query >> i & 1 == 0 {
                continue;
            }
            for (number, part) in key.key_part.iter().enumerate() {
                let flags = self.r.tables[table]
                    .file
                    .index_flags(&share, i as u32, number as u32, false);
                if flags & HA_READ_ORDER == 0 {
                    return Ok(None);
                }
                let part_field = &share.fields[part.field_index as usize];
                let is_whole = part_field.flags & BLOB_FLAG == 0 && u32::from(part.length) >= part_field.key_length();
                if part.is_reverse() || !is_whole {
                    break;
                }
                if part.field_index != field {
                    continue;
                }
                let length = key.key_part.iter().map(|p| usize::from(p.store_length)).sum();
                let mut end = Endpoint {
                    key: i as u32,
                    key_buff: vec![0; length],
                    range_fl: NO_MIN_RANGE | NO_MAX_RANGE,
                    ..Endpoint::default()
                };
                if let Some(cond) = cond
                    && !self.matching_cond(is_max, &mut end, table, number, cond)?
                {
                    continue;
                }
                let before = make_prev_keypart_map(number as u32);
                if before & !end.key_part_used != 0 {
                    continue;
                }
                if !is_max && end.key_part_used == before && part.null_bit != 0 {
                    // The first value behind NULL is wanted.
                    end.key_buff[end.key_length] = 1;
                    end.key_length += usize::from(part.store_length);
                    end.key_parts += 1;
                    end.range_fl = end.range_fl & !NO_MIN_RANGE | NEAR_MIN;
                }
                return Ok(Some(end));
            }
        }
        Ok(None)
    }

    /// `get_index_min_value`, `get_index_max_value`, and `reckey_in_range` of what they found: `false` if no row is in the range. The least
    /// value is one that is not NULL, if there is one.
    fn read_end_of_index(
        &mut self,
        is_max: bool,
        column: ItemId,
        end: &Endpoint,
        cond: Option<ItemId>,
    ) -> Result<bool, Reported> {
        let (id, field) = self.field_pos(column);
        let table = &mut self.r.tables[id];
        let thd = &mut *self.r.thd;
        let share = table.share.clone();
        let info = &share.keys[end.key as usize];
        let sql_mode = thd.variables.sql_mode;
        let differs = |table: &Table| {
            let prefix = &end.key_buff[..end.prefix_len];
            key_cmp_if_same(sql_mode, &table.record[0], &share.fields, info, prefix)
        };
        table.set_keyread(share.fields[field as usize].part_of_key >> end.key & 1 != 0);
        let mut columns = Bitmap::new(table.read_set.len());
        std::mem::swap(&mut columns, &mut table.read_set);
        if end.key_parts != 0 {
            table.mark_columns_used_by_index(end.key, end.key_parts);
        }
        table.read_set.set(field.into());
        let map = make_prev_keypart_map(end.key_parts);
        let range = |flag| info.range(&end.key_buff, map, flag);
        let is_missing = |e: &HaError| matches!(*e, HaError::KEY_NOT_FOUND | HaError::END_OF_FILE);
        let read = table.ha_index_init(thd, end.key, true).and_then(|()| {
            let near = end.range_fl & if is_max { NEAR_MAX } else { NEAR_MIN } != 0;
            let flag = match (is_max, near) {
                (true, _) if end.key_length == 0 => return table.ha_index_last(thd),
                (false, _) if end.key_length == 0 => return table.ha_index_first(thd),
                (true, true) => RkeyFunction::ReadBeforeKey,
                (true, false) => RkeyFunction::ReadPrefixLastOrPrev,
                (false, false) => RkeyFunction::ReadKeyOrNext,
                (false, true) => RkeyFunction::ReadAfterKey,
            };
            let read = table.ha_index_read(thd, range(flag));
            // Behind the NULLs comes no value of these parts: then NULL is the least one, if there is a row at all.
            let after_null =
                !is_max && near && share.fields[field as usize].is_nullable() && end.key_buff[end.prefix_len] == 1;
            let is_outside = match &read {
                Ok(()) => after_null && differs(table),
                Err(e) => is_missing(e),
            };
            if after_null && is_outside {
                return table.ha_index_read(thd, range(RkeyFunction::ReadKeyExact));
            }
            read
        });
        table.read_set = columns;
        table.set_keyread(false);
        let _ = table.ha_index_or_rnd_end();
        match read {
            Ok(()) => {}
            Err(e) if is_missing(&e) => return Ok(false),
            Err(e) => return Err(table.print_error(thd, e)),
        }
        if differs(table) {
            return Ok(false);
        }
        let Some(cond) = cond else {
            return Ok(true);
        };
        if self.r.items[cond].base.const_for_execution() {
            return Ok(!self.is_not_true(cond)?);
        }
        if end.range_fl & if is_max { NO_MIN_RANGE } else { NO_MAX_RANGE } != 0 {
            return Ok(true);
        }
        self.maxmin_in_range(is_max, id, cond)
    }

    /// `maxmin_in_range`: whether the value that was found is on the right side of the bound at the other end.
    fn maxmin_in_range(&mut self, is_max: bool, table: TableId, cond: ItemId) -> Result<bool, Reported> {
        if let ItemKind::Cond(c) = self.kind(cond) {
            for item in c.list.clone() {
                if !self.maxmin_in_range(is_max, table, item)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        if self.r.items[cond].base.used_tables & self.r.lex[table].map == 0 {
            return Ok(true);
        }
        let functype = self.functype(cond);
        let is_less = match functype {
            Some(Functype::Between) => return Ok(!self.is_not_true(cond)?),
            Some(Functype::Lt | Functype::Le) => true,
            Some(Functype::Gt | Functype::Ge) => false,
            _ => return Ok(true),
        };
        let is_inverted = !self.r.items[self.args(cond)[1]].base.const_for_execution();
        // A bound on the side where the search began holds already.
        Ok(is_max == (is_less != is_inverted) || !self.is_not_true(cond)?)
    }
}
