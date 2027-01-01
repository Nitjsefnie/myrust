// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4: what `itemize()` and `contextualize()` refuse while sql/sql_yacc.yy reads a stored program.

//! `CREATE` of a stored program: MySQL makes its items while it parses, so that a function that does not exist or has a wrong number
//! of arguments is an error at once. Here they are made once and thrown away.

use crate::sp_head::SpHead;
use errors::ER_NOT_SUPPORTED_YET;
use item::{Items, OpenTables};
use parser::{Expr, OptionValueKind, PtSelectStmt, PtSet, PtStartOptionValueList, SpInstrKind, Statement};
use query::{Lex, ParseContext, ParsingOptions, Resolver};
use session::{DiagnosticsArea, Reported, Sqlcom, Thd};
use std::sync::Arc;

pub fn check_program(thd: &mut Thd, sp: &SpHead) -> Result<(), Reported> {
    // The first one says what is wrong with the program; warnings are those of the parser.
    // Names without a database are of that of the program (`LEX::copy_db_to`).
    let caller_db = thd.db().cloned();
    thd.set_db(Some(sp.db.as_bytes().into()));
    let checked = sp
        .program
        .instructions
        .iter()
        .try_for_each(|instr| check_instr(thd, &sp.text, &instr.kind));
    thd.set_db(caller_db);
    checked
}

fn check_instr(thd: &mut Thd, text: &Arc<[u8]>, kind: &SpInstrKind) -> Result<(), Reported> {
    if let SpInstrKind::SetTriggerField { name, .. } = kind {
        item::SpFrame::check_trigger_field(thd, true, name)?;
    }
    match kind {
        SpInstrKind::Set { value: Some(e), .. }
        | SpInstrKind::SetTriggerField { value: e, .. }
        | SpInstrKind::JumpIfNot { expr: e, .. }
        | SpInstrKind::SetCaseExpr { expr: e, .. }
        | SpInstrKind::JumpCaseWhen { expr: e, .. }
        | SpInstrKind::Freturn(e) => check_expr(thd, text, &e.expr),
        SpInstrKind::Cpush { select, .. } => check_select(thd, text, select),
        SpInstrKind::Stmt { statement, .. } => match &**statement {
            Statement::Select(select) | Statement::Do(select) => check_select(thd, text, select),
            Statement::Set(set) => {
                let PtStartOptionValueList::Values(values) = &set.list else {
                    return Ok(());
                };
                values
                    .iter()
                    .try_for_each(|value| check_set_value(thd, text, &value.value))
            }
            Statement::Call { opt_expr_list, .. } => {
                opt_expr_list.iter().try_for_each(|expr| check_expr(thd, text, expr))
            }
            Statement::CreateView(view) => check(thd, text, |r| {
                r.lex.sql_command = Sqlcom::CreateView;
                r.lex.parsing_options = ParsingOptions {
                    allows_variable: false,
                    allows_select_into: false,
                    ..ParsingOptions::default()
                };
                let block = r.new_top_level_query()?;
                r.contextualize_query(&mut ParseContext::new(block), view.query_expression.clone())
            }),
            _ => Ok(()),
        },
        _ => Ok(()),
    }
}

/// The expressions of SET.
pub fn values_of_set(set: &PtSet) -> Vec<Expr> {
    let PtStartOptionValueList::Values(values) = &set.list else {
        return Vec::new();
    };
    let value = |value: &OptionValueKind| match value {
        OptionValueKind::ScopedSystemVariable { opt_expr, .. }
        | OptionValueKind::Variable { opt_expr, .. }
        | OptionValueKind::SystemVariable { opt_expr, .. } => opt_expr.clone(),
        OptionValueKind::UserVar { expr, .. } => Some(expr.clone()),
        _ => None,
    };
    values.iter().filter_map(|v| value(&v.value)).collect()
}

fn check_set_value(thd: &mut Thd, text: &Arc<[u8]>, value: &OptionValueKind) -> Result<(), Reported> {
    let expr = match value {
        OptionValueKind::ScopedSystemVariable {
            opt_prefix,
            name,
            opt_expr,
            ..
        }
        | OptionValueKind::Variable {
            opt_prefix,
            name,
            opt_expr,
            ..
        }
        | OptionValueKind::SystemVariable {
            opt_prefix,
            name,
            opt_expr,
            ..
        } => {
            if opt_prefix.is_none() {
                session::set_var::find_tracked(thd, name)?;
            }
            opt_expr.as_ref()
        }
        OptionValueKind::UserVar { expr, .. } => Some(expr),
        _ => None,
    };
    expr.map_or(Ok(()), |expr| check_expr(thd, text, expr))
}

fn check_expr(thd: &mut Thd, text: &Arc<[u8]>, expr: &Expr) -> Result<(), Reported> {
    check(thd, text, |r| {
        let block = r.new_top_level_query()?;
        r.itemize(&mut ParseContext::new(block), expr.clone())?;
        Ok(())
    })
}

fn check_select(thd: &mut Thd, text: &Arc<[u8]>, select: &PtSelectStmt) -> Result<(), Reported> {
    check(thd, text, |r| {
        r.new_top_level_query()?;
        r.contextualize_select(select.clone())
    })
}

/// What the server cannot do yet is no error of the program: it says so when it runs.
fn check(
    thd: &mut Thd,
    text: &Arc<[u8]>,
    make: impl FnOnce(&mut Resolver) -> Result<(), Reported>,
) -> Result<(), Reported> {
    let mut lex = Lex {
        text: text.clone(),
        sql_command: Sqlcom::Select,
        ..Default::default()
    };
    thd.push_diagnostics_area(DiagnosticsArea::default());
    let done = make(&mut Resolver {
        thd: &mut *thd,
        items: &mut Items::default(),
        tables: &mut OpenTables::default(),
        lex: &mut lex,
    });
    let da = thd.pop_diagnostics_area();
    match da.error() {
        Some(error) if done.is_err() && error.mysql_errno != ER_NOT_SUPPORTED_YET => {
            let max = thd.variables.max_error_count;
            thd.da().set_error_status(error.clone());
            thd.da().copy_conditions_from(&da, false, max);
            done
        }
        _ => Ok(()),
    }
}
