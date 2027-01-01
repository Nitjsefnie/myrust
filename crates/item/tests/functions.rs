// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
//! Functions with arguments of every type, against the answers of MySQL 9.7.4 (made by `tools/function_expressions.py` and
//! `tools/expression_cases.py`).

mod common;

use common::table::TestTable;
use gis::SpatialReferenceSystem;
use std::sync::Arc;

/// The system 4326 as MySQL's dictionary has it
const WGS_84: &[u8] = br#"GEOGCS["WGS 84",DATUM["World Geodetic System 1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.017453292519943278],AXIS["Lat",NORTH],AXIS["Lon",EAST]]"#;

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

#[test]
fn functions_of_geometries_are_mysqls() {
    let _ = item::item_geofunc::ACQUIRE_SRS.set(|_, id| {
        let known = (id == 4326).then(|| SpatialReferenceSystem::parse(id, WGS_84));
        Ok(known.and_then(Result::ok).map(Arc::new))
    });
    common::check_file(include_str!("geometries.tsv"), None);
}
