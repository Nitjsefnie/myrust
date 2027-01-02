// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_select.cc (Sql_cmd_dml, Sql_cmd_select).

//! What all statements on rows go through, and SELECT and DO.

use crate::error_handler::IgnoreErrorHandler;
use crate::query_text::subst_spvars;
use crate::sql_cursor::{CursorWish, QueryResultMaterialize};
use crate::sql_parse::Command;
use crate::thread_tables::{close_thread_tables, lock_tables, open_tables};
use crate::transaction::statement_ends;
use crate::{sql_prepare, sql_timer};
use item::{Items, OpenTables, TableId};
use parser::PtSelectStmt;
use protocol::Protocol;
use query::{Executor, Lex, ModificationPlan, QueryResult, QueryResultDo, QueryResultSend, Resolver};
use session::{Reported, Sqlcom};

/// `Sql_cmd_dml`: a statement on rows, taken apart. Its items, tables and query blocks are in the `Resolver`.
pub trait SqlCmdDml {
    /// `is_data_change_stmt`
    fn is_data_change_stmt(&self) -> bool {
        true
    }
    /// `prepare_inner`: resolves it, with its tables open.
    fn prepare_inner(&mut self, r: &mut Resolver) -> Result<(), Reported>;
    /// `execute_inner`: runs it, with its tables locked.
    fn execute_inner(&mut self, r: &mut Resolver, protocol: &mut Protocol) -> Result<(), Reported>;
    /// What EXPLAIN does instead: the plan, if the statement is no query (`explain_single_table_modification`).
    fn plan(&mut self, r: &mut Resolver) -> Result<Option<ModificationPlan>, Reported> {
        let unit = r.lex.unit.expect("the statement has a query");
        r.optimize_expression(unit)?;
        Ok(None)
    }
    /// The tables that UPDATE or DELETE changes, and whether it does so while it reads (`UPDATE_ROWS`, `DELETE_ROWS`).
    fn changed_tables(&self, _: &Resolver) -> Option<Vec<(TableId, bool)>> {
        None
    }
}

/// Takes a tree apart.
pub type MakeCmd = Box<dyn FnOnce(&mut Resolver) -> Result<Box<dyn SqlCmdDml>, Reported>>;

/// `make_cmd` of a parse tree and `Sql_cmd_dml::execute`.
pub fn execute(command: Command, sql_command: Sqlcom, make_cmd: MakeCmd) -> Result<(), Reported> {
    let (mut items, mut tables) = (Items::default(), OpenTables::default());
    let mut lex = Lex {
        text: command.text,
        param_positions: command.param_list,
        sql_command,
        param_values: command.params,
        ..Default::default()
    };
    let mut resolver = Resolver {
        thd: command.thd,
        items: &mut items,
        tables: &mut tables,
        lex: &mut lex,
    };
    resolver.new_top_level_query()?;
    let mut cmd = make_cmd(&mut resolver)?;
    subst_spvars(resolver.thd, resolver.lex)?;
    resolver.lex.update_hint_vars(resolver.thd);
    let changes = cmd.is_data_change_stmt();
    let is_ignore = changes && resolver.lex.ignore;
    let thd = &mut *resolver.thd;
    thd.is_ignore = is_ignore;
    thd.is_insert = changes && matches!(resolver.lex.sql_command, Sqlcom::Insert | Sqlcom::InsertSelect);
    if is_ignore {
        thd.push_internal_handler(Box::new(IgnoreErrorHandler));
    }
    thd.strict_error_handler = changes && !is_ignore && thd.is_strict_mode();
    let max_execution_time = resolver.lex.max_execution_time;
    let is_timed =
        command.only_prepare.is_none() && sql_timer::set_statement_timer(resolver.thd, sql_command, max_execution_time);
    let result = execute_prepared(&mut *cmd, &mut resolver, command.protocol, command.only_prepare);
    if is_timed {
        sql_timer::reset_statement_timer(resolver.thd);
    }
    let thd = &mut *resolver.thd;
    thd.strict_error_handler = false;
    if is_ignore {
        thd.pop_internal_handler();
    }
    (thd.is_ignore, thd.is_insert) = (false, false);
    thd.check_for_truncated_fields = session::CheckFields::Ignore;
    if result.is_ok() {
        thd.previous_found_rows = thd.current_found_rows;
    }
    let result = crate::statement_log::write_change(thd, sql_command, result);
    resolver.lex.restore_hint_vars(thd);
    let result = statement_ends(thd, result);
    close_thread_tables(thd, resolver.tables);
    result
}

fn execute_prepared(
    cmd: &mut dyn SqlCmdDml,
    r: &mut Resolver,
    protocol: &mut Protocol,
    only_prepare: Option<Option<u32>>,
) -> Result<(), Reported> {
    open_tables(r)?;
    // `mysql_execute_command`: for the commands that do not set it themselves.
    let block = r.lex.current();
    let context = r.lex[block].context.expect("every block has one");
    let first = r.lex[block].table_list.first().copied();
    r.lex.resolve_in_table_list_only(context, first);
    if only_prepare.is_some() && r.lex.keep_diagnostics {
        return Err(r.thd.my_error(errors::ER_UNSUPPORTED_PS, &[]));
    }
    r.check_secondary_engine()?;
    cmd.prepare_inner(r)?;
    if r.lex.only_in_secondary_engine.is_some() {
        return Err(r.no_secondary_engine());
    }
    sql_prepare::keep_types(r);
    match only_prepare {
        Some(Some(id)) => {
            let is_query = r.lex.sql_command == Sqlcom::Select || r.lex.sql_command.is_status_command();
            let has_rows = is_query && r.lex.result.is_none() && !r.lex.is_explain;
            return sql_prepare::send_statement(r, protocol, id, has_rows);
        }
        Some(None) => return Ok(()),
        None => {}
    }
    lock_tables(r)?;
    cmd.execute_inner(r, protocol)
}

/// `Sql_cmd_select`
#[derive(Default)]
struct SqlCmdSelect {
    cursor: Option<CursorOf>,
    /// Where the cursor keeps the rows
    cursor_table: Option<TableId>,
}

/// Who has asked for a cursor
#[derive(Clone, Copy, PartialEq)]
enum CursorOf {
    Client,
    Program,
}

/// `mysql_open_cursor` of a stored program
pub fn open_cursor(command: Command, select: PtSelectStmt) -> Result<(), Reported> {
    let make_cmd: MakeCmd = Box::new(|r| {
        r.contextualize_select(select)?;
        Ok(Box::new(SqlCmdSelect {
            cursor: Some(CursorOf::Program),
            ..SqlCmdSelect::default()
        }))
    });
    execute(command, Sqlcom::Select, make_cmd)
}

/// `PT_select_stmt::make_cmd`
pub fn make_cmd(r: &mut Resolver, select: PtSelectStmt) -> Result<Box<dyn SqlCmdDml>, Reported> {
    // What runs inside of the statement gets none.
    let for_client_cursor = std::mem::take(&mut r.thd.slot::<CursorWish>().wanted);
    r.contextualize_select(select)?;
    if for_client_cursor && r.lex.result.is_some() {
        return Err(r.thd.my_error(errors::ER_SP_BAD_CURSOR_SELECT, &[]));
    }
    Ok(Box::new(SqlCmdSelect {
        cursor: for_client_cursor.then_some(CursorOf::Client),
        ..SqlCmdSelect::default()
    }))
}

impl SqlCmdDml for SqlCmdSelect {
    fn is_data_change_stmt(&self) -> bool {
        false
    }

    fn prepare_inner(&mut self, r: &mut Resolver) -> Result<(), Reported> {
        let unit = r.lex.unit.expect("a query was made");
        let parameters = r.lex.global_parameters(unit);
        if !r.lex[parameters].has_limit() {
            r.lex[parameters].m_use_select_limit = true;
        }
        r.prepare_expression(unit, 0, 0)?;
        if self.cursor.is_some() {
            self.cursor_table = Some(r.new_table_of_rows(unit)?);
        }
        Ok(())
    }

    fn execute_inner(&mut self, r: &mut Resolver, protocol: &mut Protocol) -> Result<(), Reported> {
        let unit = r.lex.unit.expect("a query was made");
        r.optimize_expression(unit)?;
        if let Some(table) = self.cursor_table {
            let client = (self.cursor == Some(CursorOf::Client)).then_some(protocol);
            let mut result = QueryResultMaterialize::new(r, client, table);
            Executor::new(r.lex).execute(r.thd, r.items, r.tables, &mut result)?;
            r.thd.slot::<CursorWish>().made = r.tables.tables[table.0 as usize].take();
            return Ok(());
        }
        if let Some(into) = r.lex.result.take() {
            let fields = r.visible_fields(r.lex.global_parameters(unit));
            let mut result = crate::select_into::new_result(r, *into, &fields)?;
            return Executor::new(r.lex).execute(r.thd, r.items, r.tables, &mut *result);
        }
        let mut send;
        let mut nowhere = QueryResultDo;
        let result: &mut dyn QueryResult = if r.lex.sql_command == Sqlcom::Do {
            &mut nowhere
        } else {
            send = QueryResultSend::new(protocol);
            &mut send
        };
        Executor::new(r.lex).execute(r.thd, r.items, r.tables, result)
    }
}
