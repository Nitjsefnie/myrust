// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/opt_sum.cc (optimize_aggregated_query).

//! COUNT(*), MIN and MAX that need no scan: the engine knows the number of rows, and an index has the least and the greatest value at its ends.
//! Not here: MIN and MAX under a condition (`matching_cond`), and COUNT(*) of an engine that has to count: these are read as others are.

use crate::sql_optimizer::Optimizer;
use errors::HaError;
use handler::*;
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

impl Optimizer<'_, '_> {
    pub(crate) fn optimize_aggregated_query(&mut self) -> Result<AggregateEvaluated, Reported> {
        if self.j.where_cond.is_some() || !self.r.lex[self.block].sj_nests.is_empty() {
            return Ok(AggregateEvaluated::Regular);
        }
        let (mut row_count, mut exact, mut tables_filled) = (1u64, true, true);
        let (mut delay, mut delayed) = (false, false);
        let (mut inner_tables, mut used_tables, mut removed_tables) = (0, 0, 0);
        for table in self.r.lex[self.block].leaf_tables.clone() {
            let t = &self.r.lex[table];
            if self.r.lex.is_inner_table_of_outer_join(table) {
                inner_tables |= t.map;
            } else {
                used_tables |= t.map;
            }
            let is_materialized = t.uses_materialization();
            let open = &mut self.r.tables[table];
            tables_filled &= !is_materialized;
            let flags = open.state.cached_table_flags;
            if flags & HA_STATS_RECORDS_IS_EXACT == 0 || !tables_filled {
                delay |= flags & HA_COUNT_ROWS_INSTANT == 0;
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
                    if self.r.items[arg].base.nullable || inner_tables != 0 || !tables_filled {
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
                        let key = self.key_for_min_max(table, field).filter(|_| inner_tables & map == 0);
                        let Some(key) = key else {
                            impossible = true;
                            continue;
                        };
                        let is_max = functype == Sumfunctype::Max;
                        if !self.read_end_of_index(table, key, is_max)? {
                            return Ok(AggregateEvaluated::Empty);
                        }
                        removed_tables |= map;
                    } else if !self.r.items[arg].base.const_for_execution() || !exact {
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

    /// `find_key_for_maxmin`, without a condition: an index in order that begins with all of the column.
    fn key_for_min_max(&self, table: TableId, field: u16) -> Option<u32> {
        let open = &self.r.tables[table];
        if self.r.lex[table].uses_materialization() && !open.materialized {
            return None;
        }
        let column = &open.share.fields[field as usize];
        for (i, key) in open.share.keys.iter().enumerate() {
            if self.r.lex[table].keys_in_use_for_query >> i & 1 == 0 {
                continue;
            }
            if open.file.index_flags(&open.share, i as u32, 0, false) & HA_READ_ORDER == 0 {
                return None;
            }
            let part = &key.key_part[0];
            let whole = column.flags & BLOB_FLAG == 0 && u32::from(part.length) >= column.key_length();
            if part.field_index == field && !part.is_reverse() && whole {
                return Some(i as u32);
            }
        }
        None
    }

    /// `get_index_min_value`, `get_index_max_value`: `false`: the table is empty. The least value is one that is not NULL, if there is one.
    fn read_end_of_index(&mut self, id: TableId, key: u32, is_max: bool) -> Result<bool, Reported> {
        let table = &mut self.r.tables[id];
        let thd = &mut *self.r.thd;
        let info = table.share.keys[key as usize].clone();
        let part = &info.key_part[0];
        let null_key = {
            let mut bytes = vec![0; part.store_length.into()];
            bytes[0] = 1;
            bytes
        };
        table.set_keyread(self.r.lex[id].covering_keys >> key & 1 != 0);
        let read = table.ha_index_init(thd, key, true).and_then(|()| {
            if is_max {
                return table.ha_index_last(thd);
            }
            if part.null_bit == 0 {
                return table.ha_index_first(thd);
            }
            match table.ha_index_read(thd, info.range(&null_key, 1, RkeyFunction::ReadAfterKey)) {
                Err(HaError::KEY_NOT_FOUND | HaError::END_OF_FILE) => {
                    table.ha_index_read(thd, info.range(&null_key, 1, RkeyFunction::ReadKeyExact))
                }
                read => read,
            }
        });
        table.set_keyread(false);
        let _ = table.ha_index_or_rnd_end();
        match read {
            Ok(()) => Ok(true),
            Err(HaError::KEY_NOT_FOUND | HaError::END_OF_FILE) => Ok(false),
            Err(e) => Err(table.print_error(thd, e)),
        }
    }
}
