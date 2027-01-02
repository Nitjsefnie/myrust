// Copyright (c) 2016, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, plugin/x/src/helper/sql_commands.h.

//! How a collection is told from another table: by its columns, as `information_schema` shows them.

use crate::admin_cmd_arguments::DOC_MEMBER_REGEX;

fn count_when(condition: &str) -> String {
    format!("COUNT(CASE WHEN ({condition}) THEN 1 ELSE NULL END)")
}

/// An expression in quotes: with `\` as an escape each one stands twice.
fn escape(regex: &str, no_backslash_escapes: bool) -> String {
    match no_backslash_escapes {
        true => regex.into(),
        false => regex.replace('\\', r"\\"),
    }
}

/// `JSON_EXTRACT_REGEX`, of the text that the dictionary has for an expression
fn json_extract_regex(member: &str) -> String {
    format!(r"json_extract\(`doc`,(_[[:alnum:]]+)?\\''{member}\\''\)")
}

pub fn count_doc() -> String {
    count_when("column_name = 'doc' AND data_type = 'json'")
}

pub fn count_id(no_backslash_escapes: bool) -> String {
    let regex = format!(r"^json_unquote\({}\)$", json_extract_regex(r"\$\._id"));
    let regex = escape(&regex, no_backslash_escapes);
    count_when(&format!(
        "column_name = '_id' AND generation_expression RLIKE '{regex}'"
    ))
}

pub fn count_gen(no_backslash_escapes: bool) -> String {
    let regex = escape(&json_extract_regex(DOC_MEMBER_REGEX), no_backslash_escapes);
    count_when(&format!(
        "column_name != '_id' AND column_name != 'doc' AND column_name != '_json_schema' AND generation_expression RLIKE \
         '{regex}'"
    ))
}

pub fn count_schema() -> String {
    count_when("column_name = '_json_schema'")
}

pub fn count_without_schema() -> String {
    count_when("column_name != '_json_schema'")
}

#[test]
fn expressions_in_quotes() {
    let id = |no_backslash_escapes| count_id(no_backslash_escapes);
    assert_eq!(
        id(false),
        "COUNT(CASE WHEN (column_name = '_id' AND generation_expression RLIKE \
         '^json_unquote\\\\(json_extract\\\\(`doc`,(_[[:alnum:]]+)?\\\\\\\\''\\\\$\\\\._id\\\\\\\\''\\\\)\\\\)$') THEN 1 ELSE NULL END)"
    );
    assert!(id(true).contains(r"(_[[:alnum:]]+)?\\''\$\._id\\''\)\)$'"));
}
