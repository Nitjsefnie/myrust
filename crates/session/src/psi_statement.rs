// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_class.cc and sql/sql_parse.cc (THD::m_statement_psi), sql/mysqld.cc (com_statement_info,
// sql_statement_info).

//! What the performance schema measures of a statement.

use crate::{DiagnosticsStatus, EnumServerCommand, Sqlcom, Thd};
use psi::{InstrClass, Outcome, Program, StatementCounters, StatementLocker, classes};
use std::sync::{Arc, OnceLock};

/// A statement that runs: its locker, and the counters of the session when it began
#[derive(Debug, Default)]
pub struct StatementPsi {
    locker: Option<Box<StatementLocker>>,
    start: StatementCounters,
}

/// `com_statement_info`
pub fn com_class(command: EnumServerCommand) -> Option<&'static InstrClass> {
    static CLASSES: OnceLock<Vec<Option<&'static InstrClass>>> = OnceLock::new();
    let all = CLASSES.get_or_init(|| {
        let names = (0..=u8::MAX).map(|i| EnumServerCommand::from_byte(i).name(false));
        let class = |name: &str| match name {
            // What it is comes out when it is taken apart.
            "Query" => classes().find("statement/abstract/Query"),
            name => classes().find(&format!("statement/com/{name}")),
        };
        names.map(class).collect()
    });
    all[command as usize]
}

/// `sql_statement_info`
pub fn sql_class(command: Option<Sqlcom>) -> Option<&'static InstrClass> {
    static CLASSES: OnceLock<Vec<Option<&'static InstrClass>>> = OnceLock::new();
    static ERROR: psi::Key = psi::Key::new("statement/sql/error");
    let all = CLASSES.get_or_init(|| {
        let names = crate::status_vars::COM_NAMES.iter();
        names
            .map(|name| classes().find(&format!("statement/sql/{name}")))
            .collect()
    });
    match command {
        None => ERROR.class(),
        Some(command) => command.com_index().and_then(|i| all[i]).or_else(|| ERROR.class()),
    }
}

impl Thd {
    /// `MYSQL_START_TRANSACTION`, unless one runs
    #[track_caller]
    pub fn start_transaction_psi(&mut self) {
        if self.transaction_psi.is_none() && self.in_sub_stmt == 0 {
            const LEVELS: [&str; 4] = ["READ UNCOMMITTED", "READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"];
            let level = LEVELS[(self.tx_isolation as usize).min(3)];
            let autocommit = !self.in_multi_stmt_transaction_mode();
            self.transaction_psi = psi::start_transaction(level, self.tx_read_only, autocommit);
        }
    }

    /// `MYSQL_COMMIT_TRANSACTION`, `MYSQL_ROLLBACK_TRANSACTION`
    pub fn end_transaction_psi(&mut self, commit: bool) {
        if let Some(locker) = self.transaction_psi.take() {
            locker.end(commit);
        }
    }

    fn statement_counters(&self) -> StatementCounters {
        let s = &self.shared.status;
        StatementCounters {
            lock_time: 0,
            rows_affected: 0,
            rows_sent: self.sent_row_count,
            rows_examined: self.examined_row_count,
            created_tmp_disk_tables: s.created_tmp_disk_tables.get(),
            created_tmp_tables: s.created_tmp_tables.get(),
            select_full_join: s.select_full_join_count.get(),
            select_full_range_join: s.select_full_range_join_count.get(),
            select_range: s.select_range_count.get(),
            select_range_check: s.select_range_check_count.get(),
            select_scan: s.select_scan_count.get(),
            sort_merge_passes: s.filesort_merge_passes.get(),
            sort_range: s.filesort_range_count.get(),
            sort_rows: s.filesort_rows.get(),
            sort_scan: s.filesort_scan_count.get(),
            no_index_used: 0,
            no_good_index_used: 0,
        }
    }

    /// `MYSQL_START_STATEMENT`
    #[track_caller]
    pub fn start_statement_psi(&mut self, class: Option<&'static InstrClass>, program: Option<Arc<Program>>) {
        let db = self.db().cloned();
        let locker = psi::start_statement(class, db, program);
        let start = match locker.is_some() {
            true => self.statement_counters(),
            false => StatementCounters::default(),
        };
        self.statement_psi = StatementPsi { locker, start };
    }

    /// `MYSQL_REFINE_STATEMENT`
    pub fn refine_statement_psi(&mut self, class: Option<&'static InstrClass>) {
        if let Some(locker) = &mut self.statement_psi.locker {
            locker.refine(class);
        }
    }

    /// `MYSQL_SET_STATEMENT_TEXT`
    pub(crate) fn set_statement_psi_text(&mut self, text: &Arc<[u8]>) {
        let (cs, query_id) = (self.variables.character_set_client.0.into(), self.query_id);
        if let Some(locker) = &mut self.statement_psi.locker {
            locker.set_text(text, cs, query_id);
        }
    }

    pub fn statement_psi_locker(&mut self) -> Option<&mut StatementLocker> {
        self.statement_psi.locker.as_deref_mut()
    }

    /// `MYSQL_END_STATEMENT`
    pub fn end_statement_psi(&mut self) {
        let Some(locker) = self.statement_psi.locker.take() else {
            return;
        };
        let (start, mut counters) = (self.statement_psi.start, self.statement_counters());
        macro_rules! since {
            ($($field:ident),*) => { $(counters.$field -= start.$field.min(counters.$field);)* };
        }
        since!(
            rows_sent,
            rows_examined,
            created_tmp_disk_tables,
            created_tmp_tables,
            select_full_join,
            select_full_range_join,
            select_range,
            select_range_check,
            select_scan,
            sort_merge_passes,
            sort_range,
            sort_rows,
            sort_scan
        );
        counters.no_index_used = u64::from(self.server_status & crate::thd::SERVER_QUERY_NO_INDEX_USED != 0);
        counters.no_good_index_used = u64::from(self.server_status & crate::thd::SERVER_QUERY_NO_GOOD_INDEX_USED != 0);
        let mut outcome = Outcome::default();
        let da = self.da();
        outcome.warnings = da.current_statement_cond_count.into();
        match &da.status {
            DiagnosticsStatus::Empty | DiagnosticsStatus::Disabled => outcome.warnings = 0,
            DiagnosticsStatus::Eof => {}
            DiagnosticsStatus::Ok(ok) => {
                outcome.message_text = Some(ok.message.clone()).filter(|m| !m.is_empty());
                outcome.sqlstate = Some(*b"00000");
                counters.rows_affected = ok.affected_rows;
            }
            DiagnosticsStatus::Error(e) => {
                (outcome.errors, outcome.warnings) = (1, 0);
                outcome.message_text = Some(e.message_text.clone());
                outcome.sql_errno = e.mysql_errno;
                outcome.sqlstate = Some(e.sqlstate);
            }
        }
        (*locker).end(outcome, counters);
    }

    /// Runs something that has statements of its own.
    pub fn with_own_statement_psi<R>(&mut self, run: impl FnOnce(&mut Thd) -> R) -> R {
        let outer = std::mem::take(&mut self.statement_psi);
        let result = run(self);
        self.statement_psi = outer;
        result
    }
}
