// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_tmp_table.cc, sql/temp_table_param.h, sql/item.cc (tmp_table_field_from_field_type, make_string_field).

//! Temporary tables made for the values of items: which column each item gets, and what is copied into it for a row. How such a table lies in
//! memory and in its engine is `handler::create_tmp_table`.

use crate::sql_lex::*;
use crate::{Order, Resolver};
use handler::{
    CONVERT_IF_BIGGER_TO_BLOB, Field, FieldDefinition, FieldKind, FieldPlace, FieldType, GroupKey, ItemResult,
    NO_DEFAULT_VALUE_FLAG, NOT_NULL_FLAG, TmpColumn, TmpGroupItem, TmpTableOperation, TmpTableParam, make_field,
};
use item::*;
use session::Reported;
use std::collections::HashMap;

/// `Temp_table_param`
#[derive(Clone, Debug, Default)]
pub struct TempTableParam {
    /// `items_to_copy`: what is stored in which column for each row.
    pub items_to_copy: Vec<(ItemId, u16)>,
    pub hidden_field_count: usize,
    pub sum_func_count: usize,
    pub outer_sum_func_count: usize,
    pub using_outer_summary_function: bool,
    pub allow_group_via_temp_table: bool,
    pub precomputed_group_by: bool,
    pub force_hash_field_for_unique: bool,
    /// `!can_use_pk_for_unique`
    pub no_primary_key: bool,
    pub skip_create_table: bool,
    pub operation: TmpTableOperation,
    pub last_operation_is_distinct: bool,
    pub group_parts: usize,
    pub group_length: u32,
    pub end_write_records: u64,
    /// The window whose results the table takes.
    pub window: Option<u32>,
    /// `group_buff`, and the expressions of GROUP BY it is made of.
    pub group_key: GroupKey,
    pub group_items: Vec<ItemId>,
}

/// `TMP_TABLE_ALL_COLUMNS`: constants get a column, too.
pub const TMP_TABLE_ALL_COLUMNS: u64 = 1 << 12;

/// How `create_tmp_table` is asked for a table.
#[derive(Clone, Copy, Default)]
pub(crate) struct TmpTableRequest<'a> {
    pub fields: &'a [ItemId],
    pub group: &'a [Order],
    pub distinct: bool,
    pub save_sum_fields: bool,
    pub all_columns: bool,
    pub select_options: u64,
    pub rows_limit: u64,
    pub alias: &'a str,
}

/// `Item::result_field`: the column that the value of an item was put into last.
pub(crate) type ResultFields = HashMap<ItemId, (TableId, u16)>;

fn definition<'a>(items: &Items, item: ItemId, field_type: FieldType, name: &'a str) -> FieldDefinition<'a> {
    let base = &items[item].base;
    FieldDefinition {
        field_type,
        field_length: base.max_length,
        charset: base.collation.collation,
        field_name: name,
        is_nullable: base.nullable,
        is_unsigned: base.unsigned_flag,
        decimals: base.decimals.into(),
        geom_type: items.geometry_type(item),
        ..FieldDefinition::default()
    }
}

fn made(definition: &FieldDefinition) -> Field {
    let mut field = make_field(definition, FieldPlace::default()).expect("a type of a column");
    if !definition.is_nullable {
        field.flags |= NOT_NULL_FLAG;
    }
    field
}

/// `Field_blob(max_length, …, set_packlength)`
fn blob_field(items: &Items, item: ItemId, name: &str, set_packlength: bool) -> Field {
    let base = &items[item].base;
    let length = match &items[item].kind {
        ItemKind::Sum(sum) => sum.imp.string_field_length(base).unwrap_or(base.max_length),
        _ => base.max_length,
    };
    let field_type = match length {
        _ if !set_packlength => FieldType::LongBlob,
        0..=255 => FieldType::TinyBlob,
        256..=65535 => FieldType::Blob,
        65536..=16777215 => FieldType::MediumBlob,
        _ => FieldType::LongBlob,
    };
    let mut field = made(&definition(items, item, field_type, name));
    field.field_length = length;
    field
}

/// `Item::make_string_field`
fn make_string_field(items: &Items, item: ItemId, name: &str) -> Field {
    let base = &items[item].base;
    let field_type = match base.data_type {
        t @ (FieldType::Json | FieldType::Geometry) => t,
        _ if base.max_length / base.collation.collation.mbmaxlen > CONVERT_IF_BIGGER_TO_BLOB => {
            return blob_field(items, item, name, true);
        }
        FieldType::String if matches!(items[item].kind, ItemKind::TypeHolder(..)) => FieldType::String,
        _ => FieldType::Varchar,
    };
    made(&definition(items, item, field_type, name))
}

/// `Field_new_decimal::create_from_item`
fn decimal_field(items: &Items, item: ItemId, name: &str) -> Field {
    let base = &items[item].base;
    let mut dec = u32::from(base.decimals);
    let intg = items[item].decimal_precision().saturating_sub(dec);
    let mut length = base.max_char_length();
    if dec > 0 {
        dec = dec.min(DECIMAL_MAX_SCALE);
        let required =
            mysys::my_decimal::my_decimal_precision_to_length_no_truncation(intg + dec, dec as u8, base.unsigned_flag);
        match required.saturating_sub(length) {
            // Too long: digits behind the point are given up.
            overflow if overflow > 0 => dec = dec.saturating_sub(overflow),
            _ => length = required,
        }
    }
    made(&FieldDefinition {
        field_length: length,
        decimals: dec,
        ..definition(items, item, FieldType::Newdecimal, name)
    })
}

/// `Item::tmp_table_field_from_field_type`
fn tmp_table_field_from_field_type(items: &Items, item: ItemId, name: &str, fixed_length: bool) -> Field {
    let base = &items[item].base;
    let with_fraction = |field_type, width| {
        let dec = u32::from(base.decimals.min(DATETIME_MAX_DECIMALS));
        let field_length = width + if dec > 0 { dec + 1 } else { 0 };
        made(&FieldDefinition {
            field_length,
            ..definition(items, item, field_type, name)
        })
    };
    use FieldType::*;
    match base.data_type {
        Decimal | Newdecimal => decimal_field(items, item, name),
        t @ (Tiny | Short | Long | Longlong | Float | Double | Int24 | Year | Vector | Geometry | Json) => {
            made(&definition(items, item, t, name))
        }
        Date | Newdate => made(&definition(items, item, Newdate, name)),
        Time | Time2 => with_fraction(Time2, MAX_TIME_WIDTH),
        Timestamp | Timestamp2 => with_fraction(Timestamp2, MAX_DATETIME_WIDTH),
        Datetime | Datetime2 => with_fraction(Datetime2, MAX_DATETIME_WIDTH),
        Bit => made(&FieldDefinition {
            treat_bit_as_char: true,
            ..definition(items, item, Bit, name)
        }),
        TinyBlob | MediumBlob | LongBlob | Blob => {
            let is_holder = matches!(items[item].kind, ItemKind::TypeHolder(..));
            blob_field(items, item, name, is_holder)
        }
        Enum | Set | VarString | Varchar => make_string_field(items, item, name),
        _ if fixed_length && base.max_length <= CONVERT_IF_BIGGER_TO_BLOB => {
            made(&definition(items, item, String, name))
        }
        _ => make_string_field(items, item, name),
    }
}

/// `Item_aggregate_type::make_field_by_type`
fn make_field_by_type(items: &Items, item: ItemId, name: &str, strict: bool) -> Field {
    let base = &items[item].base;
    let mut field = match base.data_type {
        t @ (FieldType::Enum | FieldType::Set) => made(&FieldDefinition {
            interval: items.typelib(item).cloned(),
            ..definition(items, item, t, name)
        }),
        FieldType::Null => make_string_field(items, item, name),
        _ => tmp_table_field_from_field_type(items, item, name, false),
    };
    let has_date = matches!(
        field.field_type(),
        FieldType::Date | FieldType::Datetime | FieldType::Timestamp
    );
    if strict && has_date && field.flags & NOT_NULL_FLAG != 0 {
        field.flags |= NO_DEFAULT_VALUE_FLAG;
    }
    field.derivation = base.collation.derivation;
    field
}

impl Resolver<'_> {
    /// `create_tmp_field_from_item`
    fn create_tmp_field_from_item(&self, item: ItemId, name: &str) -> Field {
        let items = &*self.items;
        let base = &items[item].base;
        let mut field = match items[item].result_type() {
            ItemResult::Real => {
                let t = match base.data_type {
                    FieldType::Float => FieldType::Float,
                    _ => FieldType::Double,
                };
                let mut field = made(&FieldDefinition {
                    is_unsigned: false,
                    ..definition(items, item, t, name)
                });
                if let FieldKind::Double { not_fixed } = &mut field.kind {
                    *not_fixed = true;
                }
                field
            }
            ItemResult::Int if base.data_type == FieldType::Bit => {
                tmp_table_field_from_field_type(items, item, name, true)
            }
            // MY_INT32_NUM_DECIMAL_DIGITS - 1
            ItemResult::Int if base.max_length >= 10 => made(&definition(items, item, FieldType::Longlong, name)),
            ItemResult::Int => made(&definition(items, item, FieldType::Long, name)),
            ItemResult::Decimal => decimal_field(items, item, name),
            _ => {
                let own = matches!(base.data_type, FieldType::Geometry | FieldType::Json) || base.is_temporal();
                let mut field = match own {
                    true => tmp_table_field_from_field_type(items, item, name, true),
                    false => make_string_field(items, item, name),
                };
                field.derivation = base.collation.derivation;
                field
            }
        };
        if let ItemKind::Field(f) = &items[item].kind
            && let Some(t) = f.table
        {
            self.set_origin(&mut field, t);
        }
        field
    }

    /// `orig_db_name`, `orig_table_name`: those of the table it comes from, if it has none yet.
    fn set_origin(&self, field: &mut Field, table: TableId) {
        let t = &self.lex[table];
        let text = |name: &[u8]| String::from_utf8_lossy(name).into();
        if field.db_name.is_empty() {
            field.db_name = text(&t.db);
        }
        if field.table_name.is_empty() {
            field.table_name = text(&t.table_name);
        }
    }

    /// `Item_sum::create_tmp_field` and that of its subclasses.
    fn create_tmp_field_of_sum(&self, item: ItemId, name: &str, group: bool) -> Field {
        let ItemKind::Sum(sum) = &self.items[item].kind else {
            unreachable!("the caller looked");
        };
        let items = &*self.items;
        let base = &items[item].base;
        if group && let Some(length) = sum.imp.in_field().and_then(|how| how.state_length(items, base, sum)) {
            return made(&FieldDefinition {
                field_type: FieldType::String,
                field_length: length,
                charset: my_charset_bin,
                field_name: name,
                ..FieldDefinition::default()
            });
        }
        if matches!(sum.functype, Sumfunctype::Min | Sumfunctype::Max) {
            let arg = sum.args[0];
            if let ItemKind::Field(_) = items[arg].kind {
                let field = items.field_of(arg).expect("it is resolved");
                let mut field = handler::create_tmp_field_from_field(field, name, true);
                (field.db_name, field.table_name) = ("".into(), "".into());
                return field;
            }
            if matches!(
                items[arg].base.data_type,
                FieldType::Date | FieldType::Time | FieldType::Timestamp | FieldType::Datetime
            ) {
                return tmp_table_field_from_field_type(items, item, name, true);
            }
        }
        match items[item].result_type() {
            ItemResult::Real => {
                let mut field = made(&FieldDefinition {
                    is_unsigned: false,
                    ..definition(items, item, FieldType::Double, name)
                });
                if let FieldKind::Double { not_fixed } = &mut field.kind {
                    *not_fixed = true;
                }
                field
            }
            ItemResult::Int => made(&definition(items, item, FieldType::Longlong, name)),
            ItemResult::Decimal => decimal_field(items, item, name),
            _ => make_string_field(items, item, name),
        }
    }

    /// `create_tmp_field`: the column for an item, the item whose value is copied into it, and whether that is a column itself.
    fn create_tmp_field(&mut self, item: ItemId, group: bool, modify_item: bool) -> (TmpColumn, Option<ItemId>, bool) {
        let mut source = item;
        if let ItemKind::Cache(c) = &self.items[source].kind {
            source = c.example;
        }
        let real = self.items.real_item(source);
        let is_ref = real != source;
        let given = &self.items[source].base.item_name;
        let name = match given.as_bytes() {
            // `create_tmp_table_field_tmp_name`
            b"" => self
                .items
                .to_text(self.thd, item, QT_NO_DEFAULT_DB | QT_SUBSELECT_AS_ONLY_SELECT_NUMBER),
            name => name.to_vec(),
        };
        let name = String::from_utf8_lossy(&name).into_owned();
        let plain = |field| TmpColumn {
            field,
            default_field: None,
        };
        let strict = self.thd.is_strict_mode();
        match &self.items[real].kind {
            ItemKind::Field(f) => {
                let (table, index) = (f.table.expect("it is resolved"), f.field_index);
                let org_field = self.items.field_of(real).expect("it is resolved").clone();
                let table_nullable = self.tables.tables[table.0 as usize]
                    .as_ref()
                    .is_some_and(|t| t.nullable);
                let base_nullable = self.items[real].base.nullable;
                let copied = self.items.real_item(source);
                if base_nullable && !(org_field.is_nullable() || table_nullable)
                    || org_field.field_type() == FieldType::Bit
                {
                    let field = self.create_tmp_field_from_item(copied, &name);
                    return (plain(field), Some(item), true);
                }
                let nullable = table_nullable || modify_item && !is_ref && base_nullable;
                let mut field = handler::create_tmp_field_from_field(&org_field, &name, nullable);
                self.set_origin(&mut field, table);
                let share = self.tables[table].share.clone();
                let default_field = org_field.eq_def(&field).then_some((share, index));
                (TmpColumn { field, default_field }, Some(item), true)
            }
            ItemKind::Sum(s) if s.window.is_none() && !is_ref => {
                (plain(self.create_tmp_field_of_sum(real, &name, group)), None, false)
            }
            ItemKind::TypeHolder(..) => (plain(make_field_by_type(self.items, real, &name, strict)), None, false),
            ItemKind::ValuesColumn(_) => (
                plain(make_field_by_type(self.items, real, &name, strict)),
                Some(item),
                false,
            ),
            _ => {
                let field = self.create_tmp_field_from_item(source, &name);
                // `is_result_field()`: what has a value of its own to compute.
                let computed = !matches!(
                    self.items[source].kind,
                    ItemKind::Literal(_) | ItemKind::Null | ItemKind::HexBin(_)
                );
                (plain(field), computed.then_some(item), false)
            }
        }
    }

    /// `sort_copy_func`: what refers to another expression of the select list comes after all others.
    fn sort_copy_func(&self, block: QueryBlockId, copy: &mut Vec<(ItemId, u16)>) {
        let refers = |item: ItemId| {
            self.lex
                .walk_all(self.items, item, &mut |items, i| match &items[i].kind {
                    ItemKind::Ref(r) if r.ident.alias_of_expr => match r.ident.depended_from {
                        Some(from) => from == block,
                        None => self.lex[ContextId(r.ident.context)].query_block == Some(block),
                    },
                    _ => false,
                })
        };
        let (first, last): (Vec<_>, Vec<_>) = copy.drain(..).partition(|&(item, _)| !refers(item));
        copy.extend(first);
        copy.extend(last);
    }

    /// `create_tmp_table`: puts a table with a column for each of the items into the statement's tables. `param` gets what is to be copied into
    /// it for each row, `results` the column of each item.
    pub(crate) fn create_tmp_table(
        &mut self,
        block: QueryBlockId,
        param: &mut TempTableParam,
        request: TmpTableRequest,
        results: &mut ResultFields,
    ) -> Result<TableId, Reported> {
        let id = self.lex.add_table_ref(TableRef {
            query_block: Some(block),
            internal_tmp_table: true,
            ..Default::default()
        });
        self.create_tmp_table_as(id, block, param, request, results)?;
        Ok(id)
    }

    /// `create_tmp_table` for a table that the query names, as a derived one.
    pub(crate) fn create_tmp_table_as(
        &mut self,
        id: TableId,
        block: QueryBlockId,
        param: &mut TempTableParam,
        request: TmpTableRequest,
        results: &mut ResultFields,
    ) -> Result<(), Reported> {
        let group = if param.allow_group_via_temp_table {
            request.group
        } else {
            &[]
        };
        let is_group = !group.is_empty();
        let distinct = request.distinct && !is_group;
        let save_sum_fields = request.save_sum_fields || param.precomputed_group_by;
        let not_all_columns = !request.all_columns;
        let modify_items = not_all_columns;
        param.using_outer_summary_function = false;
        let mut columns: Vec<TmpColumn> = Vec::new();
        let (mut computed, mut copied) = (Vec::new(), Vec::new());
        let mut hidden_field_count = param.hidden_field_count as isize;
        let is_implicitly_grouped = self.lex[block].is_implicitly_grouped();
        for &item in request.fields {
            let (is_sum, is_window) = match &self.items[item].kind {
                ItemKind::Sum(s) => (s.window.is_none(), s.window),
                _ => (false, None),
            };
            let mut store_column = true;
            let mut skip = false;
            if not_all_columns {
                let base = &self.items[item].base;
                if base.has(PROP_AGGREGATION) && !is_sum && is_window.is_none() {
                    let is_subquery = matches!(self.items[item].kind, ItemKind::Subselect(_));
                    if is_subquery || base.used_tables & !OUTER_REF_TABLE_BIT != 0 {
                        param.using_outer_summary_function = true;
                        store_column = false;
                    }
                } else if is_window.is_some() {
                    store_column = param.window == is_window;
                } else if base.has(PROP_WINDOW_FUNCTION) {
                    store_column = param.window.is_some_and(|w| self.lex.windows[w as usize].is_last);
                }
                if hidden_field_count <= 0 {
                    let base = &self.items[item].base;
                    let no_table = base.used_tables & !(RAND_TABLE_BIT | INNER_TABLE_BIT) == 0;
                    skip = is_implicitly_grouped && no_table
                        || base.const_for_execution() && self.evaluate_during_optimization(item, block);
                }
            }
            if skip {
                continue;
            }
            if store_column && is_sum && !is_group && !save_sum_fields {
                for (i, arg) in self.items.children(item).into_iter().enumerate() {
                    if self.items[arg].base.const_item() {
                        continue;
                    }
                    let (column, from, is_column) = self.create_tmp_field(arg, false, modify_items);
                    let index = columns.len() as u16;
                    if let Some(from) = from {
                        let list = if is_column { &mut copied } else { &mut computed };
                        list.push((from, index));
                    }
                    columns.push(column);
                    // The aggregate takes the column from now on; which table that is of is known below.
                    let field = self.items.add(Item::null());
                    self.items.set_child(item, i, field);
                    results.insert(field, (id, index));
                }
            } else if store_column {
                let modify = modify_items || is_group;
                let (column, from, is_column) = self.create_tmp_field(item, is_group, modify);
                let index = columns.len() as u16;
                if let Some(from) = from {
                    let list = if is_column { &mut copied } else { &mut computed };
                    list.push((from, index));
                }
                if modify {
                    results.insert(item, (id, index));
                }
                columns.push(column);
            }
            hidden_field_count -= 1;
            if hidden_field_count == 0 {
                param.hidden_field_count = columns.len();
            }
        }
        let group_columns: Vec<TmpGroupItem> = group
            .iter()
            .map(|g| {
                let item = self.items.slot(g.item);
                let (_, column) = self.result_field(results, item).expect("GROUP BY has a column");
                let base = &self.items[item].base;
                TmpGroupItem {
                    column,
                    max_char_length: base.max_char_length(),
                    is_non_deterministic: base.used_tables & RAND_TABLE_BIT != 0,
                }
            })
            .collect();
        let count = columns.len();
        let (mut table, group_key) = handler::create_tmp_table(
            self.thd,
            TmpTableParam {
                columns,
                hidden_field_count: param.hidden_field_count.min(count),
                group: &group_columns,
                group_length: param.group_length,
                distinct,
                operation: param.operation,
                last_operation_is_distinct: param.last_operation_is_distinct,
                force_hash_field_for_unique: param.force_hash_field_for_unique,
                can_use_pk_for_unique: !param.no_primary_key,
                small_result: request.select_options & session::query_options::SELECT_SMALL_RESULT != 0,
                rows_limit: request.rows_limit,
                alias: request.alias,
                skip_create_table: param.skip_create_table,
                ..TmpTableParam::default()
            },
        )?;
        // The hidden columns for hash number and counter stand in front.
        let shift = table.share.fields.len() - count;
        self.sort_copy_func(block, &mut computed);
        computed.append(&mut copied);
        computed.iter_mut().for_each(|(_, column)| *column += shift as u16);
        param.items_to_copy = computed;
        param.end_write_records = request.rows_limit;
        param.hidden_field_count = table.hidden_field_count.into();
        param.group_key = group_key;
        param.group_items = group.iter().map(|g| self.items.slot(g.item)).collect();
        for (table, column) in results.values_mut() {
            if *table == id {
                *column += shift as u16;
            }
        }
        table.nullable = self.lex[id].nullable;
        table.state.cached_table_flags = table.file.table_flags(self.thd);
        let place = id.0 as usize;
        if self.tables.tables.len() <= place {
            self.tables.tables.resize_with(place + 1, || None);
        }
        self.tables.tables[place] = Some(Box::new(table));
        // The arguments of aggregates that were given a column.
        let arguments: Vec<_> = (results.iter())
            .filter(|&(&item, &(t, _))| t == id && matches!(self.items[item].kind, ItemKind::Null))
            .map(|(&item, &(_, column))| (item, column))
            .collect();
        for (item, column) in arguments {
            let field = self.tmp_field_item(id, column);
            let field = self.items[field].base.clone();
            let ident = ItemIdent::default();
            self.items[item] = Item {
                base: field,
                ..Item::field(ident)
            };
            self.set_tmp_field(item, id, column);
        }
        Ok(())
    }

    /// `get_tmp_table_field()`
    pub(crate) fn result_field(&self, results: &ResultFields, item: ItemId) -> Option<(TableId, u16)> {
        if let Some(&place) = results.get(&item) {
            return Some(place);
        }
        match &self.items[item].kind {
            ItemKind::Field(f) => f.table.map(|t| (t, f.field_index)),
            ItemKind::Ref(r) => r
                .target
                .and_then(|slot| self.result_field(results, self.items.slot(slot))),
            _ => None,
        }
    }

    /// `Item_field(field)`: an item that reads a column of a temporary table.
    pub(crate) fn tmp_field_item(&mut self, table: TableId, column: u16) -> ItemId {
        let item = self.items.add(Item::field(ItemIdent::default()));
        self.set_tmp_field(item, table, column);
        item
    }

    fn set_tmp_field(&mut self, item: ItemId, table: TableId, column: u16) {
        self.items.set_field(item, table, &self.tables[table], column);
        let field = &self.tables[table].share.fields[column as usize];
        let nullable = field.is_nullable();
        let ident = ItemIdent {
            field_name: field.field_name.as_bytes().into(),
            table_name: Some(field.table_name.as_bytes().into()),
            orig_db_name: Some(field.db_name.as_bytes().into()),
            orig_table_name: Some(field.table_name.as_bytes().into()),
            orig_field_name: Some(field.field_name.as_bytes().into()),
            ..Default::default()
        };
        self.items[item].base.item_name.set(field.field_name.as_bytes());
        let base = &mut self.items[item].base;
        // No table of FROM: a bit that keeps it from being taken for a constant.
        (base.used_tables, base.not_null_tables) = (1, 0);
        base.nullable |= nullable;
        base.fixed = true;
        if let ItemKind::Field(f) = &mut self.items[item].kind {
            f.ident = ident;
        }
    }

    /// `evaluate_during_optimization`
    pub(crate) fn evaluate_during_optimization(&self, item: ItemId, block: QueryBlockId) -> bool {
        let no_subquery = session::query_options::OPTION_NO_SUBQUERY_DURING_OPTIMIZATION;
        let base = &self.items[item].base;
        if base.const_item() {
            return true;
        }
        // EXPLAIN runs no stored function.
        !(self.lex.is_explain && base.has(item::PROP_STORED_PROGRAM))
            && (!base.has(PROP_SUBQUERY) || self.lex[block].active_options & no_subquery == 0)
    }
}

/// `copy_funcs`: stores the values of the items in the columns of the table.
pub(crate) fn copy_funcs(cx: &mut EvalContext, table: TableId, copy: &[(ItemId, u16)]) -> Result<(), Reported> {
    let share = cx.tables[table].share.clone();
    let how = Saving {
        no_conversions: true,
        next_number: None,
    };
    for &(item, column) in copy {
        let _ = cx.save_in_field(item, &share.fields[column as usize], Place::Table(table, 0), how);
        cx.thd.check_error()?;
    }
    Ok(())
}

/// The definition of a table that lives in its record only: the variables of a stored program, the value of a function.
pub fn share_of_columns(
    thd: &mut session::Thd,
    columns: &[handler::CreateField],
) -> Result<std::sync::Arc<handler::TableShare>, Reported> {
    Ok(handler::create_tmp_table_from_fields(thd, columns, true, false, "").share)
}

/// Gives back the temporary tables of a statement: those the executor made and those of derived tables.
pub fn close_tmp_tables(thd: &mut session::Thd, tables: &mut OpenTables) {
    for table in &mut tables.tables {
        if table
            .as_ref()
            .is_some_and(|t| t.share.tmp_table == handler::TmpTableType::Internal)
            && let Some(mut table) = table.take()
        {
            handler::close_tmp_table(thd, &mut table);
        }
    }
}
