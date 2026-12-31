// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_class.h.

//! A session: `Thd`, its diagnostics area, its variables. It knows no table and no statement.

mod sql_error;
mod sql_mode;
mod system_variables;
mod thd;

pub use errors;
pub use sql_error::{DiagnosticsArea, DiagnosticsStatus, OkStatus, Reported, Severity, SqlCondition};
pub use sql_mode::*;
pub use system_variables::SystemVariables;
pub use thd::{InternalErrorHandler, KilledState, Slot, Thd, ThdShared};
