// Copyright (c) 2018, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/iterators/sorting_iterator.h, sql/iterators/sorting_iterator.cc, sql/filesort.h.

//! Sorting: `filesort` with the items to sort by and the iterator that gives the rows.

use super::{RowIterator, SingleRowLookups};
use filesort::{SortSource, SortTables, SortValue, SortedRows};
use handler::{FieldType, ItemResult, Table};
use item::{EvalContext, ItemId, ItemKind, Items, OpenTables, SqlString, TableId};
use session::{Reported, Thd};

/// `Filesort`: what to sort by, how many rows are wanted, and whose rows.
#[derive(Clone, Debug)]
pub struct Filesort {
    pub order: Vec<SortField>,
    pub limit: u64,
    pub tables: Vec<TableId>,
    /// Of rows with the same key only the first stays.
    pub remove_duplicates: bool,
    pub force_sort_rowids: bool,
    /// `is_fulltext_searched` of a table: MATCH asks the engine for the row it has read last, so that each row has to be read again.
    pub fulltext_searched: bool,
    /// The MATCHes of the query block.
    pub ft_funcs: Vec<ItemId>,
}

/// `st_sort_field`
#[derive(Clone, Copy, Debug)]
pub struct SortField {
    pub item: ItemId,
    pub reverse: bool,
}

pub(super) struct Tables<'a>(pub &'a mut OpenTables, pub &'a [TableId]);

impl SortTables for Tables<'_> {
    fn table_count(&self) -> usize {
        self.1.len()
    }
    fn table(&self, number: usize) -> &Table {
        &self.0[self.1[number]]
    }
    fn table_mut(&mut self, number: usize) -> &mut Table {
        &mut self.0[self.1[number]]
    }
}

/// In which type an item is sorted: dates and times and what lies behind an ENUM are numbers.
fn sorted_as(items: &Items, id: ItemId) -> ItemResult {
    let field = matches!(&items[id].kind, ItemKind::Field(_))
        .then(|| items.field_of(id))
        .flatten();
    let is_enum = field.is_some_and(|f| matches!(f.real_type(), FieldType::Enum | FieldType::Set));
    if is_enum || items[id].base.is_temporal() {
        ItemResult::Int
    } else {
        items[id].result_type()
    }
}

impl Filesort {
    /// The `Filesort` of crate `filesort`.
    fn make(&self, items: &Items) -> filesort::Filesort {
        let field = |f: &SortField| {
            let base = &items[f.item].base;
            filesort::SortField {
                result_type: sorted_as(items, f.item),
                field_type: base.data_type,
                max_length: base.max_length,
                decimals: base.decimals,
                is_unsigned: base.unsigned_flag,
                charset: base.collation.collation,
                max_char_length: base.max_char_length(),
                maybe_null: base.nullable,
                reverse: f.reverse,
                ..filesort::SortField::default()
            }
        };
        let order = self.order.iter().map(field).collect();
        filesort::Filesort::new(order, self.limit, self.remove_duplicates, self.force_sort_rowids)
    }

    /// `using_addon_fields`: whole rows are sorted, so that they need not be read again.
    pub fn using_addon_fields(&self, items: &Items, tables: &mut OpenTables) -> bool {
        self.make(items)
            .using_addon_fields(&Tables(tables, &self.tables), self.fulltext_searched)
    }
}

/// The rows of an iterator, for the sort.
struct Source<'a, 'c> {
    cx: &'a mut EvalContext<'c>,
    source: &'a mut dyn RowIterator,
    filesort: &'a Filesort,
    sort_positions: bool,
}

impl SortTables for Source<'_, '_> {
    fn table_count(&self) -> usize {
        self.filesort.tables.len()
    }
    fn table(&self, number: usize) -> &Table {
        &self.cx.tables[self.filesort.tables[number]]
    }
    fn table_mut(&mut self, number: usize) -> &mut Table {
        &mut self.cx.tables[self.filesort.tables[number]]
    }
}

impl SortSource for Source<'_, '_> {
    fn thd(&mut self) -> &mut Thd {
        self.cx.thd
    }

    fn read(&mut self) -> Result<bool, Reported> {
        let found = self.source.read(self.cx)?;
        self.cx.thd.check_error()?;
        if found && self.sort_positions {
            for &id in &self.filesort.tables {
                let table = &mut self.cx.tables[id];
                if !(table.nullable && table.null_row) {
                    table.position();
                }
            }
        }
        Ok(found)
    }

    fn value(
        &mut self,
        number: usize,
        field: &filesort::SortField,
        text: &mut SqlString,
    ) -> Result<SortValue, Reported> {
        let item = self.filesort.order[number].item;
        let cx = &mut *self.cx;
        let value = match field.result_type {
            ItemResult::Int => {
                let value = match field.field_type {
                    FieldType::Time => cx.val_time(item)?.map(|t| t.for_comparison()),
                    FieldType::Date => cx.val_date(item, 0)?.map(|d| i64::from(d.for_comparison())),
                    FieldType::Datetime | FieldType::Timestamp => cx.val_date_temporal(item)?,
                    _ => cx.val_int(item)?,
                };
                value.map(SortValue::Int)
            }
            ItemResult::Real => cx.val_real(item)?.map(SortValue::Real),
            ItemResult::Decimal => cx.val_decimal(item)?.map(SortValue::Decimal),
            _ => cx.val_str(item, text)?.map(|()| SortValue::Str),
        };
        cx.thd.check_error()?;
        Ok(value.unwrap_or(SortValue::Null))
    }

    fn json_sort_key(&mut self, number: usize, to: &mut [u8], hash: &mut u64) -> Result<Option<usize>, Reported> {
        self.cx.json_sort_key(self.filesort.order[number].item, to, hash)
    }
}

/// `SortingIterator`
pub struct SortingIterator {
    source: Box<dyn RowIterator>,
    filesort: Filesort,
    rows_estimate: f64,
    single_row_lookups: SingleRowLookups,
    sort: Option<filesort::Filesort>,
    rows: SortedRows,
}

impl SortingIterator {
    pub fn new(
        source: Box<dyn RowIterator>,
        filesort: Filesort,
        rows_estimate: f64,
        single_row_lookups: SingleRowLookups,
    ) -> SortingIterator {
        SortingIterator {
            source,
            filesort,
            rows_estimate,
            single_row_lookups,
            sort: None,
            rows: SortedRows::default(),
        }
    }
}

impl RowIterator for SortingIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        self.rows.end(&mut Tables(cx.tables, &self.filesort.tables));
        let sort = self.sort.get_or_insert_with(|| self.filesort.make(cx.items));
        let with_columns = sort.using_addon_fields(
            &Tables(cx.tables, &self.filesort.tables),
            self.filesort.fulltext_searched,
        );
        if !with_columns {
            for &t in &self.filesort.tables {
                cx.tables[t].prepare_for_position();
            }
        }
        self.single_row_lookups.invalidate();
        self.source.init(cx)?;
        let estimate = match self.rows_estimate {
            n if n < 0.0 || n >= u64::MAX as f64 => handler::HA_POS_ERROR,
            n => n as u64,
        };
        let mut source = Source {
            cx,
            source: &mut *self.source,
            filesort: &self.filesort,
            sort_positions: !with_columns,
        };
        let (result, _) = sort.sort(&mut source, estimate)?;
        self.rows = SortedRows::new(result);
        // `EndFullTextIndexScan`: from now on the rows come in another order.
        for &id in &self.filesort.ft_funcs {
            let func = cx.items.as_match(id).expect("the list has nothing else");
            if func.table_ref.get().is_some_and(|t| self.filesort.tables.contains(&t)) {
                func.score_from_index_scan.set(false);
            }
        }
        self.rows
            .init(cx.thd, &mut Tables(cx.tables, &self.filesort.tables), Some(sort))
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        let tables = &mut Tables(cx.tables, &self.filesort.tables);
        let found = self.rows.read(cx.thd, tables, self.sort.as_ref())?;
        if found {
            for &t in &self.filesort.tables {
                let table = &mut cx.tables[t];
                table.set_found_row();
                // UPDATE and DELETE ask where the row stands.
                if self.filesort.force_sort_rowids && !(table.nullable && table.null_row) {
                    table.position();
                }
            }
        }
        Ok(found)
    }
    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        self.source.set_null_row_flag(cx, null_row);
    }
    fn unlock_row(&mut self, _: &mut EvalContext) {}
}

/// How rows are put aside: those that IN, ANY and ALL compare with.
pub struct SavedRows {
    tables: crate::pack_rows::TableCollection,
}

impl SavedRows {
    pub fn new(tables: crate::pack_rows::TableCollection) -> SavedRows {
        SavedRows { tables }
    }
    pub fn store(&self, cx: &EvalContext) -> Vec<u8> {
        let mut row = Vec::new();
        self.tables.store(cx.tables, &mut row);
        row
    }
    pub fn load(&self, cx: &mut EvalContext, row: &[u8]) {
        self.tables.load(cx.thd, cx.tables, row);
    }
}
