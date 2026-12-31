// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_select.cc (Sql_cmd_dml, Sql_cmd_select).

//! SELECT and DO.

use crate::sql_parse::Command;
use item::{Items, OpenTables};
use parser::PtSelectStmt;
use query::{Executor, Lex, QueryResult, QueryResultDo, QueryResultSend, Resolver};
use session::{Reported, Sqlcom};

/// `Sql_cmd_dml::execute`
pub fn execute(command: Command, select: PtSelectStmt, sql_command: Sqlcom) -> Result<(), Reported> {
    let Command { thd, protocol, .. } = command;
    let (mut items, mut tables) = (Items::default(), OpenTables::default());
    let mut lex = Lex {
        text: command.text,
        param_positions: command.param_list,
        yacc_lock_type: handler::ThrLockType::ReadDefault,
        sql_command,
        ..Default::default()
    };
    let mut resolver = Resolver {
        thd,
        items: &mut items,
        tables: &mut tables,
        lex: &mut lex,
    };
    resolver.new_top_level_query()?;
    resolver.contextualize_select(select)?;
    if resolver.lex.result.is_some() {
        return Err(resolver.not_supported("SELECT ... INTO"));
    }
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
    let executed = Executor::new(&lex).execute(thd, &items, &mut tables, result);
    thd.previous_found_rows = thd.current_found_rows;
    executed
}
