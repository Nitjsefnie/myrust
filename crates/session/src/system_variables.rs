// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/system_variables.h.

use crate::sql_mode::*;

/// `System_variables`: the session's copy of every system variable that has one, under its SQL name.
#[derive(Clone, Debug)]
pub struct SystemVariables {
    pub sql_mode: SqlMode,
    pub max_error_count: u64,
}

impl Default for SystemVariables {
    fn default() -> Self {
        SystemVariables {
            sql_mode: MODE_ONLY_FULL_GROUP_BY
                | MODE_STRICT_TRANS_TABLES
                | MODE_NO_ZERO_IN_DATE
                | MODE_NO_ZERO_DATE
                | MODE_ERROR_FOR_DIVISION_BY_ZERO
                | MODE_NO_ENGINE_SUBSTITUTION,
            max_error_count: 1024,
        }
    }
}
