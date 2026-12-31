// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
//! Functions with arguments of every type, against the answers of MySQL 9.7.4 (made by `tools/function_expressions.py` and
//! `tools/expression_cases.py`).

mod common;

#[test]
fn numeric_functions_are_mysqls() {
    common::check_file(include_str!("numeric.tsv"));
}

#[test]
fn comparisons_are_mysqls() {
    common::check_file(include_str!("comparison.tsv"));
}
