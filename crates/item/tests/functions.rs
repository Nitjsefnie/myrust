// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
//! Functions with arguments of every type, against the answers of MySQL 9.7.4 (made by `tools/function_expressions.py` and
//! `tools/expression_cases.py`).

mod common;

use common::table::TestTable;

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
