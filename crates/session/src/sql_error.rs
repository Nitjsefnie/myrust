// Copyright (c) 1995, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_error.h.

/// Proof that an error stands in the diagnostics area: MySQL's `true`. Only this crate can make one.
#[derive(Debug, PartialEq, Eq)]
pub struct Reported(pub(crate) ());

/// `Sql_condition::enum_severity_level`
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Note,
    Warning,
    Error,
}

/// `Sql_condition`: one row of `SHOW WARNINGS`.
#[derive(Clone, Debug)]
pub struct SqlCondition {
    pub mysql_errno: u32,
    pub sqlstate: [u8; 5],
    pub severity: Severity,
    pub message_text: Vec<u8>,
    pub class_origin: Vec<u8>,
    pub subclass_origin: Vec<u8>,
    pub constraint_catalog: Vec<u8>,
    pub constraint_schema: Vec<u8>,
    pub constraint_name: Vec<u8>,
    pub catalog_name: Vec<u8>,
    pub schema_name: Vec<u8>,
    pub table_name: Vec<u8>,
    pub column_name: Vec<u8>,
    pub cursor_name: Vec<u8>,
}

impl SqlCondition {
    pub fn new(mysql_errno: u32, severity: Severity, message_text: Vec<u8>) -> SqlCondition {
        let mut sqlstate = [0; 5];
        sqlstate.copy_from_slice(errors::sqlstate(mysql_errno).as_bytes());
        SqlCondition::new_with_state(mysql_errno, sqlstate, severity, message_text)
    }

    /// `Sql_condition(..., returned_sqlstate, ...)`: with an SQLSTATE that is not the one of the number.
    pub fn new_with_state(
        mysql_errno: u32,
        sqlstate: [u8; 5],
        severity: Severity,
        message_text: Vec<u8>,
    ) -> SqlCondition {
        let mut new = SqlCondition {
            mysql_errno,
            sqlstate,
            severity,
            message_text,
            class_origin: Vec::new(),
            subclass_origin: Vec::new(),
            constraint_catalog: Vec::new(),
            constraint_schema: Vec::new(),
            constraint_name: Vec::new(),
            catalog_name: Vec::new(),
            schema_name: Vec::new(),
            table_name: Vec::new(),
            column_name: Vec::new(),
            cursor_name: Vec::new(),
        };
        new.set_class_origins();
        new
    }

    /// `set_class_origins`: whether the class and the subclass of the SQLSTATE are those of the standard.
    pub fn set_class_origins(&mut self) {
        const ISO: &[u8] = b"ISO 9075";
        const MYSQL: &[u8] = b"MySQL";
        let is_iso = matches!(self.sqlstate[0], b'0'..=b'4' | b'A'..=b'H');
        self.class_origin = if is_iso { ISO } else { MYSQL }.into();
        let subclass_is_iso = is_iso || &self.sqlstate[2..] == b"000";
        self.subclass_origin = if subclass_is_iso { ISO } else { MYSQL }.into();
    }
}

/// What `set_ok_status` got: the numbers of an OK packet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OkStatus {
    pub affected_rows: u64,
    pub last_insert_id: u64,
    pub message: Vec<u8>,
}

/// `Diagnostics_area::enum_diagnostics_status`
#[derive(Clone, Debug, Default)]
pub enum DiagnosticsStatus {
    #[default]
    Empty,
    Ok(OkStatus),
    Eof,
    Error(Box<SqlCondition>),
    /// The answer went out already.
    Disabled,
}

/// `Diagnostics_area`: how the statement ended, and the conditions it raised.
#[derive(Clone, Debug, Default)]
pub struct DiagnosticsArea {
    pub status: DiagnosticsStatus,
    pub conditions: Vec<SqlCondition>,
    /// Conditions raised, kept ones and those beyond `max_error_count`, by severity (`Severity as usize`).
    pub counts: [u64; 3],
    /// `m_saved_error_count`, `m_saved_warn_count`: those of the statement before, which `@@error_count` and `@@warning_count` tell.
    pub saved_counts: [u64; 3],
    pub current_row_for_condition: u64,
    /// Conditions that this statement raised, as `m_current_statement_cond_count`. A command that is no statement (ping,
    /// quit) goes on counting from the statement before it.
    pub current_statement_cond_count: u32,
    /// `m_last_statement_cond_count`: the number of warnings that the OK or EOF packet tells.
    pub last_statement_cond_count: u32,
    /// The answer went out.
    pub is_sent: bool,
    /// `m_preexisting_sql_conditions`: so many of the first conditions were there when a handler of a stored program began.
    pub(crate) preexisting: usize,
}

impl DiagnosticsArea {
    /// `is_set`: the statement has ended, one way or the other.
    pub fn is_set(&self) -> bool {
        !matches!(self.status, DiagnosticsStatus::Empty)
    }

    pub fn is_ok(&self) -> bool {
        matches!(self.status, DiagnosticsStatus::Ok(_))
    }

    /// An error stays, and so does the mark that no answer is wanted.
    fn may_end_well(&self) -> bool {
        !matches!(self.status, DiagnosticsStatus::Error(_) | DiagnosticsStatus::Disabled)
    }

    pub fn set_ok_status(&mut self, status: OkStatus) {
        if self.may_end_well() {
            self.last_statement_cond_count = self.current_statement_cond_count;
            self.status = DiagnosticsStatus::Ok(status);
        }
    }

    pub fn set_eof_status(&mut self) {
        if self.may_end_well() {
            self.last_statement_cond_count = self.current_statement_cond_count;
            self.status = DiagnosticsStatus::Eof;
        }
    }

    /// `disable_status`: the command has no answer, or sends it itself.
    pub fn disable_status(&mut self) {
        self.status = DiagnosticsStatus::Disabled;
    }

    pub fn is_error(&self) -> bool {
        matches!(self.status, DiagnosticsStatus::Error(_))
    }

    /// The error the statement ends with.
    pub fn error(&self) -> Option<&SqlCondition> {
        match &self.status {
            DiagnosticsStatus::Error(c) => Some(c),
            _ => None,
        }
    }

    /// `reset_diagnostics_area`: forgets how the statement ended; the conditions stay.
    pub fn reset_status(&mut self) {
        self.status = DiagnosticsStatus::Empty;
        self.last_statement_cond_count = 0;
        self.is_sent = false;
    }

    /// `reset_condition_info`
    pub fn reset_conditions(&mut self) {
        self.conditions.clear();
        self.preexisting = 0;
        self.saved_counts = std::mem::take(&mut self.counts);
        self.current_statement_cond_count = 0;
        self.current_row_for_condition = 1;
    }

    /// `set_error_status`: unless there is an error already.
    pub fn set_error_status(&mut self, error: SqlCondition) {
        if self.may_end_well() {
            self.status = DiagnosticsStatus::Error(Box::new(error));
        }
    }

    /// `mark_preexisting_sql_conditions`
    pub fn mark_preexisting_conditions(&mut self) {
        self.preexisting = self.conditions.len();
    }

    /// `copy_sql_conditions_from_da`, or with `new_only` `copy_new_sql_conditions`. No handler sees them.
    pub fn copy_conditions_from(&mut self, from: &DiagnosticsArea, new_only: bool, max: u64) {
        let first = if new_only { from.preexisting } else { 0 };
        for condition in &from.conditions[first.min(from.conditions.len())..] {
            self.push(condition.clone(), max);
        }
    }

    /// `push_warning`: past the handlers.
    pub fn push_condition(&mut self, condition: SqlCondition, max: u64) {
        self.push(condition, max);
    }

    pub fn warn_count(&self) -> u64 {
        self.counts.iter().sum()
    }

    pub fn error_count(&self) -> u64 {
        self.counts[Severity::Error as usize]
    }

    pub(crate) fn push(&mut self, condition: SqlCondition, max: u64) {
        self.counts[condition.severity as usize] += 1;
        self.current_statement_cond_count += 1;
        if (self.conditions.len() as u64) < max {
            self.conditions.push(condition);
        }
    }
}
