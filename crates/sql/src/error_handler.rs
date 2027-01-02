// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/error_handler.cc.

//! What becomes of the errors of a statement with IGNORE. Strict mode's handler is `Thd::strict_error_handler`.

use errors::*;
use handler::{Field, TableShare};
use session::{InternalErrorHandler, Severity, SqlCondition, Thd, message};

/// `Ignore_error_handler`
pub struct IgnoreErrorHandler;

impl InternalErrorHandler for IgnoreErrorHandler {
    fn is_for_ignore(&self) -> bool {
        true
    }
    fn handle_condition(&mut self, condition: &mut SqlCondition) -> bool {
        if matches!(
            condition.mysql_errno,
            ER_ROW_IS_REFERENCED_2
                | ER_NO_REFERENCED_ROW_2
                | ER_NO_REFERENCED_ROW
                | ER_ROW_IS_REFERENCED
                | ER_BAD_NULL_ERROR
                | ER_DUP_ENTRY
                | ER_DUP_ENTRY_WITH_KEY_NAME
                | ER_DUP_KEY
                | ER_VIEW_CHECK_FAILED
                | ER_NO_PARTITION_FOR_GIVEN_VALUE
                | ER_NO_PARTITION_FOR_GIVEN_VALUE_SILENT
                | ER_ROW_DOES_NOT_MATCH_GIVEN_PARTITION_SET
                | ER_CHECK_CONSTRAINT_VIOLATED
        ) {
            condition.severity = Severity::Warning;
        }
        false
    }
    fn as_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

/// `Dummy_error_handler`: nobody is told.
pub struct Silence;

impl InternalErrorHandler for Silence {
    fn handle_condition(&mut self, _: &mut SqlCondition) -> bool {
        true
    }
    fn as_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

/// `Key_length_error_handler`: with small pages the keys of some system tables are longer than a user's may be.
pub struct KeyLengthErrorHandler;

impl InternalErrorHandler for KeyLengthErrorHandler {
    fn handle_condition(&mut self, condition: &mut SqlCondition) -> bool {
        condition.mysql_errno == ER_TOO_LONG_KEY
    }
    fn as_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

/// What is read a second time here and once by MySQL warns once. Errors are told.
pub struct WarningsStand;

impl InternalErrorHandler for WarningsStand {
    fn handle_condition(&mut self, condition: &mut SqlCondition) -> bool {
        condition.severity != Severity::Error
    }
    fn as_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

/// `Functional_index_error_handler`: what is said of the hidden column of a functional index names the index instead.
pub struct FunctionalIndexErrorHandler {
    name: String,
    language: &'static str,
    /// `current_row_for_condition`
    row: u64,
}

impl FunctionalIndexErrorHandler {
    pub fn of(thd: &mut Thd, name: &str) -> Box<FunctionalIndexErrorHandler> {
        Box::new(FunctionalIndexErrorHandler {
            name: name.to_owned(),
            language: thd.message_language,
            row: thd.da().current_row_for_condition,
        })
    }

    /// `None`: the column is none of a functional index.
    pub fn of_field(thd: &mut Thd, share: &TableShare, field: &Field) -> Option<Box<FunctionalIndexErrorHandler>> {
        if !field.is_field_for_functional_index() {
            return None;
        }
        let has = |k: &&handler::Key| k.key_part.iter().any(|p| p.field_index == field.field_index);
        let key = share.keys.iter().find(has)?;
        Some(FunctionalIndexErrorHandler::of(thd, &key.name))
    }
}

impl InternalErrorHandler for FunctionalIndexErrorHandler {
    fn handle_condition(&mut self, condition: &mut SqlCondition) -> bool {
        let (code, print_row, is_error) = match condition.mysql_errno {
            ER_JSON_USED_AS_KEY => (ER_FUNCTIONAL_INDEX_ON_JSON_OR_GEOMETRY_FUNCTION, false, false),
            ER_TRUNCATED_WRONG_VALUE | WARN_DATA_TRUNCATED => (ER_WARN_DATA_TRUNCATED_FUNCTIONAL_INDEX, true, false),
            ER_JT_VALUE_OUT_OF_RANGE | ER_WARN_DATA_OUT_OF_RANGE => {
                (ER_WARN_DATA_OUT_OF_RANGE_FUNCTIONAL_INDEX, true, false)
            }
            ER_NUMERIC_JSON_VALUE_OUT_OF_RANGE => (ER_JSON_VALUE_OUT_OF_RANGE_FOR_FUNC_INDEX, false, false),
            ER_GENERATED_COLUMN_REF_AUTO_INC => (ER_FUNCTIONAL_INDEX_REF_AUTO_INCREMENT, false, false),
            ER_GENERATED_COLUMN_NAMED_FUNCTION_IS_NOT_ALLOWED | ER_GENERATED_COLUMN_FUNCTION_IS_NOT_ALLOWED => {
                (ER_FUNCTIONAL_INDEX_FUNCTION_IS_NOT_ALLOWED, false, false)
            }
            ER_WRONG_JSON_TABLE_VALUE => (ER_WRONG_MVI_VALUE, false, false),
            ER_WARN_INDEX_NOT_APPLICABLE => (ER_WARN_FUNC_INDEX_NOT_APPLICABLE, false, false),
            ER_DATA_TOO_LONG => (ER_FUNCTIONAL_INDEX_DATA_IS_TOO_LONG, false, true),
            ER_INVALID_JSON_VALUE_FOR_CAST => (ER_INVALID_JSON_VALUE_FOR_FUNC_INDEX, false, false),
            ER_GENERATED_COLUMN_ROW_VALUE => (ER_FUNCTIONAL_INDEX_ROW_VALUE_IS_NOT_ALLOWED, false, true),
            _ => return false,
        };
        let severity = if is_error { Severity::Error } else { condition.severity };
        let mut args = vec![(&self.name).into()];
        if print_row {
            args.push(self.row.into());
        }
        *condition = SqlCondition::new(code, severity, message(code, self.language, &args));
        false
    }
    fn as_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}
