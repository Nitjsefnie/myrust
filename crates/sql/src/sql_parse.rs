// Copyright (c) 1999, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_parse.cc (COM_QUERY of dispatch_command, dispatch_sql_command, mysql_execute_command).

//! Runs the statements of a COM_QUERY one after the other.

use crate::{Sql, sql_select};
use errors::ER_NOT_SUPPORTED_YET;
use parser::{Parsed, ParserOptions, Statement};
use protocol::mysql_com::CLIENT_MULTI_STATEMENTS;
use protocol::{Dispatcher, Protocol, PsParam};
use query::{parse_sql, parser_options};
use session::{KilledState, Reported, SERVER_MORE_RESULTS_EXISTS, Sqlcom, Thd, next_query_id};
use std::sync::Arc;

/// A statement on its way: MySQL finds all of it through `thd`.
pub struct Command<'a> {
    pub thd: &'a mut Thd,
    pub protocol: &'a mut Protocol,
    /// The text without version comments, in which `Pos::cpp` counts.
    pub text: Box<[u8]>,
    /// Where each `?` stands.
    pub param_list: Vec<u32>,
}

impl Dispatcher for Sql {
    fn query(&self, thd: &mut Thd, protocol: &mut Protocol, query: &[u8], _: &[PsParam<'_>]) -> bool {
        let mut rest = query;
        loop {
            // Its error is in the diagnostics area, where the answer is made from.
            let next = dispatch_sql_command(thd, protocol, rest);
            let Some(next) = next.filter(|_| thd.shared.killed() == KilledState::NotKilled && !thd.da().is_error())
            else {
                return false;
            };
            protocol.send_statement_status(thd);
            rest = &rest[next..];
            let space = |c: &u8| c.is_ascii_whitespace() || *c == 0x0B;
            rest = &rest[rest.iter().position(|c| !space(c)).unwrap_or(rest.len())..];
            thd.set_query(Some(rest.into()));
            thd.query_id = next_query_id();
            thd.shared.status.questions.add(1);
            thd.set_time();
        }
    }
}

/// `dispatch_sql_command`: runs the first statement of the text. Gives the place of the next one, if there is one.
fn dispatch_sql_command(thd: &mut Thd, protocol: &mut Protocol, text: &[u8]) -> Option<usize> {
    thd.reset_for_next_command();
    let options = ParserOptions {
        multi_statements: protocol.has_client_capability(CLIENT_MULTI_STATEMENTS),
        ..parser_options(thd).ok()?
    };
    let (parsed, keep_conditions) = parse_sql(thd, text, &options).ok()?;
    let next = parsed.next_statement;
    if let Some(next) = next {
        // Without the semicolon.
        thd.set_query(Some(Arc::from(&text[..next - 1])));
        thd.server_status |= SERVER_MORE_RESULTS_EXISTS;
    }
    // Its error is reported.
    let _ = mysql_execute_command(thd, protocol, text, parsed, keep_conditions);
    next
}

/// `mysql_execute_command`
fn mysql_execute_command(
    thd: &mut Thd,
    protocol: &mut Protocol,
    text: &[u8],
    parsed: Parsed,
    keep_conditions: bool,
) -> Result<(), Reported> {
    thd.da().reset_status();
    if !keep_conditions {
        thd.da().reset_conditions();
    }
    if let Some(command) = sql_command(&parsed.statement) {
        thd.shared.status.com[command as usize].add(1);
    }
    let command = Command {
        thd,
        protocol,
        text: parsed.cpp.text(text).into(),
        param_list: parsed.param_list,
    };
    let result = match parsed.statement {
        Statement::Empty => {
            command.thd.my_ok(0, 0, b"");
            Ok(())
        }
        Statement::Select(select) => sql_select::execute(command, *select, Sqlcom::Select),
        Statement::Do(select) => sql_select::execute(command, *select, Sqlcom::Do),
        Statement::Todo(what) => Err(command.thd.my_error(ER_NOT_SUPPORTED_YET, &[what.into()])),
        Statement::Partial(_) => unreachable!("only a part of a stored object is parsed so"),
    };
    if thd.shared.killed() != KilledState::NotKilled {
        thd.check_killed()?;
    }
    result
}

/// `lex->sql_command`; `None`: the parser does not say yet.
fn sql_command(statement: &Statement) -> Option<Sqlcom> {
    Some(match statement {
        Statement::Empty => Sqlcom::EmptyQuery,
        Statement::Select(_) => Sqlcom::Select,
        Statement::Do(_) => Sqlcom::Do,
        Statement::Todo(_) | Statement::Partial(_) => return None,
    })
}
