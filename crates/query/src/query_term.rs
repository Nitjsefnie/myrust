// Copyright (c) 2022, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/query_term.cc, sql/sql_union.cc (prepare), sql/sql_derived.cc (resolve_derived, setup_materialized_derived),
// sql/sql_tmp_table.cc (create_tmp_field), sql/iterators/composite_iterators.cc (MaterializeIterator).

//! Set operations and derived tables: queries whose rows fill a table, which the query around them reads.
//! shortcut: a derived table is always materialized, port merge_derived for the plans in which it is not; LATERAL is refused.

use crate::filesort::{SortField, make_sortkey};
use crate::iterators::{RowIterator, TableScanIterator};
use crate::sql_lex::*;
use crate::tmp_engine::RowsEngine;
use crate::{Lex, Resolver};
use errors::*;
use handler::{ColumnDefinition, CreateField, FieldType, NOT_NULL_FLAG, Table, TableShare, TmpTableType};
use item::*;
use session::Reported;
use std::collections::HashMap;
use std::sync::Arc;

/// `CONVERT_IF_BIGGER_TO_BLOB`
const CONVERT_IF_BIGGER_TO_BLOB: u32 = 512;

impl Resolver<'_> {
    /// `create_tmp_field`: a column for the values of an item.
    fn create_tmp_field(&mut self, item: ItemId, name: &str) -> Result<CreateField, Reported> {
        let base = self.items[item].base.clone();
        let is_column = matches!(self.items[self.items.real_item(item)].kind, ItemKind::Field(_));
        if let Some(field) = self.items.field_of(item).filter(|_| is_column).cloned() {
            let mut column = CreateField::from_field(self.thd, &field, None)?;
            column.field_name = name.to_owned();
            column.is_nullable = base.nullable;
            column.flags &= !(NOT_NULL_FLAG | handler::AUTO_INCREMENT_FLAG);
            column.auto_flags = 0;
            return Ok(column);
        }
        // `tmp_table_field_from_field_type`
        let cs = base.collation.collation;
        let data_type = self.items.real_data_type(item);
        let long = base.max_length / cs.mbmaxlen > CONVERT_IF_BIGGER_TO_BLOB;
        let field_type = match data_type {
            FieldType::Decimal | FieldType::Newdecimal => FieldType::Newdecimal,
            FieldType::Time => FieldType::Time2,
            FieldType::Datetime => FieldType::Datetime2,
            FieldType::Timestamp => FieldType::Timestamp2,
            FieldType::Newdate => FieldType::Date,
            FieldType::Bool => FieldType::Tiny,
            FieldType::Null | FieldType::Invalid => FieldType::String,
            FieldType::Varchar | FieldType::VarString | FieldType::String if long => FieldType::LongBlob,
            FieldType::VarString => FieldType::Varchar,
            other => other,
        };
        let length = match field_type {
            FieldType::Varchar | FieldType::String | FieldType::Enum | FieldType::Set => base.max_length / cs.mbmaxlen,
            _ => base.max_length,
        };
        let mut column = CreateField::init_for_tmp_table(
            field_type,
            length,
            base.decimals.into(),
            base.nullable,
            base.unsigned_flag,
            0,
            name,
        );
        column.charset = cs;
        column.interval = self.items.typelib(item).cloned();
        Ok(column)
    }

    /// `create_tmp_table`: the table that `id` is in the query, with a column for each of the items.
    fn create_result_table(&mut self, id: TableId, items: &[ItemId], names: &[Box<[u8]>]) -> Result<(), Reported> {
        let mut columns = Vec::with_capacity(items.len());
        for (&item, name) in items.iter().zip(names) {
            columns.push(self.create_tmp_field(item, &String::from_utf8_lossy(name))?);
        }
        let definitions = columns.iter().map(|c| ColumnDefinition::from_create_field(self.thd, c));
        let definitions = definitions.collect::<Result<Vec<_>, _>>()?;
        let share = TableShare {
            table_name: String::from_utf8_lossy(&self.lex[id].alias).into_owned(),
            tmp_table: TmpTableType::Internal,
            ..TableShare::new(Arc::new(RowsEngine))
        };
        let share = share.from_definition(self.thd, definitions, &[])?;
        let mut table = Table::open(self.thd, Arc::new(share), handler::HA_OPEN_INTERNAL_TABLE)?;
        table.use_all_columns();
        let place = id.0 as usize;
        if self.tables.tables.len() <= place {
            self.tables.tables.resize_with(place + 1, || None);
        }
        self.tables.tables[place] = Some(Box::new(table));
        self.lex[id].effective_algorithm = ViewAlgorithm::Temptable;
        Ok(())
    }

    /// A temporary table for rows of these items that no name in the statement means.
    pub fn new_result_table(&mut self, items: &[ItemId]) -> Result<TableId, Reported> {
        let id = self.lex.add_table_ref(TableRef {
            query_block: self.lex.current_query_block,
            internal_tmp_table: true,
            ..Default::default()
        });
        let names: Vec<_> = (0..items.len()).map(|i| i.to_string().into_bytes().into()).collect();
        self.create_result_table(id, items, &names)?;
        Ok(id)
    }

    pub fn visible_fields(&self, block: QueryBlockId) -> Vec<ItemId> {
        let fields = self.lex[block].fields.iter().copied();
        fields.filter(|&f| !self.items[f].base.hidden).collect()
    }

    /// `Table_ref::resolve_derived`, `setup_materialized_derived`
    pub(crate) fn resolve_derived(&mut self, table: TableId) -> Result<(), Reported> {
        let expression = self.lex[table].derived.expect("the caller looked");
        if self.lex[expression].m_lateral_deps != 0 {
            return Err(self.not_supported("LATERAL"));
        }
        if self.lex[table].is_view {
            return Err(self.not_supported("a view"));
        }
        if !self.lex[expression].prepared {
            self.lex[expression].derived_table = Some(table);
            self.prepare_expression(expression, 0, 0)?;
        }
        let result = self.lex.global_parameters(expression);
        let items = self.visible_fields(result);
        let names = match &self.lex[table].derived_column_names {
            Some(names) if names.len() != items.len() => {
                return Err(self.thd.my_error(ER_VIEW_WRONG_LIST, &[]));
            }
            Some(names) => names.clone(),
            None => {
                let names = items.iter().map(|&i| self.items[i].base.item_name.as_bytes().into());
                names.collect()
            }
        };
        for (i, name) in names.iter().enumerate() {
            if names[..i].iter().any(|n| crate::same_name(n, name)) {
                return Err(self.thd.my_error(ER_DUP_FIELDNAME, &[(&**name).into()]));
            }
        }
        self.create_result_table(table, &items, &names)
    }

    /// `Query_expression::prepare_query_term`: the operands first, then the table of their rows and the block that orders and limits them.
    pub(crate) fn prepare_query_term(
        &mut self,
        term: QueryTermId,
        added_options: u64,
        removed_options: u64,
    ) -> Result<(), Reported> {
        let block = self.lex[term].query_block;
        let session = self.thd.variables.option_bits;
        self.lex[block].make_active_options(session, added_options, removed_options);
        if self.lex[term].term_type == QueryTermType::QueryBlock {
            self.lex.current_query_block = Some(block);
            return self.prepare_block(block);
        }
        let children = self.lex[term].children.clone();
        let mut columns: Vec<Vec<ItemId>> = Vec::new();
        for &child in &children {
            self.prepare_query_term(
                child,
                added_options | session::query_options::SELECT_NO_UNLOCK,
                removed_options,
            )?;
            let fields = self.visible_fields(self.lex[child].query_block);
            if columns.first().is_some_and(|first| first.len() != fields.len()) {
                return Err(self.thd.my_error(ER_WRONG_NUMBER_OF_COLUMNS_IN_SELECT, &[]));
            }
            columns.push(fields);
        }
        // `prepare_type_holders`
        let mut types = Vec::new();
        for i in 0..columns[0].len() {
            let mut of_column: Vec<ItemId> = columns.iter().map(|c| c[i]).collect();
            let first = &self.items[of_column[0]].base;
            let mut base = ItemBase {
                item_name: first.item_name.clone(),
                fixed: true,
                ..Default::default()
            };
            base.collation = first.collation;
            self.items_context()
                .aggregate_type(&mut base, "UNION", &mut of_column)?;
            base.nullable = of_column.iter().any(|&c| self.items[c].base.nullable);
            types.push(self.items.add(Item {
                base,
                kind: ItemKind::TypeHolder(of_column[0]),
            }));
        }
        let names: Vec<Box<[u8]>> = types
            .iter()
            .map(|&t| self.items[t].base.item_name.as_bytes().into())
            .collect();
        self.lex.table_refs.push(TableRef {
            query_block: Some(block),
            internal_tmp_table: true,
            set_operation: Some(term),
            ..Default::default()
        });
        let table = TableId(self.lex.table_refs.len() as u32 - 1);
        self.create_result_table(table, &types, &names)?;
        self.lex[term].types = types;
        self.lex[term].result_table = Some(table);
        let context = self.lex[block].context.expect("every block has one");
        let c = &mut self.lex[context];
        c.table_list = Some(table);
        (c.first_name_resolution_table, c.last_name_resolution_table) = (Some(table), Some(table));
        c.resolve_in_select_list = true;
        self.lex[table].join_list = JoinList::Block(block);
        self.lex[block].table_list = vec![table];
        self.lex[block].table_nest = vec![table];
        self.lex[table].set_tableno(0);
        let fields = (0..names.len() as u16).map(|i| self.new_field_item(context, table, i));
        self.lex[block].fields = fields.collect();
        self.lex.current_query_block = Some(block);
        self.prepare_block(block)
    }
}

/// `MaterializeIterator`: fills a table with the rows of a derived table's query or of the operands of a set operation, then reads it.
pub struct MaterializeIterator {
    pub table: TableId,
    pub operands: Vec<Operand>,
    pub operation: Option<QueryTermType>,
    /// `last_distinct`, `first_distinct` of the operation.
    pub last_distinct: usize,
    pub first_distinct: usize,
    /// The columns of the table.
    pub columns: Vec<ItemId>,
    /// The rows may be others the next time.
    pub rematerialize: bool,
    pub scan: TableScanIterator,
}

/// A query whose rows go into the table, and what it selects.
pub struct Operand {
    pub source: Box<dyn RowIterator>,
    pub fields: Vec<ItemId>,
}

impl MaterializeIterator {
    /// For a table of `lex` that is filled by queries; `None`: it is another one.
    pub(crate) fn new(lex: &Lex, tables: &OpenTables, table: TableId, items: &[ItemId]) -> Option<MaterializeIterator> {
        let t = &lex[table];
        let operand = |expression: Option<QueryExpressionId>, block: QueryBlockId| {
            let path = match expression {
                Some(e) => lex[e].root_access_path.as_ref(),
                None => lex[block].join.as_ref().and_then(|j| j.root_access_path.as_ref()),
            };
            Operand {
                source: path.expect("it was optimized").create_iterator(lex, tables, block),
                fields: lex[block].fields.clone(),
            }
        };
        let (mut operands, mut operation) = (Vec::new(), None);
        let (mut last_distinct, mut first_distinct) = (0, usize::MAX);
        let expression;
        if let Some(term) = t.set_operation {
            let term = &lex[term];
            operands.extend(term.children.iter().map(|&c| operand(None, lex[c].query_block)));
            (operation, last_distinct, first_distinct) =
                (Some(term.term_type), term.last_distinct, term.first_distinct);
            expression = lex[term.query_block].master?;
        } else {
            expression = t.derived?;
            operands.push(operand(Some(expression), lex.global_parameters(expression)));
        }
        Some(MaterializeIterator {
            table,
            operands,
            operation,
            last_distinct,
            first_distinct,
            columns: items.to_vec(),
            rematerialize: lex[expression].uncacheable != 0,
            scan: TableScanIterator { table },
        })
    }

    fn fill(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let result = cx.tables[self.table].ha_delete_all_rows(cx.thd);
        crate::iterators::check(cx, self.table, result)?;
        let visible = self.columns.iter().copied().filter(|&c| !cx.items[c].base.hidden);
        let keys: Vec<_> = visible.map(|item| SortField { item, reverse: false }).collect();
        // The rows in the order in which they came first, and how many of each there are in the result so far, and in this operand.
        let mut places: HashMap<Vec<u8>, usize> = HashMap::new();
        let mut counts: Vec<(u64, u64)> = Vec::new();
        let mut rows = Vec::new();
        for (i, operand) in self.operands.iter_mut().enumerate() {
            let fields: Vec<_> = operand
                .fields
                .iter()
                .copied()
                .filter(|&f| !cx.items[f].base.hidden)
                .collect();
            let distinct = match self.operation {
                None => false,
                Some(QueryTermType::Union) => self.last_distinct > 0 && i <= self.last_distinct,
                Some(QueryTermType::Unary) => false,
                Some(_) => true,
            };
            operand.source.init(cx)?;
            while operand.source.read(cx)? {
                cx.thd.check_killed()?;
                store_row(cx, self.table, &fields)?;
                if !distinct {
                    let write = cx.tables[self.table].ha_write_row(cx.thd);
                    crate::iterators::check(cx, self.table, write)?;
                    continue;
                }
                let mut key = Vec::new();
                make_sortkey(cx, &keys, &mut key)?;
                let new = counts.len();
                let place = *places.entry(key).or_insert(new);
                if place == new {
                    counts.push((0, 0));
                    rows.push(cx.tables[self.table].record[0].clone());
                    if self.operation == Some(QueryTermType::Union) {
                        let write = cx.tables[self.table].ha_write_row(cx.thd);
                        crate::iterators::check(cx, self.table, write)?;
                    }
                }
                counts[place].1 += 1;
            }
            let distinct_here = self.first_distinct <= i || self.last_distinct >= i && i > 0;
            for (total, of_operand) in &mut counts {
                let n = std::mem::take(of_operand);
                *total = match self.operation {
                    _ if i == 0 => n,
                    Some(QueryTermType::Intersect) if distinct_here => (*total).min(n).min(1),
                    Some(QueryTermType::Intersect) => (*total).min(n),
                    Some(QueryTermType::Except) if distinct_here => u64::from(*total > 0 && n == 0),
                    Some(QueryTermType::Except) => total.saturating_sub(n),
                    _ => 0,
                };
            }
        }
        if matches!(self.operation, Some(QueryTermType::Intersect | QueryTermType::Except)) {
            for (row, (count, _)) in rows.into_iter().zip(counts) {
                cx.tables[self.table].record[0].copy_from(&row);
                for _ in 0..count {
                    let write = cx.tables[self.table].ha_write_row(cx.thd);
                    crate::iterators::check(cx, self.table, write)?;
                }
            }
        }
        cx.tables[self.table].materialized = true;
        Ok(())
    }
}

/// Puts the values of a query into the record of the table.
pub fn store_row(cx: &mut EvalContext, table: TableId, fields: &[ItemId]) -> Result<(), Reported> {
    let share = cx.tables[table].share.clone();
    for (&item, field) in fields.iter().zip(&share.fields) {
        let _ = cx.save_in_field_no_warnings(item, field, Place::Table(table, 0), false);
        cx.thd.check_error()?;
    }
    Ok(())
}

impl RowIterator for MaterializeIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        if self.rematerialize || !cx.tables[self.table].materialized {
            self.fill(cx)?;
        }
        self.scan.init(cx)
    }
    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        self.scan.read(cx)
    }
    fn set_null_row_flag(&mut self, cx: &mut EvalContext, null_row: bool) {
        self.scan.set_null_row_flag(cx, null_row);
    }
    fn unlock_row(&mut self, _: &mut EvalContext) {}
}
