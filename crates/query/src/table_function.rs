// Copyright (c) 2017, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/table_function.h, sql/table_function.cc, sql/sql_derived.cc (setup_table_function),
// sql/parse_tree_nodes.cc (PT_table_factor_function, PT_json_table_column…), sql/iterators/composite_iterators.cc
// (MaterializedTableFunctionIterator).

//! `JSON_TABLE`: a table whose rows are found in a document.

use crate::create_field::field_of_type;
use crate::iterators::{RowIterator, check, move_to_disk};
use crate::parse_tree_nodes::{NewTable, ParseContext};
use crate::sql_lex::ViewAlgorithm;
use crate::{Resolver, same_name};
use errors::*;
use handler::{
    CreateField, Field, FieldPlace, FieldType, ThrLockType, UNSIGNED_FLAG, create_tmp_table_from_fields, json_error,
};
use item::MarkColumns;
use item::{EvalContext, ItemId, Printer, TableId};
use json::{JsonDom, JsonPath, JsonRef, JsonType, JsonWrapper};
use parser::{JsonOnResponse, JsonTableColumnKind, PtJsonTableColumn, PtTableFactorFunction};
use session::query_options::SELECT_SMALL_RESULT;
use session::{InternalErrorHandler, Reported, Severity, SqlCondition};
use std::sync::Arc;
use strings::SqlString;

const MAX_NESTED_PATH: u32 = 16;
const FUNC_NAME: &str = "json_table";

/// `Json_on_response_type`, with the value behind DEFAULT
#[derive(Clone, Debug)]
enum OnResponse {
    Error,
    NullValue,
    Default(ItemId, Arc<JsonDom>),
    Implicit,
}

/// `Json_table_column`. A field is named by its place in the table.
#[derive(Clone, Debug)]
enum JsonTableColumn {
    Ordinality {
        field: usize,
    },
    Path {
        field: usize,
        path: JsonPath,
        path_string: ItemId,
        on_empty: OnResponse,
        on_error: OnResponse,
    },
    Exists {
        field: usize,
        path: JsonPath,
        path_string: ItemId,
    },
    Nested(NestedPath),
}

#[derive(Clone, Debug)]
struct NestedPath {
    path: JsonPath,
    path_string: ItemId,
    columns: Vec<JsonTableColumn>,
}

/// `Table_function_json`
#[derive(Clone, Debug)]
pub struct TableFunctionJson {
    pub source: ItemId,
    root: NestedPath,
    /// `m_vt_list`
    fields: Vec<CreateField>,
}

impl Resolver<'_> {
    /// `PT_table_factor_function::do_contextualize`
    pub(crate) fn contextualize_table_function(
        &mut self,
        pc: &mut ParseContext,
        node: PtTableFactorFunction,
    ) -> Result<TableId, Reported> {
        let source = self.itemize(pc, node.expr)?;
        let alias = node.table_alias.to_vec();
        let mut made = Columns {
            fields: Vec::new(),
            nested_paths: 0,
            alias: &alias,
        };
        let root = self.nested_path(pc, node.path, node.nested_columns, &mut made)?;
        let fields = made.fields;
        for (i, field) in fields.iter().enumerate() {
            let is_same = |f: &CreateField| same_name(f.field_name.as_bytes(), field.field_name.as_bytes());
            if fields[..i].iter().any(is_same) {
                return Err(self.thd.my_error(ER_DUP_FIELDNAME, &[(&field.field_name).into()]));
            }
        }
        let new = NewTable {
            alias: Some(alias[..].into()),
            lock_type: ThrLockType::Read,
            is_table_function: true,
            ..NewTable::default()
        };
        let table = self.add_table_to_list(pc.select, new)?;
        self.lex[table].table_function = Some(Box::new(TableFunctionJson { source, root, fields }));
        self.lex.add_joined_table(pc.select, table);
        Ok(table)
    }

    /// A path or a DEFAULT: always a literal.
    fn literal(&mut self, pc: &mut ParseContext, expr: parser::Expr) -> Result<(ItemId, SqlString), Reported> {
        let mut item = self.itemize(pc, expr)?;
        self.fix_fields(&mut item)?;
        let mut text = SqlString::default();
        self.eval(|cx| cx.val_str(item, &mut text))?;
        Ok((item, text))
    }

    fn json_path(&mut self, pc: &mut ParseContext, expr: parser::Expr) -> Result<(ItemId, JsonPath), Reported> {
        let (item, text) = self.literal(pc, expr)?;
        let path = self.eval(|cx| cx.parse_path(&text, false))?;
        Ok((item, path))
    }

    /// `init_json_table_col_lists`
    fn nested_path(
        &mut self,
        pc: &mut ParseContext,
        path: parser::Expr,
        columns: Vec<PtJsonTableColumn>,
        made: &mut Columns,
    ) -> Result<NestedPath, Reported> {
        made.nested_paths += 1;
        if made.nested_paths >= MAX_NESTED_PATH {
            let args = [MAX_NESTED_PATH.into(), made.alias.into()];
            return Err(self.thd.my_error(ER_JT_MAX_NESTED_PATH, &args));
        }
        let (path_string, path) = self.json_path(pc, path)?;
        let mut all = Vec::with_capacity(columns.len());
        for column in columns {
            let field = made.fields.len();
            all.push(match column.kind {
                JsonTableColumnKind::ForOrdinality { name } => {
                    made.fields.push(self.json_table_field(&name, None)?);
                    JsonTableColumn::Ordinality { field }
                }
                JsonTableColumnKind::WithPath(column) => {
                    let column = *column;
                    let new = self.json_table_field(&column.name, Some((&column.column_type, column.collation)))?;
                    let takes_all = new.sql_type == FieldType::Json;
                    made.fields.push(new);
                    let (path_string, path) = self.json_path(pc, column.path)?;
                    if column.exists {
                        all.push(JsonTableColumn::Exists {
                            field,
                            path,
                            path_string,
                        });
                        continue;
                    }
                    JsonTableColumn::Path {
                        field,
                        path,
                        path_string,
                        on_empty: self.on_response(pc, column.on_empty, takes_all, &column.name)?,
                        on_error: self.on_response(pc, column.on_error, takes_all, &column.name)?,
                    }
                }
                JsonTableColumnKind::WithNestedPath { path, nested_columns } => {
                    JsonTableColumn::Nested(self.nested_path(pc, path, nested_columns, made)?)
                }
            });
        }
        Ok(NestedPath {
            path,
            path_string,
            columns: all,
        })
    }

    /// The column of the table; without a type it counts the rows.
    fn json_table_field(
        &mut self,
        name: &[u8],
        type_: Option<(&parser::PtType, Option<&'static strings::CharsetInfo>)>,
    ) -> Result<CreateField, Reported> {
        let text = String::from_utf8_lossy(name).into_owned();
        if name.is_empty() || name.last() == Some(&b' ') {
            return Err(self.thd.my_error(ER_WRONG_COLUMN_NAME, &[name.into()]));
        }
        let Some((type_, collation)) = type_ else {
            return Ok(CreateField::init_for_tmp_table(
                FieldType::Longlong,
                10,
                0,
                true,
                false,
                8,
                &text,
            ));
        };
        let connection = self.thd.variables.collation_connection.get();
        let charset = collation.or(type_.charset).or(connection);
        let mut field = field_of_type(self.thd, &text, type_, charset, collation.is_some())?;
        if matches!(field.sql_type, FieldType::Enum | FieldType::Set) {
            field.create_typelib();
        }
        if field.sql_type.is_numeric() && field.sql_type != FieldType::Bit {
            field.is_unsigned = field.flags & UNSIGNED_FLAG != 0;
        }
        Ok(field)
    }

    fn on_response(
        &mut self,
        pc: &mut ParseContext,
        response: JsonOnResponse,
        takes_all: bool,
        name: &[u8],
    ) -> Result<OnResponse, Reported> {
        Ok(match response {
            JsonOnResponse::Error => OnResponse::Error,
            JsonOnResponse::NullValue => OnResponse::NullValue,
            JsonOnResponse::Implicit => OnResponse::Implicit,
            JsonOnResponse::Default(expr) => {
                let (item, text) = self.literal(pc, expr)?;
                let dom = self.eval(|cx| {
                    let parsed = json::parse(text.as_bytes());
                    parsed.map_err(|e| cx.json_parse_error(&e, 0, "JSON_TABLE"))
                });
                let fits = |dom: &JsonDom| takes_all || JsonRef::Dom(dom).is_scalar();
                match dom {
                    Ok(dom) if fits(&dom) => OnResponse::Default(item, Arc::new(dom)),
                    _ => return Err(self.thd.my_error(ER_INVALID_DEFAULT, &[name.into()])),
                }
            }
        })
    }

    /// `Table_ref::setup_table_function`
    pub(crate) fn setup_table_function(&mut self, table: TableId) -> Result<(), Reported> {
        let Some(function) = self.lex[table].table_function.take() else {
            return Ok(());
        };
        let result = self.setup_json_table(table, &function);
        self.lex[table].table_function = Some(function);
        result
    }

    fn setup_json_table(&mut self, table: TableId, function: &TableFunctionJson) -> Result<(), Reported> {
        let alias = String::from_utf8_lossy(&self.lex[table].alias).into_owned();
        let small = self.thd.variables.option_bits & SELECT_SMALL_RESULT != 0;
        if !self.has_table(table) {
            let mut made = create_tmp_table_from_fields(self.thd, &function.fields, false, small, &alias);
            made.nullable = self.lex[table].nullable;
            self.tables.tables[table.0 as usize] = Some(Box::new(made));
        }
        self.lex[table].effective_algorithm = ViewAlgorithm::Temptable;
        (self.lex[table].updatable, self.lex[table].insertable) = (false, false);
        // `init_args`, `do_init_args`: what stands before it may be used.
        let block = self.lex[table].query_block.expect("it stands in a query");
        self.lex[block].end_lateral_table = Some(table);
        let saved_where = std::mem::replace(&mut self.lex.where_, "a table function argument");
        // Nobody outside names these columns.
        let saved_mark = std::mem::replace(&mut self.lex.mark_used_columns, MarkColumns::Read);
        let mut source = function.source;
        let fixed = self.fix_fields(&mut source);
        self.lex.mark_used_columns = saved_mark;
        self.lex.where_ = saved_where;
        self.lex[block].end_lateral_table = None;
        fixed?;
        if self.items[source].base.data_type == FieldType::Invalid {
            self.items_context()
                .propagate_default_type(source, FieldType::Varchar)?;
        }
        let base = &self.items[source].base;
        if base.has(item::PROP_AGGREGATION) || base.has(item::PROP_SUBQUERY) || source != function.source {
            return Err(self.thd.my_error(ER_WRONG_ARGUMENTS, &["JSON_TABLE".into()]));
        }
        self.check_cols(source, 1)?;
        let base = &self.items[source].base;
        self.lex[table].dep_tables |= base.used_tables;
        if base.const_item() {
            // What is wrong with it is told now.
            let mut buf = SqlString::default();
            self.eval(|cx| cx.get_json_wrapper(&[source], 0, FUNC_NAME, &mut buf).map(|_| ()))?;
        }
        self.check_defaults(table, &function.root)
    }

    /// The values of DEFAULT can be those of their columns.
    fn check_defaults(&mut self, table: TableId, nested: &NestedPath) -> Result<(), Reported> {
        for column in &nested.columns {
            match column {
                JsonTableColumn::Nested(nested) => self.check_defaults(table, nested)?,
                JsonTableColumn::Path {
                    field,
                    on_empty,
                    on_error,
                    ..
                } => {
                    for response in [on_empty, on_error] {
                        if let OnResponse::Default(_, dom) = response {
                            let t = &mut self.tables[table];
                            let field = &t.share.fields[*field];
                            if !field.store_from_json(self.thd, &mut t.record[0], JsonRef::Dom(dom), false) {
                                return Err(self.thd.check_error().expect_err("it has told why"));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// `Ignore_warnings_error_handler`
struct IgnoreWarnings;
impl InternalErrorHandler for IgnoreWarnings {
    fn handle_condition(&mut self, condition: &mut SqlCondition) -> bool {
        condition.severity == Severity::Warning
    }
    fn as_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

/// What the columns have made so far
struct Columns<'a> {
    fields: Vec<CreateField>,
    nested_paths: u32,
    alias: &'a [u8],
}

/// `MaterializedTableFunctionIterator`: fills the table, then reads it.
pub struct TableFunctionIterator {
    pub table: TableId,
    pub function: TableFunctionJson,
    pub table_iterator: Box<dyn RowIterator>,
}

impl RowIterator for TableFunctionIterator {
    fn init(&mut self, cx: &mut EvalContext) -> Result<(), Reported> {
        let id = self.table;
        if cx.tables[id].created {
            let emptied = cx.tables[id].ha_delete_all_rows(cx.thd);
            check(cx, id, emptied)?;
        } else {
            handler::instantiate_tmp_table(cx.thd, &mut cx.tables[id])?;
        }
        let mut buf = SqlString::default();
        // `fill_result_table`
        if let Some(mut document) = cx.get_json_wrapper(&[self.function.source], 0, FUNC_NAME, &mut buf)? {
            let saved = cx.thd.check_for_truncated_fields;
            let filled = self.function.root.fill(cx, id, &mut document);
            cx.thd.check_for_truncated_fields = saved;
            filled?;
        }
        self.table_iterator.init(cx)
    }

    fn read(&mut self, cx: &mut EvalContext) -> Result<bool, Reported> {
        self.table_iterator.read(cx)
    }

    fn set_null_row_flag(&mut self, cx: &mut EvalContext, is_null_row: bool) {
        self.table_iterator.set_null_row_flag(cx, is_null_row);
    }

    fn unlock_row(&mut self, _: &mut EvalContext) {}
}

fn seek<'s>(
    cx: &mut EvalContext,
    document: &'s mut JsonWrapper,
    path: &JsonPath,
    only_need_one: bool,
) -> Result<Vec<JsonRef<'s>>, Reported> {
    let found = document.seek(&path.legs, true, only_need_one);
    found.ok_or_else(|| json_error(cx.thd, json::JsonError::InvalidBinary))
}

fn set_null(cx: &mut EvalContext, table: TableId, field: usize) {
    let table = &mut cx.tables[table];
    table.share.fields[field].set_null(cx.thd, &mut table.record[0]);
}

fn store_int(cx: &mut EvalContext, table: TableId, field: usize, value: u64) -> Result<(), Reported> {
    let table = &mut cx.tables[table];
    let field = &table.share.fields[field];
    field.set_notnull(&mut table.record[0]);
    let _ = field.store_int(cx.thd, &mut table.record[0], value as i64, true);
    cx.thd.check_error()
}

fn store_json(cx: &mut EvalContext, table: TableId, field: usize, value: JsonRef, no_error: bool) -> bool {
    let table = &mut cx.tables[table];
    table.share.fields[field].store_from_json(cx.thd, &mut table.record[0], value, no_error)
}

impl NestedPath {
    /// `fill_json_table`: a row for each match, with the rows of the nested paths one path after the other, and NULL in the columns of the
    /// others. A match whose nested paths have none is a row itself. Gives whether there was a row.
    fn fill(&self, cx: &mut EvalContext, table: TableId, document: &mut JsonWrapper) -> Result<bool, Reported> {
        let matches: Vec<JsonRef> = seek(cx, document, &self.path, false)?;
        let any = !matches.is_empty();
        for (one, row_id) in matches.into_iter().zip(1..) {
            let mut document = JsonWrapper::from(one);
            let mut has_rows = false;
            self.set_nested_to_null(cx, table);
            for column in &self.columns {
                match column {
                    JsonTableColumn::Ordinality { field } => store_int(cx, table, *field, row_id)?,
                    JsonTableColumn::Exists { field, path, .. } => {
                        let found = !seek(cx, &mut document, path, true)?.is_empty();
                        store_int(cx, table, *field, found.into())?;
                    }
                    JsonTableColumn::Path {
                        field,
                        path,
                        on_empty,
                        on_error,
                        ..
                    } => store_path(cx, table, *field, &mut document, path, on_empty, on_error)?,
                    JsonTableColumn::Nested(_) => {}
                }
            }
            for column in &self.columns {
                if let JsonTableColumn::Nested(nested) = column {
                    has_rows |= nested.fill(cx, table, &mut document)?;
                    nested.set_to_null(cx, table);
                }
            }
            if !has_rows {
                write_row(cx, table)?;
            }
        }
        Ok(any)
    }

    fn set_nested_to_null(&self, cx: &mut EvalContext, table: TableId) {
        for column in &self.columns {
            if let JsonTableColumn::Nested(nested) = column {
                nested.set_to_null(cx, table);
            }
        }
    }

    /// `set_subtree_to_null`
    fn set_to_null(&self, cx: &mut EvalContext, table: TableId) {
        for column in &self.columns {
            match column {
                JsonTableColumn::Nested(nested) => nested.set_to_null(cx, table),
                JsonTableColumn::Ordinality { field }
                | JsonTableColumn::Path { field, .. }
                | JsonTableColumn::Exists { field, .. } => set_null(cx, table, *field),
            }
        }
    }
}

/// `Table_function::write_row`
fn write_row(cx: &mut EvalContext, table: TableId) -> Result<(), Reported> {
    match cx.tables[table].ha_write_row(cx.thd) {
        Ok(()) => Ok(()),
        Err(error) if handler::is_ignorable_error(error) => Ok(()),
        Err(error) => move_to_disk(cx, table, &[], error, true, true).map(|_| ()),
    }
}

/// `Json_table_column::fill_column` of a column with a path
fn store_path(
    cx: &mut EvalContext,
    table: TableId,
    field: usize,
    document: &mut JsonWrapper,
    path: &JsonPath,
    on_empty: &OnResponse,
    on_error: &OnResponse,
) -> Result<(), Reported> {
    let name = |cx: &EvalContext| cx.tables[table].share.fields[field].field_name.to_string();
    let found = seek(cx, document, path, false)?;
    if found.is_empty() {
        match on_empty {
            OnResponse::Error => {
                let name = name(cx);
                return Err(cx.thd.my_error(ER_MISSING_JSON_TABLE_VALUE, &[(&name).into()]));
            }
            OnResponse::Default(_, dom) => {
                store_json(cx, table, field, JsonRef::Dom(dom), true);
            }
            _ => set_null(cx, table, field),
        }
        return Ok(());
    }
    let is_json = cx.tables[table].share.fields[field].field_type() == FieldType::Json;
    let no_error = !matches!(on_error, OnResponse::Error);
    let all;
    let value = match found[..] {
        [one] => Some(one),
        _ if is_json => {
            let parts = found.iter().map(|one| one.to_dom());
            let parts: Option<Vec<JsonDom>> = parts.collect();
            let parts = parts.ok_or_else(|| json_error(cx.thd, json::JsonError::InvalidBinary))?;
            all = JsonDom::Array(parts);
            Some(JsonRef::Dom(&all))
        }
        _ => {
            if !no_error {
                let name = name(cx);
                return Err(cx.thd.my_error(ER_WRONG_JSON_TABLE_VALUE, &[(&name).into()]));
            }
            None
        }
    };
    let stored = value.is_some_and(|value| {
        if value.json_type() == JsonType::Null {
            set_null(cx, table, field);
            return true;
        }
        if no_error {
            cx.thd.push_internal_handler(Box::new(IgnoreWarnings));
        }
        let stored = store_json(cx, table, field, value, no_error);
        if no_error {
            cx.thd.pop_internal_handler();
        }
        stored
    });
    if stored {
        return Ok(());
    }
    match on_error {
        OnResponse::Error => return Err(cx.thd.check_error().expect_err("it has told why")),
        OnResponse::Default(_, dom) => {
            store_json(cx, table, field, JsonRef::Dom(dom), true);
        }
        _ => set_null(cx, table, field),
    }
    Ok(())
}

impl TableFunctionJson {
    /// `Table_function_json::print`
    pub fn print(&self, p: &mut Printer) {
        let field = |f: &CreateField| f.make_field(FieldPlace::default()).expect("a type of a column");
        let fields: Vec<Field> = self.fields.iter().map(field).collect();
        p.out.extend(b"json_table(");
        p.item(self.source);
        p.out.extend(b", ");
        self.root.print(p, &fields);
        p.out.push(b')');
    }
}

impl NestedPath {
    /// `print_nested_path`
    fn print(&self, p: &mut Printer, fields: &[Field]) {
        p.item(self.path_string);
        p.out.extend(b" columns (");
        for (i, column) in self.columns.iter().enumerate() {
            if i > 0 {
                p.out.extend(b", ");
            }
            let name = |p: &mut Printer, field: usize| p.identifier(fields[field].field_name.as_bytes());
            let typed = |p: &mut Printer, field: usize| {
                name(p, field);
                p.out.push(b' ');
                print_column_type(p, &fields[field]);
            };
            match column {
                JsonTableColumn::Ordinality { field } => {
                    name(p, *field);
                    p.out.extend(b" for ordinality");
                }
                JsonTableColumn::Exists { field, path_string, .. } => {
                    typed(p, *field);
                    p.out.extend(b" exists path ");
                    p.item(*path_string);
                }
                JsonTableColumn::Path {
                    field,
                    path_string,
                    on_empty,
                    on_error,
                    ..
                } => {
                    typed(p, *field);
                    p.out.extend(b" path ");
                    p.item(*path_string);
                    on_empty.print(p, " on empty");
                    on_error.print(p, " on error");
                }
                JsonTableColumn::Nested(nested) => {
                    p.out.extend(b"nested path ");
                    nested.print(p, fields);
                }
            }
        }
        p.out.push(b')');
    }
}

impl OnResponse {
    /// `print_on_empty_or_error`
    fn print(&self, p: &mut Printer, when: &str) {
        match self {
            OnResponse::Implicit => return,
            OnResponse::Error => p.out.extend(b" error"),
            OnResponse::NullValue => p.out.extend(b" null"),
            OnResponse::Default(item, _) => {
                p.out.extend(b" default ");
                p.item(*item);
            }
        }
        p.out.extend(when.bytes());
    }
}

/// `print_json_table_column_type`
fn print_column_type(p: &mut Printer, field: &Field) {
    let mut text = SqlString::default();
    field.sql_type(&mut text);
    p.out.extend(text.as_bytes());
    if field.has_charset() {
        p.out.extend(b" character set ");
        p.out.extend(field.charset.csname.bytes());
        if !field.charset.is_primary() {
            p.out.extend(b" collate ");
            p.out.extend(field.charset.m_coll_name.bytes());
        }
    }
}
