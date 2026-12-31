// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
//! Comparisons, conditions and choices, against the answers of MySQL 9.7.4 (made by `tools/comparison_expressions.py` and
//! `tools/expression_cases.py`).

mod common;

#[test]
fn comparisons_are_mysqls() {
    common::check_file(include_str!("comparison.tsv"));
}
