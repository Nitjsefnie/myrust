// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_select.cc (Sql_cmd_dml, Sql_cmd_select).

//! SELECT and DO.

use crate::sql_parse::Command;
use crate::thread_tables::{close_thread_tables, open_and_lock_tables};
use item::{Items, OpenTables};
use parser::PtSelectStmt;
use query::{Executor, Lex, QueryResult, QueryResultDo, QueryResultSend, Resolver};
use session::{Reported, Sqlcom};

/// `Sql_cmd_dml::execute`
pub fn execute(mut command: Command, select: PtSelectStmt, sql_command: Sqlcom) -> Result<(), Reported> {
    let mut tables = OpenTables::default();
    let result = execute_inner(&mut command, &mut tables, select, sql_command);
    close_thread_tables(command.thd, &mut tables);
    result
}

fn execute_inner(
    command: &mut Command,
    tables: &mut OpenTables,
    select: PtSelectStmt,
    sql_command: Sqlcom,
) -> Result<(), Reported> {
    let mut items = Items::default();
    let mut lex = Lex {
        text: std::mem::take(&mut command.text),
        param_positions: std::mem::take(&mut command.param_list),
        yacc_lock_type: handler::ThrLockType::ReadDefault,
        sql_command,
        ..Default::default()
    };
    let Command { thd, protocol, .. } = command;
    let mut resolver = Resolver {
        thd,
        items: &mut items,
        tables,
        lex: &mut lex,
    };
    resolver.new_top_level_query()?;
    resolver.contextualize_select(select)?;
    if resolver.lex.result.is_some() {
        return Err(resolver.not_supported("SELECT ... INTO"));
    }
    open_and_lock_tables(&mut resolver)?;
    let unit = resolver.lex.unit.expect("a query was made");
    // `Sql_cmd_select::prepare_inner`
    let parameters = resolver.lex.global_parameters(unit);
    if !resolver.lex[parameters].has_limit() {
        resolver.lex[parameters].m_use_select_limit = true;
    }
    resolver.prepare_expression(unit, 0, 0)?;
    resolver.optimize_expression(unit)?;
    let mut send;
    let mut nowhere = QueryResultDo;
    let result: &mut dyn QueryResult = if sql_command == Sqlcom::Do {
        &mut nowhere
    } else {
        send = QueryResultSend::new(protocol);
        &mut send
    };
    let executed = Executor::new(&lex).execute(thd, &items, tables, result);
    thd.previous_found_rows = thd.current_found_rows;
    executed
}
