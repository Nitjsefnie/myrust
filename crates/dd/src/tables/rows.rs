// Copyright (c) 2014, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/dd/impl/types/*_impl.cc (store_attributes, restore_attributes).

//! What is in the rows of the dictionary's tables: for each kind of object its columns, in the order of the table.

use crate::object_id::ObjectId;
use crate::properties::Properties;
use crate::raw_table::Exchange;
use crate::types::*;

/// The number of the object that another is a part of, and its own.
#[derive(Clone, Debug, Default)]
pub struct Part<T> {
    pub id: ObjectId,
    pub parent: ObjectId,
    pub object: T,
    /// Another number that its row names: of a column, an index or the schema.
    pub other: ObjectId,
}

/// The catalog `def`
const DEFAULT_CATALOG_ID: u64 = 1;

/// `Schema_impl`
pub fn schemata(s: &mut Schema, x: &mut Exchange) {
    x.id("id", &mut s.id);
    x.number("catalog_id", &mut { DEFAULT_CATALOG_ID });
    x.text("name", &mut s.name);
    x.ref_id("default_collation_id", &mut s.default_collation_id);
    x.number("created", &mut s.created);
    x.number("last_altered", &mut s.last_altered);
    x.properties("options", &mut s.options);
    x.enumeration("default_encryption", &mut s.default_encryption);
    x.properties("se_private_data", &mut s.se_private_data);
}

/// `Table_impl`, and `Abstract_table_impl`
pub fn table(t: &mut Table, x: &mut Exchange) {
    x.id("id", &mut t.id);
    x.number("schema_id", &mut t.schema_id);
    x.text("name", &mut t.name);
    x.enumeration("type", &mut { EnumTableType::BaseTable });
    x.text("engine", &mut t.engine);
    x.number("mysql_version_id", &mut t.mysql_version_id);
    x.enumeration("row_format", &mut t.row_format);
    x.ref_id("collation_id", &mut t.collation_id);
    x.text("comment", &mut t.comment);
    x.enumeration("hidden", &mut t.hidden);
    x.properties("options", &mut t.options);
    x.properties("se_private_data", &mut t.se_private_data);
    x.ref_id("se_private_id", &mut t.se_private_id);
    x.ref_id("tablespace_id", &mut t.tablespace_id.0);
    x.enumeration("partition_type", &mut t.partition_type);
    x.text_or_null("partition_expression", &mut t.partition_expression);
    x.text_or_null("partition_expression_utf8", &mut t.partition_expression_utf8);
    x.enumeration("default_partitioning", &mut t.default_partitioning);
    x.enumeration("subpartition_type", &mut t.subpartition_type);
    x.text_or_null("subpartition_expression", &mut t.subpartition_expression);
    x.text_or_null("subpartition_expression_utf8", &mut t.subpartition_expression_utf8);
    x.enumeration("default_subpartitioning", &mut t.default_subpartitioning);
    x.number("created", &mut t.created);
    x.number("last_altered", &mut t.last_altered);
    for name in [
        "view_definition",
        "view_definition_utf8",
        "view_check_option",
        "view_is_updatable",
        "view_algorithm",
        "view_security_type",
        "view_definer",
        "view_client_collation_id",
        "view_connection_collation_id",
        "view_column_names",
    ] {
        x.nothing(name);
    }
    x.number(
        "last_checked_for_upgrade_version_id",
        &mut t.last_checked_for_upgrade_version_id,
    );
    x.text_or_null("engine_attribute", &mut t.engine_attribute);
    x.text_or_null("secondary_engine_attribute", &mut t.secondary_engine_attribute);
}

/// `View_impl`
pub fn view(v: &mut View, x: &mut Exchange) {
    x.id("id", &mut v.id);
    x.number("schema_id", &mut v.schema_id);
    x.text("name", &mut v.name);
    x.enumeration("type", &mut v.type_);
    x.text("engine", &mut String::new());
    x.number("mysql_version_id", &mut v.mysql_version_id);
    x.nothing("row_format");
    x.nothing("collation_id");
    x.text("comment", &mut String::new());
    x.enumeration("hidden", &mut v.hidden);
    x.properties("options", &mut v.options);
    for name in [
        "se_private_data",
        "se_private_id",
        "tablespace_id",
        "partition_type",
        "partition_expression",
        "partition_expression_utf8",
        "default_partitioning",
        "subpartition_type",
        "subpartition_expression",
        "subpartition_expression_utf8",
        "default_subpartitioning",
    ] {
        x.nothing(name);
    }
    x.number("created", &mut v.created);
    x.number("last_altered", &mut v.last_altered);
    x.bytes("view_definition", &mut v.definition);
    x.text("view_definition_utf8", &mut v.definition_utf8);
    x.enumeration("view_check_option", &mut v.check_option);
    let mut updatable = u32::from(v.is_updatable) + 1;
    x.number("view_is_updatable", &mut updatable);
    v.is_updatable = updatable == 2;
    x.enumeration("view_algorithm", &mut v.algorithm);
    x.enumeration("view_security_type", &mut v.security_type);
    x.definer("view_definer", &mut v.definer_user, &mut v.definer_host);
    x.ref_id("view_client_collation_id", &mut v.client_collation_id);
    x.ref_id("view_connection_collation_id", &mut v.connection_collation_id);
    x.properties("view_column_names", &mut v.column_names);
    x.number("last_checked_for_upgrade_version_id", &mut 0u32);
    x.nothing("engine_attribute");
    x.nothing("secondary_engine_attribute");
}

/// `Column_impl`
pub fn columns(p: &mut Part<Column>, x: &mut Exchange) {
    let c = &mut p.object;
    x.id("id", &mut p.id);
    x.number("table_id", &mut p.parent);
    x.text("name", &mut c.name);
    x.number("ordinal_position", &mut c.ordinal_position);
    x.enumeration("type", &mut c.type_);
    x.flag("is_nullable", &mut c.is_nullable);
    x.flag("is_zerofill", &mut c.is_zerofill);
    x.flag("is_unsigned", &mut c.is_unsigned);
    x.number("char_length", &mut c.char_length);
    x.number("numeric_precision", &mut c.numeric_precision);
    x.opt_number("numeric_scale", &mut c.numeric_scale, &mut c.numeric_scale_null);
    let mut is_null = c.datetime_precision_null != 0;
    x.opt_number("datetime_precision", &mut c.datetime_precision, &mut is_null);
    c.datetime_precision_null = is_null.into();
    x.ref_id("collation_id", &mut c.collation_id);
    x.flag("has_no_default", &mut c.has_no_default);
    x.opt_bytes("default_value", &mut c.default_value, &mut c.default_value_null);
    x.opt_text(
        "default_value_utf8",
        &mut c.default_value_utf8,
        &mut c.default_value_utf8_null,
    );
    x.expression_or_null("default_option", &mut c.default_option);
    x.text_or_null("update_option", &mut c.update_option);
    x.flag("is_auto_increment", &mut c.is_auto_increment);
    x.flag("is_virtual", &mut c.is_virtual);
    x.expression_or_null("generation_expression", &mut c.generation_expression);
    x.text_or_null("generation_expression_utf8", &mut c.generation_expression_utf8);
    x.text("comment", &mut c.comment);
    x.enumeration("hidden", &mut c.hidden);
    x.properties("options", &mut c.options);
    x.properties("se_private_data", &mut c.se_private_data);
    x.enumeration("column_key", &mut c.column_key);
    x.text("column_type_utf8", &mut c.column_type_utf8);
    let (mut srs_id, mut is_null) = (c.srs_id.0.unwrap_or(0), c.srs_id.0.is_none());
    x.opt_number("srs_id", &mut srs_id, &mut is_null);
    c.srs_id = SrsId((!is_null).then_some(srs_id));
    x.flag("is_explicit_collation", &mut c.is_explicit_collation);
    x.text_or_null("engine_attribute", &mut c.engine_attribute);
    x.text_or_null("secondary_engine_attribute", &mut c.secondary_engine_attribute);
}

/// `Column_type_element_impl`, and that of a parameter
pub fn column_type_elements(p: &mut Part<ColumnTypeElement>, x: &mut Exchange) {
    x.number("column_id", &mut p.parent);
    x.number("element_index", &mut p.object.index);
    x.bytes("name", &mut p.object.name);
}

pub fn parameter_type_elements(p: &mut Part<ColumnTypeElement>, x: &mut Exchange) {
    x.number("parameter_id", &mut p.parent);
    x.number("element_index", &mut p.object.index);
    x.bytes("name", &mut p.object.name);
}

/// `Index_impl`
pub fn indexes(p: &mut Part<Index>, x: &mut Exchange) {
    let i = &mut p.object;
    x.id("id", &mut p.id);
    x.number("table_id", &mut p.parent);
    x.text("name", &mut i.name);
    x.enumeration("type", &mut i.type_);
    x.enumeration("algorithm", &mut i.algorithm);
    x.flag("is_algorithm_explicit", &mut i.is_algorithm_explicit);
    x.flag("is_visible", &mut i.is_visible);
    x.flag("is_generated", &mut i.is_generated);
    x.flag("hidden", &mut i.hidden);
    x.number("ordinal_position", &mut i.ordinal_position);
    x.text("comment", &mut i.comment);
    x.properties("options", &mut i.options);
    x.properties("se_private_data", &mut i.se_private_data);
    x.ref_id("tablespace_id", &mut i.tablespace_id.0);
    x.text("engine", &mut i.engine);
    x.text_or_null("engine_attribute", &mut i.engine_attribute);
    x.text_or_null("secondary_engine_attribute", &mut i.secondary_engine_attribute);
}

/// `Index_element_impl`; `other` is the number of its column.
pub fn index_column_usage(p: &mut Part<IndexElement>, x: &mut Exchange) {
    let e = &mut p.object;
    x.number("index_id", &mut p.parent);
    x.number("ordinal_position", &mut e.ordinal_position);
    x.number("column_id", &mut p.other);
    let mut is_null = e.length == u32::MAX;
    x.opt_number("length", &mut e.length, &mut is_null);
    if is_null {
        e.length = u32::MAX;
    }
    x.enumeration("order", &mut e.order);
    x.flag("hidden", &mut e.hidden);
}

/// `Foreign_key_impl`; `other` is the schema.
pub fn foreign_keys(p: &mut Part<ForeignKey>, x: &mut Exchange) {
    let f = &mut p.object;
    x.id("id", &mut p.id);
    x.number("schema_id", &mut p.other);
    x.number("table_id", &mut p.parent);
    x.text("name", &mut f.name);
    x.text_or_null("unique_constraint_name", &mut f.unique_constraint_name);
    x.enumeration("match_option", &mut f.match_option);
    x.enumeration("update_rule", &mut f.update_rule);
    x.enumeration("delete_rule", &mut f.delete_rule);
    x.text("referenced_table_catalog", &mut f.referenced_table_catalog_name);
    x.text("referenced_table_schema", &mut f.referenced_table_schema_name);
    x.text("referenced_table_name", &mut f.referenced_table_name);
    x.nothing("options");
}

/// `Foreign_key_element_impl`; `other` is the number of its column.
pub fn foreign_key_column_usage(p: &mut Part<ForeignKeyElement>, x: &mut Exchange) {
    x.number("foreign_key_id", &mut p.parent);
    x.number("ordinal_position", &mut p.object.ordinal_position);
    x.number("column_id", &mut p.other);
    x.text("referenced_column_name", &mut p.object.referenced_column_name);
}

/// `Check_constraint_impl`; `other` is the schema.
pub fn check_constraints(p: &mut Part<CheckConstraint>, x: &mut Exchange) {
    let c = &mut p.object;
    x.id("id", &mut p.id);
    x.number("schema_id", &mut p.other);
    x.number("table_id", &mut p.parent);
    x.text("name", &mut c.name);
    x.enumeration("enforced", &mut c.constraint_state);
    x.bytes("check_clause", &mut c.check_clause);
    x.text("check_clause_utf8", &mut c.check_clause_utf8);
}

/// `Partition_impl`
pub fn table_partitions(p: &mut Part<Partition>, x: &mut Exchange) {
    let o = &mut p.object;
    x.id("id", &mut p.id);
    x.number("table_id", &mut p.parent);
    x.ref_id("parent_partition_id", &mut o.parent_partition_id);
    x.number("number", &mut o.number);
    x.text("name", &mut o.name);
    x.text_or_null("description_utf8", &mut o.description_utf8);
    x.text("engine", &mut o.engine);
    x.text("comment", &mut o.comment);
    x.properties("options", &mut o.options);
    x.properties("se_private_data", &mut o.se_private_data);
    x.ref_id("se_private_id", &mut o.se_private_id);
    x.ref_id("tablespace_id", &mut o.tablespace_id.0);
}

/// `Partition_value_impl`
pub fn table_partition_values(p: &mut Part<PartitionValue>, x: &mut Exchange) {
    let v = &mut p.object;
    x.number("partition_id", &mut p.parent);
    x.number("list_num", &mut v.list_num);
    x.number("column_num", &mut v.column_num);
    x.opt_text("value_utf8", &mut v.value_utf8, &mut v.null_value);
    x.flag("max_value", &mut v.max_value);
}

/// `Partition_index_impl`; `other` is the number of the index.
pub fn index_partitions(p: &mut Part<PartitionIndex>, x: &mut Exchange) {
    let i = &mut p.object;
    x.number("partition_id", &mut p.parent);
    x.number("index_id", &mut p.other);
    x.properties("options", &mut i.options);
    x.properties("se_private_data", &mut i.se_private_data);
    x.ref_id("tablespace_id", &mut i.tablespace_id.0);
}

/// `Trigger_impl`; `other` is the schema.
pub fn triggers(p: &mut Part<Trigger>, x: &mut Exchange) {
    let t = &mut p.object;
    x.id("id", &mut p.id);
    x.number("schema_id", &mut p.other);
    x.text("name", &mut t.name);
    x.enumeration("event_type", &mut t.event_type);
    x.number("table_id", &mut p.parent);
    x.enumeration("action_timing", &mut t.action_timing);
    x.number("action_order", &mut t.action_order);
    x.bytes("action_statement", &mut t.action_statement);
    x.text("action_statement_utf8", &mut t.action_statement_utf8);
    x.timestamp("created", &mut t.created);
    x.timestamp("last_altered", &mut t.last_altered);
    x.number("sql_mode", &mut t.sql_mode);
    x.definer("definer", &mut t.definer_user, &mut t.definer_host);
    x.number("client_collation_id", &mut t.client_collation_id);
    x.number("connection_collation_id", &mut t.connection_collation_id);
    x.number("schema_collation_id", &mut t.schema_collation_id);
    x.nothing("options");
}

/// `View_table_impl`
pub fn view_table_usage(p: &mut Part<ViewTable>, x: &mut Exchange) {
    x.number("view_id", &mut p.parent);
    x.text("table_catalog", &mut p.object.table_catalog);
    x.text("table_schema", &mut p.object.table_schema);
    x.text("table_name", &mut p.object.table_name);
}

/// `View_routine_impl`
pub fn view_routine_usage(p: &mut Part<ViewRoutine>, x: &mut Exchange) {
    x.number("view_id", &mut p.parent);
    x.text("routine_catalog", &mut p.object.routine_catalog);
    x.text("routine_schema", &mut p.object.routine_schema);
    x.text("routine_name", &mut p.object.routine_name);
}

/// `Tablespace_impl`
pub fn tablespaces(t: &mut Tablespace, x: &mut Exchange) {
    x.id("id", &mut t.id);
    x.text("name", &mut t.name);
    x.properties("options", &mut t.options);
    x.properties("se_private_data", &mut t.se_private_data);
    x.text("comment", &mut t.comment);
    x.text("engine", &mut t.engine);
    x.text_or_null("engine_attribute", &mut t.engine_attribute);
}

/// `Tablespace_file_impl`
pub fn tablespace_files(p: &mut Part<TablespaceFile>, x: &mut Exchange) {
    x.number("tablespace_id", &mut p.parent);
    x.number("ordinal_position", &mut p.object.ordinal_position);
    x.text("file_name", &mut p.object.filename);
    x.properties("se_private_data", &mut p.object.se_private_data);
}

/// `Routine_impl`, and what `Function_impl` adds: the type of its value, which is that of its first parameter
pub fn routines(r: &mut Routine, x: &mut Exchange) {
    let mut result = match r.routine_type {
        EnumRoutineType::Function => r.parameters.first().cloned(),
        _ => None,
    };
    x.id("id", &mut r.id);
    x.number("schema_id", &mut r.schema_id);
    x.text("name", &mut r.name);
    x.enumeration("type", &mut r.routine_type);
    match &mut result {
        // What is read here is read again with the parameters.
        Some(p) => {
            x.enumeration("result_data_type", &mut p.data_type);
            x.text("result_data_type_utf8", &mut p.data_type_utf8);
            x.flag("result_is_zerofill", &mut p.is_zerofill);
            x.flag("result_is_unsigned", &mut p.is_unsigned);
            x.number("result_char_length", &mut p.char_length);
            x.opt_number(
                "result_numeric_precision",
                &mut p.numeric_precision,
                &mut p.numeric_precision_null,
            );
            x.opt_number("result_numeric_scale", &mut p.numeric_scale, &mut p.numeric_scale_null);
            x.opt_number(
                "result_datetime_precision",
                &mut p.datetime_precision,
                &mut p.datetime_precision_null,
            );
            x.number("result_collation_id", &mut p.collation_id);
        }
        None => {
            x.nothing("result_data_type");
            x.text("result_data_type_utf8", &mut String::new());
            for name in [
                "result_is_zerofill",
                "result_is_unsigned",
                "result_char_length",
                "result_numeric_precision",
                "result_numeric_scale",
                "result_datetime_precision",
                "result_collation_id",
            ] {
                x.nothing(name);
            }
        }
    }
    x.bytes("definition", &mut r.definition);
    x.text("definition_utf8", &mut r.definition_utf8);
    x.bytes("parameter_str", &mut r.parameter_str);
    x.flag("is_deterministic", &mut r.is_deterministic);
    x.enumeration("sql_data_access", &mut r.sql_data_access);
    x.enumeration("security_type", &mut r.security_type);
    x.definer("definer", &mut r.definer_user, &mut r.definer_host);
    x.number("sql_mode", &mut r.sql_mode);
    x.number("client_collation_id", &mut r.client_collation_id);
    x.number("connection_collation_id", &mut r.connection_collation_id);
    x.number("schema_collation_id", &mut r.schema_collation_id);
    x.number("created", &mut r.created);
    x.number("last_altered", &mut r.last_altered);
    x.text("comment", &mut r.comment);
    x.properties("options", &mut r.options);
    x.text("external_language", &mut r.external_language);
}

/// `Parameter_impl`
pub fn parameters(p: &mut Part<Parameter>, x: &mut Exchange) {
    let o = &mut p.object;
    x.id("id", &mut p.id);
    x.number("routine_id", &mut p.parent);
    x.number("ordinal_position", &mut o.ordinal_position);
    let mut mode = if o.parameter_mode_null {
        0
    } else {
        o.parameter_mode as u32
    };
    let mut is_null = o.parameter_mode_null;
    x.opt_number("mode", &mut mode, &mut is_null);
    o.parameter_mode_null = is_null;
    o.parameter_mode = EnumParameterMode::from_number(mode.into()).unwrap_or_default();
    x.opt_text("name", &mut o.name, &mut o.is_name_null);
    x.enumeration("data_type", &mut o.data_type);
    x.text("data_type_utf8", &mut o.data_type_utf8);
    x.flag("is_zerofill", &mut o.is_zerofill);
    x.flag("is_unsigned", &mut o.is_unsigned);
    x.number("char_length", &mut o.char_length);
    x.opt_number(
        "numeric_precision",
        &mut o.numeric_precision,
        &mut o.numeric_precision_null,
    );
    x.opt_number("numeric_scale", &mut o.numeric_scale, &mut o.numeric_scale_null);
    x.opt_number(
        "datetime_precision",
        &mut o.datetime_precision,
        &mut o.datetime_precision_null,
    );
    x.ref_id("collation_id", &mut o.collation_id);
    x.properties("options", &mut o.options);
}

/// `Event_impl`; times of the event itself are UTC.
pub fn events(e: &mut Event, x: &mut Exchange) {
    fn time(x: &mut Exchange, name: &str, value: &mut Option<i64>) {
        let to_text = |seconds: i64| crate::utils::my_time_t_to_ull_datetime(seconds as u64);
        let (mut n, mut is_null) = (value.map_or(0, to_text), value.is_none());
        x.opt_number(name, &mut n, &mut is_null);
        *value = (!is_null).then(|| crate::utils::ull_datetime_to_my_time_t(n));
    }
    x.id("id", &mut e.id);
    x.number("schema_id", &mut e.schema_id);
    x.text("name", &mut e.name);
    x.definer("definer", &mut e.definer_user, &mut e.definer_host);
    x.text("time_zone", &mut e.time_zone);
    x.bytes("definition", &mut e.definition);
    x.text("definition_utf8", &mut e.definition_utf8);
    time(x, "execute_at", &mut e.execute_at);
    let (mut n, mut is_null) = (e.interval_value.unwrap_or(0), e.interval_value.is_none());
    x.opt_number("interval_value", &mut n, &mut is_null);
    e.interval_value = (!is_null).then_some(n);
    let mut n = e.interval_field.map_or(0, |f| f as u32);
    let mut is_null = n == 0;
    x.opt_number("interval_field", &mut n, &mut is_null);
    e.interval_field = EnumIntervalField::from_number(n.into());
    x.number("sql_mode", &mut e.sql_mode);
    time(x, "starts", &mut e.starts);
    time(x, "ends", &mut e.ends);
    x.enumeration("status", &mut e.event_status);
    x.enumeration("on_completion", &mut e.on_completion);
    x.number("created", &mut e.created);
    x.number("last_altered", &mut e.last_altered);
    time(x, "last_executed", &mut e.last_executed);
    x.text("comment", &mut e.comment);
    x.number("originator", &mut e.originator);
    x.number("client_collation_id", &mut e.client_collation_id);
    x.number("connection_collation_id", &mut e.connection_collation_id);
    x.number("schema_collation_id", &mut e.schema_collation_id);
    x.nothing("options");
}

/// `Charset_impl`
#[derive(Default)]
pub struct Charset {
    pub id: u64,
    pub name: String,
    pub default_collation_id: u64,
    pub comment: String,
    pub mb_max_length: u32,
}

pub fn character_sets(c: &mut Charset, x: &mut Exchange) {
    x.id("id", &mut c.id);
    x.text("name", &mut c.name);
    x.number("default_collation_id", &mut c.default_collation_id);
    x.text("comment", &mut c.comment);
    x.number("mb_max_length", &mut c.mb_max_length);
    x.nothing("options");
}

/// `Collation_impl`
#[derive(Default)]
pub struct Collation {
    pub id: u64,
    pub name: String,
    pub charset_id: u64,
    pub is_compiled: bool,
    pub sort_length: u32,
    pub no_pad: bool,
}

pub fn collations(c: &mut Collation, x: &mut Exchange) {
    x.id("id", &mut c.id);
    x.text("name", &mut c.name);
    x.number("character_set_id", &mut c.charset_id);
    x.flag("is_compiled", &mut c.is_compiled);
    x.number("sort_length", &mut c.sort_length);
    let mut pad = u32::from(c.no_pad) + 1;
    x.number("pad_attribute", &mut pad);
    c.no_pad = pad == 2;
    x.nothing("options");
}

/// The one row of `dd_properties`
pub fn dd_properties(p: &mut Properties, x: &mut Exchange) {
    let mut text = p.raw_string().into_bytes();
    x.bytes("properties", &mut text);
    *p = Properties::parse(&String::from_utf8_lossy(&text)).unwrap_or_default();
}
