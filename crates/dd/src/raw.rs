// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/impl/types/*_impl.cc (store_attributes), sql/dd/impl/tables/collations.cc, character_sets.cc (populate).

//! The rows that the objects of the dictionary are in its tables. As long as the dictionary lies in files they are made from the objects
//! when somebody reads a table (`information_schema`, SHOW); a storage in InnoDB writes the same ones.

use crate::cache::Object;
use crate::object_id::{INVALID_OBJECT_ID, ObjectId};
use crate::properties::Properties;
use crate::types::*;
use crate::{DictionaryClient, Kind};
use session::{Reported, Thd};
use strings::{CharsetInfo, MY_CS_COMPILED, MY_CS_HIDDEN};

/// The statements that define the tables of the dictionary, and the views in `information_schema` on them.
pub const TABLES: &str = include_str!("definitions/tables.sql");
pub const SYSTEM_VIEWS: &str = include_str!("definitions/system_views.sql");

/// The value of a column.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Uint(u64),
    Int(i64),
    /// Of an ENUM the number of the name, from 1; of a SET the bits.
    Text(Vec<u8>),
    /// `YYYYMMDDhhmmss` in UTC.
    Timestamp(u64),
    /// Seconds since 1970, for a DATETIME in UTC.
    Datetime(i64),
    /// Microseconds since 1970, for a TIMESTAMP with a fraction.
    Micros(u64),
}

pub type Row = Vec<Value>;

fn text(s: &str) -> Value {
    Value::Text(s.as_bytes().to_vec())
}

fn or_null(s: &str) -> Value {
    if s.is_empty() { Value::Null } else { text(s) }
}

fn properties(p: &Properties) -> Value {
    or_null(&p.raw_string())
}

fn reference(id: ObjectId) -> Value {
    if id == INVALID_OBJECT_ID {
        Value::Null
    } else {
        Value::Uint(id)
    }
}

fn optional(v: impl Into<u64>, is_null: bool) -> Value {
    if is_null { Value::Null } else { Value::Uint(v.into()) }
}

macro_rules! numbers {
    ($($v:expr),* $(,)?) => { vec![$(Value::Uint($v as u64)),*] };
}

/// The number of a part of an object: MySQL's tables count them on their own.
fn part_id(object: ObjectId, ordinal: usize) -> ObjectId {
    object << 16 | ordinal as u64
}

const CATALOG_ID: u64 = 1;

/// All rows of a table of the dictionary, as the session sees them. `None`: there is no such table.
pub fn rows(thd: &mut Thd, table: &str) -> Result<Option<Vec<Row>>, Reported> {
    let mut out = Vec::new();
    match table {
        "catalogs" => {
            let schema = DictionaryClient::acquire_schema(thd, crate::bootstrapper::MYSQL_SCHEMA_NAME)?;
            let created = schema.map_or(0, |s| s.created);
            let time = Value::Timestamp(created);
            out.push(vec![
                Value::Uint(CATALOG_ID),
                text("def"),
                time.clone(),
                time,
                Value::Null,
            ]);
        }
        "character_sets" => out.extend(collations().filter(|cs| cs.is_primary()).map(|cs| {
            vec![
                Value::Uint(cs.number.into()),
                text(cs.csname),
                Value::Uint(cs.number.into()),
                text(cs.comment),
                Value::Uint(cs.mbmaxlen.into()),
                Value::Null,
            ]
        })),
        "collations" => out.extend(collations().map(|cs| {
            vec![
                Value::Uint(cs.number.into()),
                text(cs.m_coll_name),
                Value::Uint(primary(cs).number.into()),
                Value::Uint((cs.state & MY_CS_COMPILED != 0).into()),
                Value::Uint(cs.strxfrm_multiply.into()),
                Value::Uint(if cs.pad_attribute == strings::Pad::NoPad { 2 } else { 1 }),
                Value::Null,
            ]
        })),
        "schemata" => {
            for object in objects(thd, Kind::Schema)? {
                if let Object::Schema(s) = object {
                    out.push(schema_row(&s));
                }
            }
        }
        "tables"
        | "columns"
        | "column_type_elements"
        | "indexes"
        | "index_column_usage"
        | "foreign_keys"
        | "foreign_key_column_usage"
        | "check_constraints"
        | "table_partitions"
        | "table_partition_values"
        | "index_partitions"
        | "triggers"
        | "view_table_usage"
        | "view_routine_usage" => {
            for object in objects(thd, Kind::AbstractTable)? {
                match &object {
                    Object::Table(t) => table_rows(table, t, &mut out),
                    Object::View(v) => view_rows(table, v, &mut out),
                    _ => {}
                }
            }
        }
        "routines" | "parameters" | "parameter_type_elements" => {
            for object in objects(thd, Kind::Routine)? {
                if let Object::Routine(r) = object {
                    routine_rows(table, &r, &mut out);
                }
            }
        }
        "events" => {
            for object in objects(thd, Kind::Event)? {
                if let Object::Event(e) = object {
                    out.push(event_row(&e));
                }
            }
        }
        "tablespaces" | "tablespace_files" => {
            for object in objects(thd, Kind::Tablespace)? {
                if let Object::Tablespace(t) = object {
                    tablespace_rows(table, &t, &mut out);
                }
            }
        }
        "resource_groups" => {
            for (id, name, group_type) in [(1, "USR_default", 2), (2, "SYS_default", 1)] {
                let mut row = vec![Value::Uint(id), text(name)];
                row.extend(numbers![group_type, 1]);
                row.extend([text(""), Value::Int(0), Value::Null]);
                out.push(row);
            }
        }
        "st_spatial_reference_systems" => {
            let time = Value::Timestamp(19700101000001);
            let mut row = vec![Value::Uint(0), Value::Uint(CATALOG_ID), text(""), time.clone(), time];
            row.extend([Value::Null, Value::Null, text(""), Value::Null, Value::Null]);
            out.push(row);
        }
        // What was measured of tables is not kept yet.
        "column_statistics" | "index_stats" | "table_stats" => {}
        "dd_properties" => out.push(vec![text("DD_VERSION=90200")]),
        _ => return Ok(None),
    }
    Ok(Some(out))
}

fn collations() -> impl Iterator<Item = &'static CharsetInfo> {
    strings::all_charsets().iter().filter(|cs| cs.state & MY_CS_HIDDEN == 0)
}

fn primary(cs: &'static CharsetInfo) -> &'static CharsetInfo {
    strings::find_primary(cs.csname.as_bytes()).unwrap_or(cs)
}

fn objects(thd: &mut Thd, kind: Kind) -> Result<Vec<Object>, Reported> {
    DictionaryClient::fetch_components(thd, kind)
}

/// `Schema_impl::store_attributes`
fn schema_row(s: &Schema) -> Row {
    vec![
        Value::Uint(s.id),
        Value::Uint(CATALOG_ID),
        text(&s.name),
        Value::Uint(s.default_collation_id),
        Value::Timestamp(s.created),
        Value::Timestamp(s.last_altered),
        properties(&s.options),
        Value::Uint(s.default_encryption as u64),
        properties(&s.se_private_data),
    ]
}

fn definer(user: &str, host: &str) -> Value {
    text(&format!("{user}@{host}"))
}

/// The rows of a table, or of its parts.
fn table_rows(table: &str, t: &Table, out: &mut Vec<Row>) {
    let column_id = |opx: u32| Value::Uint(part_id(t.id, opx as usize));
    match table {
        "tables" => out.push(table_row(t)),
        "columns" => out.extend(t.columns.iter().enumerate().map(|(i, c)| column_row(t.id, i, c))),
        "column_type_elements" => t
            .columns
            .iter()
            .enumerate()
            .for_each(|(i, c)| element_rows(t.id, i, c, out)),
        "indexes" => out.extend(t.indexes.iter().enumerate().map(|(i, index)| index_row(t.id, i, index))),
        "index_column_usage" => {
            for (i, index) in t.indexes.iter().enumerate() {
                out.extend(index.elements.iter().map(|e| {
                    vec![
                        Value::Uint(part_id(t.id, i)),
                        Value::Uint(e.ordinal_position.into()),
                        column_id(e.column_opx),
                        optional(e.length, e.length == u32::MAX),
                        Value::Uint(e.order as u64),
                        Value::Uint(e.hidden.into()),
                    ]
                }));
            }
        }
        "foreign_keys" => out.extend(t.foreign_keys.iter().enumerate().map(|(i, fk)| {
            vec![
                Value::Uint(part_id(t.id, i)),
                Value::Uint(t.schema_id),
                Value::Uint(t.id),
                text(&fk.name),
                or_null(&fk.unique_constraint_name),
                Value::Uint(fk.match_option as u64),
                Value::Uint(fk.update_rule as u64),
                Value::Uint(fk.delete_rule as u64),
                text(&fk.referenced_table_catalog_name),
                text(&fk.referenced_table_schema_name),
                text(&fk.referenced_table_name),
                Value::Null,
            ]
        })),
        "foreign_key_column_usage" => {
            for (i, fk) in t.foreign_keys.iter().enumerate() {
                out.extend(fk.elements.iter().map(|e| {
                    vec![
                        Value::Uint(part_id(t.id, i)),
                        Value::Uint(e.ordinal_position.into()),
                        column_id(e.column_opx),
                        text(&e.referenced_column_name),
                    ]
                }));
            }
        }
        "check_constraints" => out.extend(t.check_constraints.iter().enumerate().map(|(i, c)| {
            vec![
                Value::Uint(part_id(t.id, i)),
                Value::Uint(t.schema_id),
                Value::Uint(t.id),
                text(&c.name),
                Value::Uint(c.constraint_state as u64),
                Value::Text(c.check_clause.clone()),
                text(&c.check_clause_utf8),
            ]
        })),
        "triggers" => out.extend(t.triggers.iter().enumerate().map(|(i, g)| trigger_row(t, i, g))),
        "table_partitions" | "table_partition_values" | "index_partitions" => {
            let mut number = 0;
            for p in &t.partitions {
                let own = partition_rows(table, t, p, None, &mut number, out);
                for sub in &p.subpartitions {
                    partition_rows(table, t, sub, Some(own), &mut number, out);
                }
            }
        }
        _ => {}
    }
}

/// `Table_impl::store_attributes`, `Abstract_table_impl::store_attributes`
fn table_row(t: &Table) -> Row {
    let mut row = vec![
        Value::Uint(t.id),
        Value::Uint(t.schema_id),
        text(&t.name),
        Value::Uint(EnumTableType::BaseTable as u64),
        text(&t.engine),
        Value::Uint(t.mysql_version_id.into()),
        Value::Uint(t.row_format as u64),
        reference(t.collation_id),
        text(&t.comment),
        Value::Uint(t.hidden as u64),
        properties(&t.options),
        properties(&t.se_private_data),
        reference(t.se_private_id),
        reference(t.tablespace_id.0),
        optional(t.partition_type as u64, t.partition_type == EnumPartitionType::None),
        or_null(&t.partition_expression),
        or_null(&t.partition_expression_utf8),
        optional(
            t.default_partitioning as u64,
            t.default_partitioning == EnumDefaultPartitioning::None,
        ),
        optional(
            t.subpartition_type as u64,
            t.subpartition_type == EnumSubpartitionType::None,
        ),
        or_null(&t.subpartition_expression),
        or_null(&t.subpartition_expression_utf8),
        optional(
            t.default_subpartitioning as u64,
            t.default_subpartitioning == EnumDefaultPartitioning::None,
        ),
        Value::Timestamp(t.created),
        Value::Timestamp(t.last_altered),
    ];
    row.extend(vec![Value::Null; 10]);
    row.extend([
        Value::Uint(t.last_checked_for_upgrade_version_id.into()),
        or_null(&t.engine_attribute),
        or_null(&t.secondary_engine_attribute),
    ]);
    row
}

/// `View_impl::store_attributes`; the parts of a view.
fn view_rows(table: &str, v: &View, out: &mut Vec<Row>) {
    match table {
        "tables" => {
            let mut row = vec![
                Value::Uint(v.id),
                Value::Uint(v.schema_id),
                text(&v.name),
                Value::Uint(v.type_ as u64),
                text(""),
                Value::Uint(v.mysql_version_id.into()),
                Value::Null,
                Value::Null,
                text(""),
                Value::Uint(v.hidden as u64),
                properties(&v.options),
            ];
            row.extend(vec![Value::Null; 11]);
            row.extend([
                Value::Timestamp(v.created),
                Value::Timestamp(v.last_altered),
                Value::Text(v.definition.clone()),
                text(&v.definition_utf8),
                Value::Uint(v.check_option as u64),
                Value::Uint(if v.is_updatable { 2 } else { 1 }),
                Value::Uint(v.algorithm as u64),
                Value::Uint(v.security_type as u64),
                definer(&v.definer_user, &v.definer_host),
                Value::Uint(v.client_collation_id),
                Value::Uint(v.connection_collation_id),
                properties(&v.column_names),
                Value::Uint(0),
                Value::Null,
                Value::Null,
            ]);
            out.push(row);
        }
        "columns" => out.extend(v.columns.iter().enumerate().map(|(i, c)| column_row(v.id, i, c))),
        "column_type_elements" => v
            .columns
            .iter()
            .enumerate()
            .for_each(|(i, c)| element_rows(v.id, i, c, out)),
        "view_table_usage" => out.extend(v.tables.iter().map(|t| {
            let names = [&t.table_catalog, &t.table_schema, &t.table_name].map(|n| text(n));
            std::iter::once(Value::Uint(v.id)).chain(names).collect()
        })),
        "view_routine_usage" => out.extend(v.routines.iter().map(|r| {
            let names = [&r.routine_catalog, &r.routine_schema, &r.routine_name].map(|n| text(n));
            std::iter::once(Value::Uint(v.id)).chain(names).collect()
        })),
        _ => {}
    }
}

/// `Column_impl::store_attributes`
fn column_row(table: ObjectId, i: usize, c: &Column) -> Row {
    vec![
        Value::Uint(part_id(table, i)),
        Value::Uint(table),
        text(&c.name),
        Value::Uint(c.ordinal_position.into()),
        Value::Uint(c.type_ as u64),
        Value::Uint(c.is_nullable.into()),
        Value::Uint(c.is_zerofill.into()),
        Value::Uint(c.is_unsigned.into()),
        Value::Uint(c.char_length as u32 as u64),
        Value::Uint(c.numeric_precision.into()),
        optional(c.numeric_scale, c.numeric_scale_null),
        optional(c.datetime_precision, c.datetime_precision_null != 0),
        reference(c.collation_id),
        Value::Uint(c.has_no_default.into()),
        if c.default_value_null {
            Value::Null
        } else {
            Value::Text(c.default_value.clone())
        },
        if c.default_value_utf8_null {
            Value::Null
        } else {
            text(&c.default_value_utf8)
        },
        or_null(&c.default_option),
        or_null(&c.update_option),
        Value::Uint(c.is_auto_increment.into()),
        Value::Uint(c.is_virtual.into()),
        or_null(&c.generation_expression),
        or_null(&c.generation_expression_utf8),
        text(&c.comment),
        Value::Uint(c.hidden as u64),
        properties(&c.options),
        properties(&c.se_private_data),
        Value::Uint(c.column_key as u64),
        text(&c.column_type_utf8),
        c.srs_id.0.map_or(Value::Null, |id| Value::Uint(id.into())),
        Value::Uint(c.is_explicit_collation.into()),
        or_null(&c.engine_attribute),
        or_null(&c.secondary_engine_attribute),
    ]
}

fn element_rows(table: ObjectId, i: usize, c: &Column, out: &mut Vec<Row>) {
    let id = part_id(table, i);
    out.extend(c.elements.iter().map(|e| {
        vec![
            Value::Uint(id),
            Value::Uint(e.index.into()),
            Value::Text(e.name.clone()),
        ]
    }));
}

/// `Index_impl::store_attributes`
fn index_row(table: ObjectId, i: usize, index: &Index) -> Row {
    vec![
        Value::Uint(part_id(table, i)),
        Value::Uint(table),
        text(&index.name),
        Value::Uint(index.type_ as u64),
        Value::Uint(index.algorithm as u64),
        Value::Uint(index.is_algorithm_explicit.into()),
        Value::Uint(index.is_visible.into()),
        Value::Uint(index.is_generated.into()),
        Value::Uint(index.hidden.into()),
        Value::Uint(index.ordinal_position.into()),
        text(&index.comment),
        properties(&index.options),
        properties(&index.se_private_data),
        reference(index.tablespace_id.0),
        text(&index.engine),
        or_null(&index.engine_attribute),
        or_null(&index.secondary_engine_attribute),
    ]
}

/// `Trigger_impl::store_attributes`
fn trigger_row(t: &Table, i: usize, g: &Trigger) -> Row {
    vec![
        Value::Uint(part_id(t.id, i)),
        Value::Uint(t.schema_id),
        text(&g.name),
        Value::Uint(g.event_type as u64),
        Value::Uint(t.id),
        Value::Uint(g.action_timing as u64),
        Value::Uint(g.action_order.into()),
        Value::Text(g.action_statement.clone()),
        text(&g.action_statement_utf8),
        Value::Micros(g.created),
        Value::Micros(g.last_altered),
        Value::Uint(g.sql_mode),
        definer(&g.definer_user, &g.definer_host),
        Value::Uint(g.client_collation_id),
        Value::Uint(g.connection_collation_id),
        Value::Uint(g.schema_collation_id),
        Value::Null,
    ]
}

/// `Partition_impl::store_attributes` and its parts; gives the number of the partition.
fn partition_rows(
    table: &str,
    t: &Table,
    p: &Partition,
    parent: Option<ObjectId>,
    number: &mut usize,
    out: &mut Vec<Row>,
) -> ObjectId {
    let id = part_id(t.id, *number);
    *number += 1;
    match table {
        "table_partitions" => out.push(vec![
            Value::Uint(id),
            Value::Uint(t.id),
            parent.map_or(Value::Null, Value::Uint),
            Value::Uint(p.number.into()),
            text(&p.name),
            or_null(&p.description_utf8),
            text(&p.engine),
            text(&p.comment),
            properties(&p.options),
            properties(&p.se_private_data),
            reference(p.se_private_id),
            reference(p.tablespace_id.0),
        ]),
        "table_partition_values" => out.extend(p.values.iter().map(|v| {
            vec![
                Value::Uint(id),
                Value::Uint(v.list_num.into()),
                Value::Uint(v.column_num.into()),
                if v.null_value { Value::Null } else { text(&v.value_utf8) },
                Value::Uint(v.max_value.into()),
            ]
        })),
        _ => out.extend(p.indexes.iter().map(|x| {
            vec![
                Value::Uint(id),
                Value::Uint(part_id(t.id, x.index_opx as usize)),
                properties(&x.options),
                properties(&x.se_private_data),
                reference(x.tablespace_id.0),
            ]
        })),
    }
    id
}

/// `Routine_impl::store_attributes`, `Function_impl::store_attributes`; the parameters.
fn routine_rows(table: &str, r: &Routine, out: &mut Vec<Row>) {
    let is_function = r.routine_type == EnumRoutineType::Function;
    if table == "routines" {
        let mut row = vec![
            Value::Uint(r.id),
            Value::Uint(r.schema_id),
            text(&r.name),
            Value::Uint(r.routine_type as u64),
        ];
        match r.parameters.first().filter(|_| is_function) {
            Some(result) => row.extend(type_values(result)),
            None => {
                row.extend([Value::Null, text("")]);
                row.extend(vec![Value::Null; 7]);
            }
        }
        row.extend([
            Value::Text(r.definition.clone()),
            text(&r.definition_utf8),
            Value::Text(r.parameter_str.clone()),
            Value::Uint(r.is_deterministic.into()),
            Value::Uint(r.sql_data_access as u64),
            Value::Uint(r.security_type as u64),
            definer(&r.definer_user, &r.definer_host),
            Value::Uint(r.sql_mode),
            Value::Uint(r.client_collation_id),
            Value::Uint(r.connection_collation_id),
            Value::Uint(r.schema_collation_id),
            Value::Timestamp(r.created),
            Value::Timestamp(r.last_altered),
            text(&r.comment),
            properties(&r.options),
            text(&r.external_language),
        ]);
        out.push(row);
        return;
    }
    for (i, p) in r.parameters.iter().enumerate() {
        let id = part_id(r.id, i);
        if table == "parameter_type_elements" {
            let row = |e: &ColumnTypeElement| {
                vec![
                    Value::Uint(id),
                    Value::Uint(e.index.into()),
                    Value::Text(e.name.clone()),
                ]
            };
            out.extend(p.elements.iter().map(row));
            continue;
        }
        let mut row = vec![
            Value::Uint(id),
            Value::Uint(r.id),
            Value::Uint(p.ordinal_position.into()),
            optional(p.parameter_mode as u64, p.parameter_mode_null),
            if p.is_name_null { Value::Null } else { text(&p.name) },
        ];
        row.extend(type_values(p));
        row.push(properties(&p.options));
        out.push(row);
    }
}

fn type_values(p: &Parameter) -> [Value; 9] {
    [
        Value::Uint(p.data_type as u64),
        text(&p.data_type_utf8),
        Value::Uint(p.is_zerofill.into()),
        Value::Uint(p.is_unsigned.into()),
        Value::Uint(p.char_length),
        optional(p.numeric_precision, p.numeric_precision_null),
        optional(p.numeric_scale, p.numeric_scale_null),
        optional(p.datetime_precision, p.datetime_precision_null),
        reference(p.collation_id),
    ]
}

/// `Event_impl::store_attributes`
fn event_row(e: &Event) -> Row {
    let time = |t: Option<i64>| t.map_or(Value::Null, Value::Datetime);
    vec![
        Value::Uint(e.id),
        Value::Uint(e.schema_id),
        text(&e.name),
        definer(&e.definer_user, &e.definer_host),
        text(&e.time_zone),
        Value::Text(e.definition.clone()),
        text(&e.definition_utf8),
        time(e.execute_at),
        e.interval_value.map_or(Value::Null, |v| Value::Uint(v.into())),
        e.interval_field.map_or(Value::Null, |v| Value::Uint(v as u64)),
        Value::Uint(e.sql_mode),
        time(e.starts),
        time(e.ends),
        Value::Uint(e.event_status as u64),
        Value::Uint(e.on_completion as u64),
        Value::Timestamp(e.created),
        Value::Timestamp(e.last_altered),
        time(e.last_executed),
        text(&e.comment),
        Value::Uint(e.originator),
        Value::Uint(e.client_collation_id),
        Value::Uint(e.connection_collation_id),
        Value::Uint(e.schema_collation_id),
        Value::Null,
    ]
}

fn tablespace_rows(table: &str, t: &Tablespace, out: &mut Vec<Row>) {
    if table == "tablespaces" {
        out.push(vec![
            Value::Uint(t.id),
            text(&t.name),
            properties(&t.options),
            properties(&t.se_private_data),
            text(&t.comment),
            text(&t.engine),
            or_null(&t.engine_attribute),
        ]);
        return;
    }
    out.extend(t.files.iter().map(|f| {
        vec![
            Value::Uint(t.id),
            Value::Uint(f.ordinal_position.into()),
            text(&f.filename),
            properties(&f.se_private_data),
        ]
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every table is there, and the rows of an object have as many values as the table has columns.
    #[test]
    fn rows_fit_their_tables() {
        let columns = |name: &str| {
            let start = TABLES
                .find(&format!("CREATE TABLE mysql.{name} ("))
                .expect("it is defined");
            let body = &TABLES[start..start + TABLES[start..].find("\n) ").expect("it ends")];
            let is_key = |l: &str| ["PRIMARY", "UNIQUE", "KEY", "FOREIGN"].iter().any(|k| l.starts_with(k));
            body.lines()
                .skip(1)
                .map(|l| l.trim_start())
                .filter(|l| !is_key(l))
                .count()
        };
        let mut table = Table::default();
        table.add_column().elements.push(ColumnTypeElement::default());
        table.add_index().elements.push(IndexElement {
            column_opx: 0,
            ..IndexElement::default()
        });
        table.foreign_keys.push(ForeignKey {
            elements: vec![ForeignKeyElement {
                column_opx: 0,
                ..ForeignKeyElement::default()
            }],
            ..ForeignKey::default()
        });
        table.check_constraints.push(CheckConstraint::default());
        table.triggers.push(Trigger::default());
        table.partitions.push(Partition {
            values: vec![PartitionValue::default()],
            indexes: vec![PartitionIndex {
                index_opx: 0,
                ..PartitionIndex::default()
            }],
            ..Partition::default()
        });
        let mut view = View::default();
        view.tables.push(ViewTable::default());
        view.routines.push(ViewRoutine::default());
        let routine = Routine {
            parameters: vec![Parameter::default()],
            ..Routine::default()
        };
        let space = Tablespace {
            files: vec![TablespaceFile::default()],
            ..Tablespace::default()
        };
        for name in [
            "tables",
            "columns",
            "column_type_elements",
            "indexes",
            "index_column_usage",
            "foreign_keys",
            "foreign_key_column_usage",
            "check_constraints",
            "triggers",
            "table_partitions",
            "table_partition_values",
            "index_partitions",
            "view_table_usage",
            "view_routine_usage",
            "routines",
            "parameters",
            "tablespaces",
            "tablespace_files",
            "events",
            "schemata",
        ] {
            let mut rows = Vec::new();
            match name {
                "routines" | "parameters" => routine_rows(name, &routine, &mut rows),
                "tablespaces" | "tablespace_files" => tablespace_rows(name, &space, &mut rows),
                "events" => rows.push(event_row(&Event::default())),
                "schemata" => rows.push(schema_row(&Schema::default())),
                _ => {
                    table_rows(name, &table, &mut rows);
                    view_rows(name, &view, &mut rows);
                }
            }
            assert!(!rows.is_empty(), "{name}");
            rows.iter()
                .for_each(|row| assert_eq!(row.len(), columns(name), "{name}"));
        }
    }
}
