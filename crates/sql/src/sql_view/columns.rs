// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/dd_view.cc (fill_dd_view_columns), sql/sql_tmp_table.cc (create_tmp_field), sql/item.cc
// (make_string_field, tmp_table_field_from_field_type), sql/item_func.cc (tmp_table_field), sql/item_sum.cc (create_tmp_field).

//! The types of the columns of a view: those that a temporary table for its rows would have.

use super::visible_fields;
use dd::Properties;
use handler::*;
use item::{ItemBase, ItemId, ItemKind, Items, Sumfunctype};
use mysys::dtoa::DECIMAL_MAX_SCALE;
use mysys::my_decimal::my_decimal_precision_to_length;
use query::Resolver;
use session::Reported;

/// `CONVERT_IF_BIGGER_TO_BLOB`
const CONVERT_IF_BIGGER_TO_BLOB: u32 = 512;
/// `MY_INT32_NUM_DECIMAL_DIGITS`
const MY_INT32_NUM_DECIMAL_DIGITS: u32 = 11;

/// `fill_dd_view_columns`: `names` are those that CREATE VIEW gave, by their numbers.
pub fn view_fields(r: &mut Resolver, names: &Properties) -> Result<Vec<CreateField>, Reported> {
    let unit = r.lex.unit.expect("a query was made");
    let first = visible_fields(r, r.lex[unit].query_blocks[0]);
    let types = match r.lex.is_simple(unit) {
        true => first.clone(),
        // `get_unit_column_types`
        false => r.lex[r.lex[unit].query_term.expect("the query is complete")]
            .types
            .clone(),
    };
    let mut fields = Vec::with_capacity(types.len());
    for (i, &item) in types.iter().enumerate() {
        let name = match names.get_str(&(i + 1).to_string()) {
            Some(name) => name.to_owned(),
            None => String::from_utf8_lossy(r.items[first[i]].base.item_name.as_bytes()).into_owned(),
        };
        let field = view_field(r.items, item);
        // The default is that of the column itself.
        let original = match &r.items[item].kind {
            ItemKind::Field(f) => f.table.map(|t| (r.tables[t].share.clone(), f.field_index)),
            _ => None,
        };
        let original = original
            .as_ref()
            .map(|(s, i)| (&s.fields[*i as usize], &s.default_values));
        let mut column = CreateField::from_field(r.thd, &field, original)?;
        // What is numbered by the table is 0 without a value.
        if original.is_some_and(|(f, _)| f.auto_flags & NEXT_NUMBER != 0) {
            column.constant_default = Some(ConstantValue::Int {
                value: 0,
                unsigned: false,
            });
        }
        column.field_name = name;
        column.field = None;
        column.is_nullable = field.flags & NOT_NULL_FLAG == 0;
        column.is_zerofill = field.is_zerofill();
        column.is_unsigned = field.is_unsigned();
        fields.push(column);
    }
    Ok(fields)
}

fn view_field(items: &Items, item: ItemId) -> Field {
    let it = &items[item];
    let base = &it.base;
    if let ItemKind::Func(_) = &it.kind {
        let result = it.result_type();
        if result == ItemResult::Int && base.max_char_length() >= MY_INT32_NUM_DECIMAL_DIGITS - 1 {
            return field(base, FieldType::Longlong, base.max_char_length());
        }
        if result != ItemResult::String {
            return func_field(base, result);
        }
        return match base.data_type {
            t if t.is_blob() && t != FieldType::Geometry && t != FieldType::Json => blob(base),
            _ => field_from_type(items, item, false),
        };
    }
    tmp_field(items, item)
}

/// A field with these properties. What `base` says of the length counts only where the caller passes it on.
fn field(base: &ItemBase, field_type: FieldType, length: u32) -> Field {
    make(base, field_type, length, base.decimals.into(), base.unsigned_flag)
}

fn make(base: &ItemBase, field_type: FieldType, length: u32, decimals: u32, is_unsigned: bool) -> Field {
    let is_text = field_type.is_string() || field_type.is_blob();
    let definition = FieldDefinition {
        field_type,
        field_length: length,
        charset: if is_text {
            base.collation.collation
        } else {
            my_charset_numeric
        },
        is_nullable: base.nullable,
        is_unsigned,
        decimals,
        treat_bit_as_char: true,
        ..FieldDefinition::default()
    };
    make_field(&definition, FieldPlace::default()).expect("there are columns of this type")
}

/// `Field_blob` of the length that is wanted
fn blob(base: &ItemBase) -> Field {
    let field_type = get_blob_type_from_length(base.max_length as usize);
    field(base, field_type, base.max_length)
}

fn geometry(items: &Items, item: ItemId) -> Field {
    let base = &items[item].base;
    let mut field = field(base, FieldType::Geometry, base.max_length);
    if let FieldKind::Geometry { geometry_type, .. } = &mut field.kind {
        *geometry_type = items.geometry_type(item);
    }
    field
}

/// `Item::make_string_field`
fn string_field(items: &Items, item: ItemId) -> Field {
    let base = &items[item].base;
    match base.data_type {
        FieldType::Json => field(base, FieldType::Json, base.max_length),
        FieldType::Geometry => geometry(items, item),
        _ if base.max_length / base.collation.collation.mbmaxlen > CONVERT_IF_BIGGER_TO_BLOB => blob(base),
        FieldType::String if matches!(items[item].kind, ItemKind::TypeHolder(..)) => {
            field(base, FieldType::String, base.max_length)
        }
        _ => field(base, FieldType::Varchar, base.max_length),
    }
}

/// `Field_new_decimal::create_from_item`
fn decimal(base: &ItemBase) -> Field {
    let mut dec = base.decimals;
    let intg = base.decimal_precision() - u32::from(dec);
    let mut len = base.max_char_length();
    if dec > 0 {
        dec = dec.min(DECIMAL_MAX_SCALE as u8);
        let required = my_decimal_precision_to_length(intg + u32::from(dec), dec, base.unsigned_flag);
        if required > len {
            dec = dec.saturating_sub((required - len).min(255) as u8);
        } else {
            len = required;
        }
    }
    make(base, FieldType::Newdecimal, len, dec.into(), base.unsigned_flag)
}

/// `Item::tmp_table_field_from_field_type`
fn field_from_type(items: &Items, item: ItemId, fixed_length: bool) -> Field {
    let base = &items[item].base;
    let fraction = |width: u32| width + u32::from(base.decimals) + u32::from(base.decimals > 0);
    match base.data_type {
        FieldType::Decimal | FieldType::Newdecimal => decimal(base),
        FieldType::Date | FieldType::Newdate => field(base, FieldType::Newdate, MAX_DATE_WIDTH),
        FieldType::Time | FieldType::Time2 => field(base, FieldType::Time2, fraction(MAX_TIME_WIDTH)),
        FieldType::Timestamp | FieldType::Timestamp2 => {
            field(base, FieldType::Timestamp2, fraction(MAX_DATETIME_WIDTH))
        }
        FieldType::Datetime | FieldType::Datetime2 => field(base, FieldType::Datetime2, fraction(MAX_DATETIME_WIDTH)),
        FieldType::Year => field(base, FieldType::Year, 4),
        FieldType::String | FieldType::Null | FieldType::Invalid | FieldType::Bool
            if fixed_length && base.max_length <= CONVERT_IF_BIGGER_TO_BLOB =>
        {
            field(base, FieldType::String, base.max_length)
        }
        FieldType::String
        | FieldType::Null
        | FieldType::Invalid
        | FieldType::Bool
        | FieldType::Enum
        | FieldType::Set
        | FieldType::VarString
        | FieldType::Varchar => string_field(items, item),
        FieldType::TinyBlob | FieldType::MediumBlob | FieldType::LongBlob | FieldType::Blob => blob(base),
        FieldType::Geometry => geometry(items, item),
        t => field(base, t, base.max_length),
    }
}

/// `Item_func::tmp_table_field`
fn func_field(base: &ItemBase, result: ItemResult) -> Field {
    match result {
        ItemResult::Int if base.data_type == FieldType::Year => field(base, FieldType::Year, 4),
        ItemResult::Int if base.max_length > MY_INT32_NUM_DECIMAL_DIGITS => {
            field(base, FieldType::Longlong, base.max_length)
        }
        ItemResult::Int => field(base, FieldType::Long, base.max_length),
        ItemResult::Real if base.data_type == FieldType::Float => field(base, FieldType::Float, base.max_char_length()),
        ItemResult::Real => field(base, FieldType::Double, base.max_char_length()),
        ItemResult::Decimal => decimal(base),
        ItemResult::String | ItemResult::Row => unreachable!("the caller knows"),
    }
}

/// `create_tmp_field_from_item`
fn field_from_item(items: &Items, item: ItemId) -> Field {
    let it = &items[item];
    let base = &it.base;
    match it.result_type() {
        ItemResult::Real => {
            let is_float = base.data_type == FieldType::Float;
            let field_type = if is_float { FieldType::Float } else { FieldType::Double };
            make(base, field_type, base.max_length, base.decimals.into(), false)
        }
        ItemResult::Int if base.data_type == FieldType::Bit => field_from_type(items, item, true),
        ItemResult::Int if base.max_length >= MY_INT32_NUM_DECIMAL_DIGITS - 1 => {
            field(base, FieldType::Longlong, base.max_length)
        }
        ItemResult::Int => field(base, FieldType::Long, base.max_length),
        ItemResult::String if base.is_temporal() || matches!(base.data_type, FieldType::Geometry | FieldType::Json) => {
            field_from_type(items, item, true)
        }
        ItemResult::String => string_field(items, item),
        ItemResult::Decimal => decimal(base),
        ItemResult::Row => unreachable!("a column has one value"),
    }
}

/// `create_tmp_field_from_field`
fn field_from_field(old: &Field, nullable: bool) -> Field {
    let mut new = old.clone();
    if old.is_nullable() || nullable {
        new.flags &= !NOT_NULL_FLAG;
    }
    new.gcol_info = None;
    new.default_val_expr = None;
    new.hidden = HiddenType::Visible;
    new.auto_flags = 0;
    new
}

/// `create_tmp_field`
fn tmp_field(items: &Items, item: ItemId) -> Field {
    let real = items.real_item(item);
    let it = &items[real];
    match &it.kind {
        ItemKind::Cache(c) => tmp_field(items, c.example),
        ItemKind::Field(_) | ItemKind::DefaultValue(_) | ItemKind::TriggerField { .. } => {
            let Some(old) = items.field_of(real) else {
                return field_from_item(items, item);
            };
            if old.field_type() == FieldType::Bit || it.base.nullable && !old.is_nullable() {
                return field_from_item(items, real);
            }
            field_from_field(old, false)
        }
        ItemKind::Sum(s) if s.window.is_none() => sum_field(items, item, s.imp.functype(), &s.args),
        ItemKind::TypeHolder(..) | ItemKind::ValuesColumn(_) => match (it.base.data_type, items.typelib(item)) {
            (t @ (FieldType::Enum | FieldType::Set), Some(typelib)) => {
                let definition = FieldDefinition {
                    field_type: t,
                    field_length: it.base.max_length,
                    charset: it.base.collation.collation,
                    interval: Some(typelib.clone()),
                    is_nullable: it.base.nullable,
                    ..FieldDefinition::default()
                };
                make_field(&definition, FieldPlace::default()).expect("there are columns of this type")
            }
            (FieldType::Null, _) => string_field(items, item),
            _ => field_from_type(items, item, false),
        },
        _ => field_from_item(items, item),
    }
}

/// `Item_sum::create_tmp_field` and those of its subclasses
fn sum_field(items: &Items, item: ItemId, function: Sumfunctype, args: &[ItemId]) -> Field {
    let base = &items[item].base;
    if matches!(
        function,
        Sumfunctype::Min | Sumfunctype::Max | Sumfunctype::FirstLastValue
    ) {
        if let (ItemKind::Field(_), Some(old)) = (&items[args[0]].kind, items.field_of(args[0])) {
            return field_from_field(old, true);
        }
        if items[args[0]].base.data_type.is_temporal() && items[args[0]].base.data_type != FieldType::Year {
            return field_from_type(items, item, false);
        }
    }
    match items[item].result_type() {
        ItemResult::Real => make(base, FieldType::Double, base.max_length, base.decimals.into(), false),
        ItemResult::Int => field(base, FieldType::Longlong, base.max_length),
        ItemResult::String => string_field(items, item),
        ItemResult::Decimal => decimal(base),
        ItemResult::Row => unreachable!("an aggregate has one value"),
    }
}
