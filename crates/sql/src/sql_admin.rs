// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_admin.cc.

//! ANALYZE, CHECK, OPTIMIZE and REPAIR TABLE: each table gives one or more rows, and what is wrong with one is a row, no error.
//!
//! Left out: histograms, partitions, USE_FRM, CACHE INDEX and LOAD INDEX.

use crate::lock::lock_table_names;
use crate::locked_tables::{LockedTables, close_locked_tables, open_and_lock_tables_with};
use crate::sql_base::{find_temporary_table, tdc_remove_table};
use crate::sql_parse::{Command, command_of};
use crate::sql_show::{append_identifier, empty_string};
use crate::table::{TableName, table_name};
use crate::transaction::*;
use crate::{sql_cmd_ddl, sql_select};
use ::auth::check_table_access;
use dd::DictionaryClient;
use errors::*;
use handler::{HA_OPEN_FOR_REPAIR, HaAdmin, HaContext, Handler, TmpTableType};
use parser::{Histogram, Statement, TT_USEFRM, TableIdent};
use protocol::{Net, Protocol, SEND_EOF, SEND_NUM_ROWS, SendField};
use session::auth_acls::{INSERT_ACL, SELECT_ACL, TABLE_ACLS};
use session::{Reported, Severity, Sqlcom, Thd};
use strings::my_charset_utf8mb3_general_ci as system_charset_info;

/// `SQL_ADMIN_MSG_TEXT_SIZE`
const MSG_TEXT_SIZE: u32 = 128 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Analyze,
    Check,
    Optimize,
    Repair,
}
use Operation::*;

impl Operation {
    fn name(self) -> &'static str {
        match self {
            Analyze => "analyze",
            Check => "check",
            Optimize => "optimize",
            Repair => "repair",
        }
    }

    fn run(self, file: &mut dyn Handler, cx: &mut HaContext, flags: u32) -> HaAdmin {
        match self {
            Analyze => file.analyze(cx, flags),
            Check => file.check(cx, flags),
            Optimize => file.optimize(cx, flags),
            Repair => file.repair(cx, flags),
        }
    }
}

/// `lex->sql_command` of a statement that [`execute`] runs
pub fn sql_command(statement: &Statement) -> Option<Sqlcom> {
    Some(match statement {
        Statement::AnalyzeTable { .. } => Sqlcom::Analyze,
        Statement::CheckTable { .. } => Sqlcom::Check,
        Statement::OptimizeTable { .. } => Sqlcom::Optimize,
        Statement::RepairTable { .. } => Sqlcom::Repair,
        _ => return None,
    })
}

pub fn execute(command: Command, statement: Statement) -> Result<(), Reported> {
    let (operation, tables, flags) = match statement {
        Statement::AnalyzeTable { tables, histogram, .. } => {
            if !matches!(*histogram, Histogram::None) {
                return Err(command.thd.my_error(ER_NOT_SUPPORTED_YET, &["histograms".into()]));
            }
            (Analyze, tables, 0)
        }
        Statement::CheckTable { tables, options } => (Check, tables, options.flags),
        Statement::OptimizeTable { tables, .. } => (Optimize, tables, 0),
        Statement::RepairTable { tables, options, .. } => {
            if options.sql_flags & TT_USEFRM != 0 {
                return Err(command
                    .thd
                    .my_error(ER_NOT_SUPPORTED_YET, &["REPAIR TABLE ... USE_FRM".into()]));
            }
            (Repair, tables, options.flags)
        }
        _ => unreachable!("`sql_command` knows only the ones above"),
    };
    mysql_admin_table(command, &tables, operation, flags)
}

fn mysql_admin_table(
    command: Command,
    tables: &[TableIdent],
    operation: Operation,
    flags: u32,
) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    let names = tables
        .iter()
        .map(|t| table_name(thd, t))
        .collect::<Result<Vec<_>, _>>()?;
    for name in &names {
        let (db, table) = (name.db.as_bytes(), name.table_name.as_bytes());
        let want = if operation == Check {
            TABLE_ACLS
        } else {
            SELECT_ACL | INSERT_ACL
        };
        check_table_access(thd, want, db, table, operation == Check)?;
    }
    let text = |name, chars| {
        let (field, cs) = empty_string(name, chars);
        (SendField { flags: 0, ..field }, cs)
    };
    let columns = [
        text(b"Table", 128),
        text(b"Op", 10),
        text(b"Msg_type", 10),
        text(b"Msg_text", MSG_TEXT_SIZE),
    ];
    protocol.send_result_metadata(thd, columns.into_iter(), SEND_NUM_ROWS | SEND_EOF)?;
    for name in names {
        let mut admin = Admin {
            thd: &mut *thd,
            protocol: &mut *protocol,
            table: name.text(),
            operation,
            messages: Vec::new(),
        };
        admin.one_table(&name, flags)?;
    }
    thd.my_eof();
    Ok(())
}

/// The work on one table
struct Admin<'a> {
    thd: &'a mut Thd,
    protocol: &'a mut Protocol,
    /// As the first column shows it
    table: String,
    operation: Operation,
    /// What the engine has to say: a kind and a text.
    messages: Vec<(&'static str, String)>,
}

/// `table_not_corrupt_error`
fn table_not_corrupt_error(code: u32) -> bool {
    matches!(
        code,
        ER_NO_SUCH_TABLE
            | ER_FILE_NOT_FOUND
            | ER_LOCK_WAIT_TIMEOUT
            | ER_LOCK_DEADLOCK
            | ER_CANT_LOCK_LOG_TABLE
            | ER_OPEN_AS_READONLY
            | ER_WRONG_OBJECT
    )
}

impl Admin<'_> {
    fn row(&mut self, msg_type: &str, text: &[u8]) -> Result<(), Reported> {
        self.protocol.start_row();
        for value in [
            self.table.as_bytes(),
            self.operation.name().as_bytes(),
            msg_type.as_bytes(),
            text,
        ] {
            self.protocol.store_string(value, system_charset_info);
        }
        self.protocol.end_row(self.thd)
    }

    /// `send_analyze_table_errors`
    fn send_errors(&mut self) -> Result<(), Reported> {
        let conditions = self.thd.da().conditions.to_vec();
        for condition in conditions {
            let level = match condition.severity {
                Severity::Note => "Note",
                Severity::Warning => "Warning",
                Severity::Error => "Error",
            };
            self.row(level, &condition.message_text)?;
        }
        self.thd.da().reset_status();
        self.thd.da().reset_conditions();
        Ok(())
    }

    fn one_table(&mut self, name: &TableName, flags: u32) -> Result<(), Reported> {
        let result = self.run(name, flags);
        // What the engine did stays.
        let good = !self.thd.da().is_error();
        self.end_transaction(good);
        for (kind, text) in std::mem::take(&mut self.messages) {
            self.row(kind, text.as_bytes())?;
        }
        // The error of a table is no error of the statement.
        self.thd.da().reset_status();
        self.send_errors()?;
        self.result(name, result)
    }

    fn end_transaction(&mut self, good: bool) {
        let _ = match good {
            true => trans_commit_stmt(self.thd).and_then(|()| trans_commit_implicit(self.thd)),
            false => {
                trans_rollback_stmt(self.thd);
                trans_rollback_implicit(self.thd)
            }
        };
        crate::mdl::MdlContext::release_transactional_locks(self.thd);
    }

    fn is_view(&mut self, name: &TableName) -> bool {
        let found = DictionaryClient::acquire_view(self.thd, &name.db, &name.table_name);
        found.is_ok_and(|view| view.is_some())
    }

    fn open(&mut self, name: &TableName) -> Result<LockedTables, HaAdmin> {
        let write = matches!(self.operation, Optimize | Repair);
        let is_temporary = find_temporary_table(self.thd, &name.db, &name.table_name).is_some();
        let names = std::slice::from_ref(name);
        // The engine may put other files in place: nobody else has the table open then.
        let alone = match write && !is_temporary {
            true => lock_table_names(self.thd, names, false, true),
            false => Ok(()),
        };
        let opened = alone.and_then(|()| open_and_lock_tables_with(self.thd, names, write, HA_OPEN_FOR_REPAIR));
        opened.map_err(|_| match self.thd.da().error() {
            Some(e) if !table_not_corrupt_error(e.mysql_errno) => HaAdmin::Corrupt,
            _ => HaAdmin::Failed,
        })
    }

    fn run(&mut self, name: &TableName, flags: u32) -> HaAdmin {
        if self.operation == Check && self.is_view(name) {
            return self.check_view(name);
        }
        let mut open = match self.open(name) {
            Ok(open) => open,
            Err(result) => return result,
        };
        let table = &mut open[0];
        let is_temporary = table.share.tmp_table != TmpTableType::NoTmpTable;
        let (file, mut cx, _) = table.parts(self.thd);
        let result = self.operation.run(&mut *file, &mut cx, flags);
        self.messages = std::mem::take(&mut table.state.admin_messages);
        close_locked_tables(self.thd, open);
        if (self.operation != Check || result == HaAdmin::Corrupt) && !is_temporary {
            // The next one that opens it learns what has changed.
            tdc_remove_table(&name.db, &name.table_name);
        }
        result
    }

    /// A view is fine when its query can be resolved.
    fn check_view(&mut self, name: &TableName) -> HaAdmin {
        let mut text = b"SELECT * FROM ".to_vec();
        append_identifier(self.thd, &mut text, name.db.as_bytes());
        text.push(b'.');
        append_identifier(self.thd, &mut text, name.table_name.as_bytes());
        let parsed = query::parser_options(self.thd).and_then(|o| query::parse_sql(self.thd, &text, &o));
        let Ok((parsed, _)) = parsed else {
            return HaAdmin::Corrupt;
        };
        let Ok((sqlcom, make_cmd)) = command_of(parsed.statement) else {
            unreachable!("it is a SELECT")
        };
        let mut nobody = Protocol::new(Net::new(None, self.thd.shared.clone()));
        let command = Command {
            thd: &mut *self.thd,
            protocol: &mut nobody,
            text: text.into(),
            param_list: parsed.param_list,
            params: Vec::new(),
            only_prepare: Some(None),
        };
        match sql_select::execute(command, sqlcom, make_cmd) {
            Ok(()) => HaAdmin::Ok,
            Err(_) => HaAdmin::Corrupt,
        }
    }

    /// The last row of a table: `send_result_message`
    fn result(&mut self, name: &TableName, result: HaAdmin) -> Result<(), Reported> {
        let language = self.thd.message_language;
        let message = |code: u32, arg: &str| {
            text_in(code, language)
                .replacen("%-.64s", arg, 1)
                .replacen("%s", arg, 1)
        };
        match result {
            HaAdmin::NotImplemented => {
                let text = message(ER_CHECK_NOT_IMPLEMENTED, self.operation.name());
                self.row("note", text.as_bytes())
            }
            HaAdmin::Ok => self.row("status", b"OK"),
            HaAdmin::Failed => self.row("status", b"Operation failed"),
            HaAdmin::Reject => self.row("status", b"Operation need committed state"),
            HaAdmin::AlreadyDone => self.row("status", b"Table is already up to date"),
            HaAdmin::StatsUpdErr => self.row("status", b"Unable to write table statistics to DD tables"),
            HaAdmin::Corrupt => self.row("error", b"Corrupt"),
            HaAdmin::Invalid => self.row("error", b"Invalid argument"),
            HaAdmin::TryAlter => self.recreate(name),
            HaAdmin::NeedsUpgrade | HaAdmin::NeedsAlter => {
                let text = message(ER_TABLE_NEEDS_REBUILD, &name.table_name);
                self.row("error", text.as_bytes())
            }
            other => {
                let text = format!("Unknown - internal error {} during operation", other as i8);
                self.row("error", text.as_bytes())
            }
        }
    }

    /// `HA_ADMIN_TRY_ALTER`: the table is made again, then analyzed.
    fn recreate(&mut self, name: &TableName) -> Result<(), Reported> {
        let what = b"Table does not support optimize, doing recreate + analyze instead";
        self.row("note", what)?;
        let mut done = self.mysql_recreate_table(name).is_ok();
        if done {
            let operation = std::mem::replace(&mut self.operation, Analyze);
            let result = self.run(name, 0);
            self.operation = operation;
            done = matches!(result, HaAdmin::Ok | HaAdmin::AlreadyDone);
            self.end_transaction(done);
        }
        if let Some(text) = self.thd.da().error().map(|e| e.message_text.clone()) {
            self.row("error", &text)?;
        }
        self.thd.da().reset_status();
        self.thd.da().reset_conditions();
        self.row("status", if done { b"OK" } else { b"Operation failed" })
    }

    /// `mysql_recreate_table`: `ALTER TABLE ... FORCE`
    fn mysql_recreate_table(&mut self, name: &TableName) -> Result<(), Reported> {
        let thd = &mut *self.thd;
        let mut text = b"ALTER TABLE ".to_vec();
        append_identifier(thd, &mut text, name.db.as_bytes());
        text.push(b'.');
        append_identifier(thd, &mut text, name.table_name.as_bytes());
        text.extend(b" FORCE");
        let options = query::parser_options(thd)?;
        let (parsed, _) = query::parse_sql(thd, &text, &options)?;
        let altered = sql_cmd_ddl::execute(thd, &text, parsed.statement);
        self.end_transaction(altered.is_ok());
        altered?;
        // The answer is this statement's.
        self.thd.da().reset_status();
        Ok(())
    }
}
