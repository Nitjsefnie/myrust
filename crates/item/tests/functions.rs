// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
//! Functions with arguments of every type, against the answers of MySQL 9.7.4 (made by `tools/function_expressions.py` and
//! `tools/expression_cases.py`).

mod common;

use common::table::TestTable;
use gis::SpatialReferenceSystem;
use std::sync::Arc;

/// The system 4326 as MySQL's dictionary has it
const WGS_84: &[u8] = br#"GEOGCS["WGS 84",DATUM["World Geodetic System 1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.017453292519943278],AXIS["Lat",NORTH],AXIS["Lon",EAST]]"#;
use item::{EvalContext, Items, NoServices, OpenTables};
use mysys::my_temporal::TimeVal;
use mysys::my_time::{MysqlTime, TimestampType};
use session::Thd;
use strings::SqlString;

#[test]
fn numeric_functions_are_mysqls() {
    common::check_file(include_str!("numeric.tsv"), None);
}

#[test]
fn comparisons_are_mysqls() {
    common::check_file(include_str!("comparison.tsv"), None);
}

#[test]
fn lengths_and_places_are_mysqls() {
    common::check_file(include_str!("lengths.tsv"), None);
}

#[test]
fn string_functions_are_mysqls() {
    common::check_file(include_str!("strings.tsv"), None);
}

#[test]
fn functions_of_time_are_mysqls() {
    common::check_file(include_str!("times.tsv"), None);
}

#[test]
fn functions_of_addresses_are_mysqls() {
    common::check_file(include_str!("addresses.tsv"), None);
}

#[test]
fn regular_expressions_are_mysqls() {
    common::check_file(include_str!("regexps.tsv"), None);
}

#[test]
fn aggregates_are_mysqls() {
    let table = TestTable::new(include_str!("sum_table.tsv"));
    common::check_file(include_str!("aggregates.tsv"), Some(&table));
}

#[test]
fn functions_of_json_are_mysqls() {
    common::check_file(include_str!("json.tsv"), None);
}

#[test]
fn functions_of_vectors_are_mysqls() {
    common::check_file(include_str!("vectors.tsv"), None);
}

/// A parameter that stands for a text has the 31 decimals of one, and a date keeps its six.
#[test]
fn a_date_as_text_has_six_decimals_at_most() {
    let (mut thd, mut items, mut tables) = (Thd::new(1), Items::default(), OpenTables::default());
    let mut cx = EvalContext {
        thd: &mut thd,
        items: &mut items,
        tables: &mut tables,
        services: &NoServices,
    };
    let dt = MysqlTime::datetime(2020, 2, 29, 10, 20, 30, 1500);
    let clock = MysqlTime {
        time_type: TimestampType::Time,
        ..dt
    };
    let (mut date, mut time) = (SqlString::default(), SqlString::default());
    cx.datetime_to_string(&dt, 31, &mut date);
    cx.time_to_string(TimeVal::from(&clock), 31, &mut time);
    assert_eq!(date.as_bytes(), b"2020-02-29 10:20:30.001500");
    assert_eq!(time.as_bytes(), b"10:20:30.001500");
}

#[test]
fn functions_of_geometries_are_mysqls() {
    let _ = item::item_geofunc::ACQUIRE_SRS.set(|_, id| {
        let known = (id == 4326).then(|| SpatialReferenceSystem::parse(id, WGS_84));
        Ok(known.and_then(Result::ok).map(Arc::new))
    });
    common::check_file(include_str!("geometries.tsv"), None);
}
