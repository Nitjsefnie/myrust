// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/iterators/ref_row_iterators.h, sql/iterators/ref_row_iterators.cc, sql/sql_executor.cc (construct_lookup).

//! Rows that are looked up in an index by values of the tables read before.
//! Not here: pushed joins.

use super::basic_row_iterators::{check, handle_error, table_row_iterator};
use super::{PushedCondition, RowIterator};
use crate::sql_opt_exec_shared::IndexLookup;
use crate::sql_union::RangeOfRow;
use handler::{IndexRead, Inited, RkeyFunction, make_prev_keypart_map};
use item::{EvalContext, ItemId, ItemKind, OpenTables, Place, QueryBlockId, TableId};
use session::Reported;
use std::cell::Cell;
use std::rc::Rc;

/// `construct_lookup` after `impossible_null_ref`: puts the values into the key; `false`: no row can have them.
pub(crate) fn construct_lookup(cx: &mut EvalContext, lookup: &mut IndexLookup) -> Result<bool, Reported> {
    for (i, &item) in lookup.items.iter().enumerate() {
        if lookup.null_rejecting >> i & 1 != 0 && cx.is_null(item)? {
            return Ok(false);
        }
    }
    if let Some(table) = lookup.hash_table {
        return hash_of_items(cx, lookup, table);
    }
    for copy in lookup.key_copy.iter_mut().flatten() {
        if !copy.copy(cx, &mut lookup.key_buff) {
            cx.thd.check_error()?;
            return Ok(false);
        }
    }
    Ok(true)
}

/// `store_key_hash_item`: the key is the hash number that a row of these values has in the table.
fn hash_of_items(cx: &mut EvalContext, lookup: &mut IndexLookup, table: TableId) -> Result<bool, Reported> {
    let share = cx.tables[table].share.clone();
    let mut row = share.new_record();
    let first = cx.tables[table].hidden_field_count as usize;
    for (&item, field) in lookup.items.iter().zip(&share.fields[first..]) {
        let status = cx.save_in_field_no_warnings(item, field, Place::Row(&mut row), true);
        cx.thd.check_error()?;
        use handler::TypeConversionStatus::*;
        if !matches!(status, Ok | NoteTruncated | WarnTruncated | NoteTimeTruncated) {
            return Result::Ok(false);
        }
    }
    let open = &mut cx.tables[table];
    open.record[0].copy_from(&row);
    lookup.key_buff.buf[..8].copy_from_slice(&handler::calc_row_hash(open).to_le_bytes());
    Ok(true)
}

/// `RefIterator`, `RefOrNullIterator`, `EQRefIterator`, `ConstIterator`
pub struct RefIterator {
    pub table: TableId,
    pub lookup: IndexLookup,
    /// The index has all columns that are read.
    pub is_covering: bool,
    pub use_order: bool,
    pub reverse: bool,
    /// One row at most has the value: that of the last one need not be looked up again.
    pub is_unique: bool,
    pub state: RefState,
    pub last_key: Vec<u8>,
    pub pushed: PushedCondition,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RefState {
    #[default]
    First,
    Next,
    /// `null_ref_key`: the rows whose column is NULL come after the others.
    FirstNull,
    NextNull,
    Done,
}

impl RefIterator {
    fn read_first(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        let share = cx.tables[self.table].share.clone();
        let key = &share.keys[self.lookup.key.unwrap() as usize];
        let parts = make_prev_keypart_map(self.lookup.key_parts);
        let how = if self.reverse {
            RkeyFunction::ReadPrefixLast
        } else {
            RkeyFunction::ReadKeyExact
        };
        let range = key.range(&self.lookup.key_buff.buf, parts, how);
        let read = match self.reverse {
            true => cx.tables[self.table].ha_index_read_last(cx.thd, range),
            false => self.pushed.read(cx, self.table, |table, thd, cond| {
                table.ha_index(thd, IndexRead::Key(range), cond)
            }),
        };
        handle_error(cx, self.table, read)
    }

    fn read_next(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        let length = self.lookup.key_length as usize;
        let key = &self.lookup.key_buff.buf[..length];
        let read = if self.reverse {
            let table = &mut cx.tables[self.table];
            table.ha_index_prev(cx.thd).and_then(|()| {
                let index = &table.share.keys[self.lookup.key.unwrap() as usize];
                let fields = &table.share.fields;
                match handler::key_cmp_if_same(cx.thd.variables.sql_mode, &table.record[0], fields, index, key) {
                    true => Err(errors::HaError::END_OF_FILE),
                    false => Ok(()),
                }
            })
        } else {
            self.pushed.read(cx, self.table, |table, thd, cond| {
                table.ha_index(thd, IndexRead::NextSame(key), cond)
            })
        };
        handle_error(cx, self.table, read)
    }

    fn set_null_part(&mut self, null: bool) {
        if let Some(at) = self.lookup.null_ref_key {
            self.lookup.key_buff.buf[at as usize] = null.into();
        }
    }
}

impl RowIterator for RefIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let table = &mut cx.tables[self.table];
        if table.state.inited == Inited::None {
            if self.is_covering {
                table.set_keyread(true);
            }
            let result = table.ha_index_init(cx.thd, self.lookup.key.unwrap(), self.use_order);
            check(cx, self.table, result)?;
        }
        self.state = RefState::First;
        Ok(())
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        loop {
            let found = match self.state {
                RefState::First => {
                    self.state = if self.is_unique { RefState::Done } else { RefState::Next };
                    self.set_null_part(false);
                    if construct_lookup(cx, &mut self.lookup)? {
                        self.read_first(cx)?
                    } else {
                        cx.tables[self.table].set_no_row();
                        false
                    }
                }
                RefState::Next | RefState::NextNull => self.read_next(cx)?,
                RefState::FirstNull => {
                    self.state = RefState::NextNull;
                    self.set_null_part(true);
                    self.read_first(cx)?
                }
                RefState::Done => return Ok(false),
            };
            if found {
                return Ok(true);
            }
            self.state = match self.state {
                RefState::Next if self.lookup.null_ref_key.is_some() => RefState::FirstNull,
                _ => return Ok(false),
            };
        }
    }
    table_row_iterator!();
}

/// `EQRefIterator`: keeps the row while the value stays the same.
pub struct EqRefIterator {
    pub inner: RefIterator,
    pub first: bool,
    /// `TABLE::save_null_flags` of the row that is kept.
    pub null_flags: Vec<u8>,
}

impl RowIterator for EqRefIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        self.first = true;
        let table = &cx.tables[self.inner.table];
        if table.state.inited == Inited::None {
            self.inner.lookup.key_err.set(true);
        }
        self.inner.init(cx)
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        if !std::mem::take(&mut self.first) {
            return Ok(false);
        }
        let table = self.inner.table;
        let length = self.inner.lookup.key_length as usize;
        let possible = construct_lookup(cx, &mut self.inner.lookup)?;
        let key = &self.inner.lookup.key_buff.buf[..length];
        if !possible {
            self.inner.lookup.key_err.set(true);
            cx.tables[table].set_no_row();
            return Ok(false);
        }
        let same = !self.inner.lookup.disable_cache && !self.inner.lookup.key_err.get() && self.inner.last_key == key;
        if same {
            let table = &mut cx.tables[table];
            if table.has_row() {
                // An outer join may have made it a row of NULLs since.
                table.restore_null_flags(&self.null_flags);
                table.null_row = false;
            }
            return Ok(table.has_row());
        }
        self.inner.last_key.clear();
        self.inner.last_key.extend(key);
        let found = self.inner.read_first(cx)?;
        if found {
            self.null_flags.clear();
            self.null_flags.extend(cx.tables[table].null_flags());
        }
        self.inner.lookup.key_err.set(false);
        Ok(found)
    }
    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        self.inner.set_null_row_flag(cx, null_row);
    }
    /// The row may be asked for again.
    fn unlock_row(&mut self, _: &mut EvalContext) {}
}

/// `single_row_index_lookups`: the tables below an iterator whose last row is kept (`key_err`), which it has to tell when it puts other rows
/// into their records.
#[derive(Clone, Debug, Default)]
pub struct SingleRowLookups(pub Vec<(TableId, Rc<Cell<bool>>)>);

impl SingleRowLookups {
    pub fn invalidate(&self) {
        self.0.iter().for_each(|(_, key_err)| key_err.set(true));
    }
    /// Only where the record has a row of NULLs now.
    pub fn invalidate_null_rows(&self, tables: &OpenTables) {
        for (_, key_err) in self.0.iter().filter(|(table, _)| tables[*table].null_row) {
            key_err.set(true);
        }
    }
}

/// `AlternativeIterator`: a lookup, unless a column of the left operand of IN that it is by is NULL: then all rows are looked at.
pub struct AlternativeIterator {
    pub table: TableId,
    pub guards: Vec<(ItemId, usize)>,
    pub source: Box<dyn RowIterator>,
    pub table_scan: Box<dyn RowIterator>,
    pub scans: bool,
    /// `m_last_iterator_inited`
    pub last_scanned: Option<bool>,
}

impl AlternativeIterator {
    fn current(&mut self) -> &mut dyn RowIterator {
        if self.scans {
            &mut *self.table_scan
        } else {
            &mut *self.source
        }
    }
}

impl RowIterator for AlternativeIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        self.scans = self
            .guards
            .iter()
            .any(|&(subquery, col)| match &cx.items[subquery].kind {
                ItemKind::Subselect(s) => !s.guards[col].get(),
                _ => false,
            });
        if self.last_scanned != Some(self.scans) {
            let _ = cx.tables[self.table].ha_index_or_rnd_end();
            self.last_scanned = Some(self.scans);
        }
        self.current().init(cx)
    }
    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        self.current().read(cx)
    }
    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        self.source.set_null_row_flag(cx, null_row);
    }
    fn unlock_row(&mut self, cx: &mut EvalContext) {
        self.current().unlock_row(cx);
    }
}

/// `DynamicRangeIterator`: for each row of the tables before the best range is looked for anew.
pub struct DynamicRangeIterator {
    table: TableId,
    block: QueryBlockId,
    tab: usize,
    rows: RangeOfRow,
}

impl DynamicRangeIterator {
    pub fn new(table: TableId, block: QueryBlockId, tab: usize) -> DynamicRangeIterator {
        DynamicRangeIterator {
            table,
            block,
            tab,
            rows: None,
        }
    }
}

impl RowIterator for DynamicRangeIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        self.rows = None;
        let table = &mut cx.tables[self.table];
        let _ = table.ha_index_or_rnd_end();
        table.set_keyread(false);
        table.close_clones(cx.thd);
        let services = cx.services;
        let found = services.range_of_row(cx, self.block, self.tab)?;
        self.rows = *found.downcast::<RangeOfRow>().expect("the executor puts rows into it");
        self.rows.as_mut().map_or(Ok(()), |rows| rows.init(cx))
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        self.rows.as_mut().map_or(Ok(false), |rows| rows.read(cx))
    }
    table_row_iterator!();
}

/// `FullTextSearchIterator`: the rows that a MATCH finds, the best first if `use_order`.
pub struct FullTextSearchIterator {
    pub table: TableId,
    pub key: u32,
    /// A master.
    pub ft_func: ItemId,
    pub use_order: bool,
}

impl RowIterator for FullTextSearchIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let table = &mut cx.tables[self.table];
        if table.state.inited == Inited::None {
            let result = table.ha_index_init(cx.thd, self.key, self.use_order);
            check(cx, self.table, result)?;
        }
        let func = cx.items.as_match(self.ft_func).expect("the path names one");
        func.score_from_index_scan.set(true);
        let result = cx.tables[self.table].ft_init(cx.thd);
        check(cx, self.table, result)
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        let func = cx.items.as_match(self.ft_func).expect("the path names one");
        let read = match &mut *func.ft_handler.borrow_mut() {
            Some(ft) => cx.tables[self.table].ha_ft_read(cx.thd, &mut **ft),
            None => Err(errors::HaError::WRONG_COMMAND),
        };
        handle_error(cx, self.table, read)
    }
    table_row_iterator!();
}

/// `ConstIterator`: the row was read when the plan was made.
pub struct ConstIterator {
    pub table: TableId,
    pub first: bool,
}

impl RowIterator for ConstIterator {
    fn init(&mut self, _: &mut EvalContext) -> Result<(), Reported> {
        self.first = true;
        Ok(())
    }
    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        Ok(std::mem::take(&mut self.first) && cx.tables[self.table].has_row())
    }
    table_row_iterator!();
}
