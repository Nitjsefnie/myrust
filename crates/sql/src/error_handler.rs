// Copyright (c) 2013, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/error_handler.cc.

//! What becomes of the errors of a statement with IGNORE. Strict mode's handler is `Thd::strict_error_handler`.

use errors::*;
use session::{InternalErrorHandler, Severity, SqlCondition};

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
