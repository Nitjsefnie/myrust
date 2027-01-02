// Copyright (c) 2010, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_admin.cc.

//! ANALYZE, CHECK, OPTIMIZE and REPAIR TABLE: each table gives one or more rows, and what is wrong with one is a row, no error.
//!
//! Left out: histograms, partitions.

use crate::auth::precheck::check_table;
use crate::handler::{open_as, table_storage_engine};
use crate::lock::lock_table_names;
use crate::lock_tables;
use crate::locked_tables::{LockedTables, close_locked_tables, open_and_lock_tables_with};
use crate::sql_base::{find_temporary_table, tdc_remove_table};
use crate::sql_parse::{Command, command_of};
use crate::sql_show::{append_identifier, empty_string};
use crate::table::{TableName, table_name};
use crate::transaction::*;
use crate::{sql_select, sql_table};
use ::auth::check_table_access;
use dd::DictionaryClient;
use dd::sdi::MYSQL_VERSION_ID;
use error_log::{ERROR_LEVEL, log_err};
use errors::*;
use handler::{HA_CAN_REPAIR, HA_OPEN_FOR_REPAIR, HaAdmin, HaContext, HaCreateInfo, Handler, Table, TmpTableType};
use parser::{
    AdmPartition, Histogram, IndexHint, KeycacheTable, MiFlags, PtAlterTableStandaloneAction as Action, Statement,
    TT_FOR_UPGRADE, TT_USEFRM, TableIdent,
};
use protocol::{Net, Protocol, SEND_EOF, SEND_NUM_ROWS, SendField};
use session::auth_acls::{INDEX_ACL, INSERT_ACL, SELECT_ACL};
use session::{GLOBAL, Reported, Severity, Sqlcom, Thd};
use std::sync::Arc;
use strings::my_charset_utf8mb3_general_ci as system_charset_info;

/// `SQL_ADMIN_MSG_TEXT_SIZE`
const MSG_TEXT_SIZE: u32 = 128 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Analyze,
    Check,
    Optimize,
    Repair,
    AssignToKeycache,
    PreloadKeys,
}
use Operation::*;

impl Operation {
    fn name(self) -> &'static str {
        match self {
            Analyze => "analyze",
            Check => "check",
            Optimize => "optimize",
            Repair => "repair",
            AssignToKeycache => "assign_to_keycache",
            PreloadKeys => "preload_keys",
        }
    }

    fn run(self, file: &mut dyn Handler, cx: &mut HaContext, how: &How) -> HaAdmin {
        let flags = how.options.flags;
        match self {
            Analyze => file.analyze(cx, flags),
            // `ha_check`: a table of this version needs no more.
            Check if how.options.sql_flags & TT_FOR_UPGRADE != 0 => HaAdmin::Ok,
            Check => file.check(cx, flags),
            Optimize => file.optimize(cx, flags),
            Repair => file.repair(cx, flags),
            AssignToKeycache => file.assign_to_keycache(cx, how.keys.as_deref(), &how.key_cache),
            PreloadKeys => file.preload_keys(cx, how.keys.as_deref(), how.ignore_leaves),
        }
    }

    /// The lock is `TL_WRITE`.
    fn writes(self) -> bool {
        matches!(self, Optimize | Repair)
    }
}

/// What the statement says of a table beside its name.
#[derive(Clone, Default)]
struct How {
    options: MiFlags,
    /// `(INDEX|KEY) (...)`: the names of keys.
    keys: Option<Vec<Vec<u8>>>,
    key_cache: String,
    ignore_leaves: bool,
    /// `ALTER_ADMIN_PARTITION`: only these, or (`None` in it) all of them one by one.
    partitions: Option<Option<Vec<String>>>,
}

/// `lex->sql_command` of a statement that [`execute`] runs
pub fn sql_command(statement: &Statement) -> Option<Sqlcom> {
    Some(match statement {
        Statement::AnalyzeTable { .. } => Sqlcom::Analyze,
        Statement::CheckTable { .. } => Sqlcom::Check,
        Statement::OptimizeTable { .. } => Sqlcom::Optimize,
        Statement::RepairTable { .. } => Sqlcom::Repair,
        Statement::CacheIndex { .. } => Sqlcom::AssignToKeycache,
        Statement::LoadIndex { .. } => Sqlcom::PreloadKeys,
        _ => return None,
    })
}

/// The tables that it names
pub fn tables_of(statement: &Statement) -> Vec<TableIdent> {
    match statement {
        Statement::AnalyzeTable { tables, .. }
        | Statement::CheckTable { tables, .. }
        | Statement::OptimizeTable { tables, .. }
        | Statement::RepairTable { tables, .. } => tables.clone(),
        Statement::CacheIndex { tables, .. } | Statement::LoadIndex { tables } => {
            tables.iter().map(|t| t.table.clone()).collect()
        }
        _ => Vec::new(),
    }
}

pub fn execute(command: Command, statement: Statement) -> Result<(), Reported> {
    let all = |tables: Vec<TableIdent>, options: MiFlags| {
        let how = How {
            options,
            ..How::default()
        };
        tables.into_iter().map(|t| (t, how.clone())).collect()
    };
    let (operation, tables) = match statement {
        Statement::AnalyzeTable { tables, histogram, .. } => {
            if !matches!(*histogram, Histogram::None) {
                let want = SELECT_ACL | INSERT_ACL;
                tables
                    .iter()
                    .try_for_each(|table| check_table(command.thd, want, table, false))?;
                return Err(command.thd.my_error(ER_NOT_SUPPORTED_YET, &["histograms".into()]));
            }
            (Analyze, all(tables, MiFlags::default()))
        }
        Statement::CheckTable { tables, options } => (Check, all(tables, options)),
        Statement::OptimizeTable { tables, .. } => (Optimize, all(tables, MiFlags::default())),
        Statement::RepairTable { tables, options, .. } => (Repair, all(tables, options)),
        Statement::CacheIndex { tables, key_cache_name } => {
            let key_cache = String::from_utf8_lossy(&key_cache_name).into_owned();
            (AssignToKeycache, of_keycache(tables, &key_cache))
        }
        Statement::LoadIndex { tables } => (PreloadKeys, of_keycache(tables, "")),
        _ => unreachable!("`sql_command` knows only the ones above"),
    };
    mysql_admin_table(command, &tables, operation)
}

fn of_keycache(tables: Vec<KeycacheTable>, key_cache: &str) -> Vec<(TableIdent, How)> {
    let one = |t: KeycacheTable| {
        let names = |hints: Vec<IndexHint>| hints.into_iter().filter_map(|h| h.key_name).map(|n| n.to_vec());
        let how = How {
            keys: t.opt_cache_key_list.map(|hints| names(hints).collect()),
            key_cache: key_cache.into(),
            ignore_leaves: t.ignore_leaves,
            partitions: match t.partition {
                AdmPartition::None => None,
                AdmPartition::All => Some(None),
                AdmPartition::Names(list) => Some(Some(partition_names(&list))),
            },
            ..How::default()
        };
        (t.table, how)
    };
    tables.into_iter().map(one).collect()
}

fn partition_names(list: &[parser::LexString]) -> Vec<String> {
    list.iter()
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect()
}

/// `ALTER TABLE ... ANALYZE | CHECK | OPTIMIZE | REPAIR PARTITION`; `false`: it is another action.
pub fn is_partition_admin(action: &Action) -> bool {
    matches!(
        action,
        Action::AnalyzePartition { .. }
            | Action::CheckPartition { .. }
            | Action::OptimizePartition { .. }
            | Action::RepairPartition { .. }
    )
}

pub fn execute_on_partitions(command: Command, table: TableIdent, action: Action) -> Result<(), Reported> {
    let (operation, names, options) = match action {
        Action::AnalyzePartition { names, .. } => (Analyze, names, MiFlags::default()),
        Action::CheckPartition { names, options } => (Check, names, options),
        Action::OptimizePartition { names, .. } => (Optimize, names, MiFlags::default()),
        Action::RepairPartition { names, options, .. } => (Repair, names, options),
        _ => unreachable!("`is_partition_admin` knows only the ones above"),
    };
    let how = How {
        options,
        partitions: Some(names.as_deref().map(partition_names)),
        ..How::default()
    };
    mysql_admin_table(command, &[(table, how)], operation)
}

fn mysql_admin_table(command: Command, tables: &[(TableIdent, How)], operation: Operation) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    let names = tables
        .iter()
        .map(|(t, _)| table_name(thd, t))
        .collect::<Result<Vec<_>, _>>()?;
    for name in &names {
        let (db, table) = (name.db.as_bytes(), name.table_name.as_bytes());
        let want = match operation {
            Check => SELECT_ACL,
            AssignToKeycache | PreloadKeys => INDEX_ACL,
            _ => SELECT_ACL | INSERT_ACL,
        };
        check_table_access(thd, want, db, table, !matches!(operation, Analyze | Optimize | Repair))?;
    }
    if operation == AssignToKeycache {
        let key_cache = &tables[0].1.key_cache;
        if !session::keycaches::is_key_cache(key_cache) {
            return Err(thd.my_error(ER_UNKNOWN_KEY_CACHE, &[(&key_cache[..]).into()]));
        }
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
    for (name, (_, how)) in names.iter().zip(tables) {
        let mut admin = Admin {
            thd: &mut *thd,
            protocol: &mut *protocol,
            table: name.text(),
            operation,
            messages: Vec::new(),
            is_told: false,
            can_repair: false,
        };
        admin.one_table(name, how)?;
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
    /// `send_check_errmsg`: there is no row for the result.
    is_told: bool,
    /// `HA_CAN_REPAIR`
    can_repair: bool,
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

    fn one_table(&mut self, name: &TableName, how: &How) -> Result<(), Reported> {
        let result = self.run(name, how);
        // What the engine did stays.
        let good = !self.thd.da().is_error();
        self.end_transaction(good);
        if self.is_told {
            // `send_check_errmsg` has the name alone.
            self.table.clone_from(&name.table_name);
        }
        for (kind, text) in std::mem::take(&mut self.messages) {
            self.row(kind, text.as_bytes())?;
        }
        // The error of a table is no error of the statement.
        self.thd.da().reset_status();
        if self.is_told {
            self.thd.da().reset_conditions();
            return Ok(());
        }
        self.send_errors()?;
        self.result(name, result, how)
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
        let write = self.operation.writes();
        let is_temporary = find_temporary_table(self.thd, &name.db, &name.table_name).is_some();
        let names = std::slice::from_ref(name);
        // The engine may put other files in place: nobody else has the table open then.
        let alone = match write && !is_temporary {
            true => lock_table_names(self.thd, names, false, true),
            false => Ok(()),
        };
        let flags = if matches!(self.operation, Check | Repair | Optimize) {
            HA_OPEN_FOR_REPAIR
        } else {
            0
        };
        let opened = alone.and_then(|()| open_and_lock_tables_with(self.thd, names, write, flags));
        opened.map_err(|_| match self.thd.da().error() {
            Some(e) if !table_not_corrupt_error(e.mysql_errno) => HaAdmin::Corrupt,
            _ => HaAdmin::Failed,
        })
    }

    fn run(&mut self, name: &TableName, how: &How) -> HaAdmin {
        if self.operation == Check && self.is_view(name) {
            return self.check_view(name);
        }
        if !self.thd.under_lock_tables || find_temporary_table(self.thd, &name.db, &name.table_name).is_some() {
            return self.run_alone(name, how);
        }
        if !self.operation.writes() {
            return match lock_tables::take(self.thd, name, name.table_name.as_bytes(), false) {
                Ok(Some(mut table)) => {
                    let result = self.run_opened(&mut table, how);
                    lock_tables::give_back(self.thd, table);
                    result
                }
                Ok(None) => self.run_alone(name, how),
                Err(_) => HaAdmin::Failed,
            };
        }
        // The table that is locked makes room, and is there again afterwards.
        let Ok(closed) = lock_tables::close_for_ddl(self.thd, vec![name.clone()]) else {
            return HaAdmin::Failed;
        };
        let result = self.run_alone(name, how);
        let good = !self.thd.da().is_error();
        self.end_transaction(good);
        lock_tables::reopen(self.thd, closed, &[]);
        result
    }

    fn run_alone(&mut self, name: &TableName, how: &How) -> HaAdmin {
        if how.options.sql_flags & TT_USEFRM != 0 && self.prepare_for_repair(name).is_err() {
            return HaAdmin::Failed;
        }
        let for_upgrade = self.operation == Check && how.options.sql_flags & TT_FOR_UPGRADE != 0;
        if for_upgrade && self.is_checked_for_upgrade(name) {
            return HaAdmin::AlreadyDone;
        }
        let mut open = match self.open(name) {
            Ok(open) => open,
            Err(result) => return result,
        };
        let table = &mut open[0];
        let is_temporary = table.share.tmp_table != TmpTableType::NoTmpTable;
        let result = self.run_opened(table, how);
        close_locked_tables(self.thd, open);
        if (self.operation.writes() || self.operation == Analyze || result == HaAdmin::Corrupt) && !is_temporary {
            // The next one that opens it learns what has changed.
            tdc_remove_table(&name.db, &name.table_name);
        }
        if for_upgrade && matches!(result, HaAdmin::Ok | HaAdmin::AlreadyDone) && !is_temporary {
            self.mark_as_checked_for_upgrade(name);
        }
        result
    }

    fn run_opened(&mut self, table: &mut Table, how: &How) -> HaAdmin {
        if let Some(names) = &how.partitions {
            let Some(part_info) = &mut table.part_info else {
                let _ = self.thd.my_error(ER_PARTITION_MGMT_ON_NONPARTITIONED, &[]);
                return HaAdmin::Failed;
            };
            if let Some(names) = names
                && part_info.set_read_partitions(names).is_err()
            {
                let args = [(&self.table).into()];
                let _ = self.thd.my_error(ER_DROP_PARTITION_NON_EXISTENT, &args);
                return HaAdmin::Failed;
            }
        }
        self.can_repair = table.file.table_flags(self.thd) & HA_CAN_REPAIR != 0;
        let (file, mut cx, _) = table.parts(self.thd);
        let result = self.operation.run(&mut *file, &mut cx, how);
        self.messages = std::mem::take(&mut table.state.admin_messages);
        // `update_table_stats` stores what `information_schema` shows of the table; here the engine is asked each time instead.
        if self.operation == Analyze && !GLOBAL.read_only.get() && DictionaryClient::check_can_store(self.thd).is_err()
        {
            let _ = self.thd.my_error(ER_UNABLE_TO_STORE_STATISTICS, &["table".into()]);
            return HaAdmin::StatsUpdErr;
        }
        result
    }

    /// `is_checked_for_upgrade`
    fn is_checked_for_upgrade(&mut self, name: &TableName) -> bool {
        let def = DictionaryClient::acquire_table(self.thd, &name.db, &name.table_name);
        def.is_ok_and(|def| def.is_some_and(|def| def.last_checked_for_upgrade_version_id == MYSQL_VERSION_ID))
    }

    fn mark_as_checked_for_upgrade(&mut self, name: &TableName) {
        if lock_table_names(self.thd, std::slice::from_ref(name), false, true).is_ok()
            && let Ok(Some(def)) = DictionaryClient::acquire_table(self.thd, &name.db, &name.table_name)
        {
            let mut new = dd::Table::clone(&def);
            new.last_checked_for_upgrade_version_id = MYSQL_VERSION_ID;
            DictionaryClient::update(self.thd, Arc::new(new));
        }
    }

    /// `prepare_for_repair`, for `USE_FRM`: the file of keys is made again, and the rows that are there get into the new table.
    fn prepare_for_repair(&mut self, name: &TableName) -> Result<(), Reported> {
        let say = |this: &mut Self, text: &str| {
            this.messages.push(("error", text.into()));
            this.is_told = true;
            this.thd.my_error(ER_UNKNOWN_ERROR, &[])
        };
        if find_temporary_table(self.thd, &name.db, &name.table_name).is_some() {
            return Err(say(self, "Cannot repair temporary table from .frm file"));
        }
        lock_table_names(self.thd, std::slice::from_ref(name), false, true)?;
        let Some(def) = DictionaryClient::acquire_table(self.thd, &name.db, &name.table_name)? else {
            return Ok(());
        };
        let hton = table_storage_engine(self.thd, &def)?;
        let [_, data, ..] = hton.file_extensions() else {
            return Ok(());
        };
        let path = crate::sql_table::build_table_filename(&name.db, &name.table_name, "", 0);
        let from = format!("{path}{data}");
        if !std::fs::exists(&from).unwrap_or(false) {
            return Ok(());
        }
        let tmp = format!("{from}-{:x}_{:x}", std::process::id(), self.thd.shared.thread_id);
        if std::fs::rename(&from, &tmp).is_err() {
            return Err(say(self, "Failed renaming data file"));
        }
        // `dd::recreate_table`
        let share =
            dd::dd_table_share::open_table_def(self.thd, &def, &open_as(&name.db, &def.name, &path), hton.clone())?;
        let mut new = dd::Table::clone(&def);
        let _ = hton.delete_table(self.thd, &path, &*def);
        let info = HaCreateInfo {
            db_type: Some(hton.clone()),
            ..HaCreateInfo::default()
        };
        if let Err(e) = hton.create_table(self.thd, &path, &Arc::new(share), &info, &mut new) {
            let _ = std::fs::rename(&tmp, &from);
            let _ = self.thd.my_error(ER_GET_ERRNO, &[e.0.into(), (&e.text()).into()]);
            return Err(say(self, "Failed generating table from .frm file"));
        }
        if std::fs::rename(&tmp, &from).is_err() {
            return Err(say(self, "Failed restoring .MYD file"));
        }
        Ok(())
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
    fn result(&mut self, name: &TableName, result: HaAdmin, how: &How) -> Result<(), Reported> {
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
            HaAdmin::TryAlter => self.recreate(name, how),
            HaAdmin::NeedsUpgrade | HaAdmin::NeedsAlter => {
                let text = message(
                    if self.can_repair {
                        ER_TABLE_NEEDS_UPGRADE
                    } else {
                        ER_TABLE_NEEDS_REBUILD
                    },
                    &name.table_name,
                );
                self.row("error", text.as_bytes())
            }
            other => {
                let text = format!("Unknown - internal error {} during operation", other as i8);
                self.row("error", text.as_bytes())
            }
        }
    }

    /// `HA_ADMIN_TRY_ALTER`: the table is made again, then analyzed.
    fn recreate(&mut self, name: &TableName, how: &How) -> Result<(), Reported> {
        let what: &[u8] = match how.partitions {
            Some(_) => b"Table does not support optimize on partitions. All partitions will be rebuilt and analyzed.",
            None => b"Table does not support optimize, doing recreate + analyze instead",
        };
        self.row("note", what)?;
        let mut done = self.mysql_recreate_table(name).is_ok();
        if done {
            let operation = std::mem::replace(&mut self.operation, Analyze);
            let result = self.run(name, &How::default());
            self.operation = operation;
            done = matches!(result, HaAdmin::Ok | HaAdmin::AlreadyDone);
            self.end_transaction(done);
        }
        // The warnings about the options of the table stay.
        if let Some(error) = self.thd.da().error() {
            let (code, text) = (error.mysql_errno, error.message_text.clone());
            if self.protocol.connection_alive() {
                self.row("error", &text)?;
            } else {
                log_err!(ERROR_LEVEL, ER_ERROR_INFO_FROM_DA, code, &text);
            }
            self.thd.da().reset_conditions();
        }
        self.thd.da().reset_status();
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
        // The table that LOCK TABLES holds makes room, as for any ALTER TABLE.
        let closed = lock_tables::close_for_ddl(thd, vec![name.clone()])?;
        // Who may OPTIMIZE needs no right to alter the table.
        let altered = match parsed.statement {
            Statement::AlterTable(alter) => sql_table::alter_table(thd, &text, *alter),
            _ => unreachable!("the text is one"),
        };
        self.end_transaction(altered.is_ok());
        lock_tables::reopen(self.thd, closed, &[]);
        altered?;
        // The answer is this statement's.
        self.thd.da().reset_status();
        Ok(())
    }
}
