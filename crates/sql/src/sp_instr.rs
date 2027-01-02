// Copyright (c) 2012, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sp_instr.h, sql/sp_instr.cc.

//! The instructions of a stored program.
//!
//! The parser has made a tree for each. An expression that needs nothing but variables is resolved once and evaluated each time. A
//! statement, and an expression with a subquery, a stored function or a user variable, whose type can be another one the next time, is
//! taken apart anew from a copy of its tree, as MySQL does after a change of its metadata.

use crate::query_logger::{general_log_write, log_slow_statement};
use crate::query_text::StatementStart;
use crate::sp_head::{SpHead, release_locks};
use crate::sp_rcontext::SpRcontext;
use crate::sql_cursor::{self, CursorWish};
use crate::sql_parse::{Command, execute_command};
use crate::sql_select::open_cursor;
use crate::thread_tables::{close_thread_tables, lock_tables, open_tables};
use crate::transaction::statement_ends;
use errors::*;
use item::sp_frame::check_trigger_column;
use item::{EvalContext, Functype, Item, ItemBase, ItemId, ItemKind, Items, NoServices, OpenTables, Walk};
use parser::{SpExpr, SpInstrKind, SpPcontextId, SpQuery, Statement, SymbolLocation};
use protocol::Protocol;
use query::{Lex, ParseContext, Resolver};
use session::auth_acls::UPDATE_ACL;
use session::query_options::OPTION_LOG_OFF;
use session::{DiagnosticsStatus, EnumServerCommand, Reported, Sqlcom, Thd, next_query_id};
use std::sync::Arc;

/// Where the program goes on.
pub enum Next {
    Instr(u32),
    /// `RETURN`
    End,
}

/// What an instruction keeps from one execution to the next.
#[derive(Default)]
pub enum SpInstrState {
    #[default]
    None,
    /// A resolved expression without tables.
    Expression(Box<(Items, ItemId)>),
}

/// `sp_instr::get_psi_info`
fn instr_class(kind: &SpInstrKind) -> Option<&'static psi::InstrClass> {
    macro_rules! classes {
        ($($kind:ident => $name:literal),* $(,)?) => {
            match kind {
                $(SpInstrKind::$kind { .. } => {
                    static KEY: psi::Key = psi::Key::new(concat!("statement/sp/", $name));
                    KEY.class()
                })*
            }
        };
    }
    classes! {
        Stmt => "stmt", Set => "set", SetTriggerField => "set_trigger_field", Jump => "jump", JumpIfNot => "jump_if_not",
        SetCaseExpr => "set_case_expr", JumpCaseWhen => "jump_if_not", Freturn => "freturn", HpushJump => "hpush_jump",
        Hpop => "hpop", Hreturn => "hreturn", Cpush => "cpush", Cpop => "cpop", Copen => "copen", Cclose => "cclose",
        Cfetch => "cfetch", Error => "error",
    }
}

impl SpHead {
    /// `get_cont_dest`: where a CONTINUE handler goes on.
    pub fn cont_dest(&self, ip: usize) -> u32 {
        match self.program.instructions[ip].kind {
            SpInstrKind::JumpIfNot { cont_dest, .. }
            | SpInstrKind::JumpCaseWhen { cont_dest, .. }
            | SpInstrKind::SetCaseExpr { cont_dest, .. } => cont_dest,
            _ => ip as u32 + 1,
        }
    }

    /// `sp_instr::execute`, measured as a statement of its own.
    pub fn execute_instr(
        &self,
        thd: &mut Thd,
        protocol: &mut Protocol,
        rctx: &mut SpRcontext,
        ip: usize,
    ) -> Result<Next, Reported> {
        let class = instr_class(&self.program.instructions[ip].kind);
        if class.is_none() || rctx.psi.is_none() {
            return self.execute_measured(thd, protocol, rctx, ip);
        }
        let program = rctx.psi.clone();
        thd.with_own_statement_psi(|thd| {
            thd.start_statement_psi(class, program);
            let next = self.execute_measured(thd, protocol, rctx, ip);
            thd.end_statement_psi();
            next
        })
    }

    fn execute_measured(
        &self,
        thd: &mut Thd,
        protocol: &mut Protocol,
        rctx: &mut SpRcontext,
        ip: usize,
    ) -> Result<Next, Reported> {
        let instr = &self.program.instructions[ip];
        let next = Next::Instr(ip as u32 + 1);
        let frame = rctx.frame.clone();
        match &instr.kind {
            SpInstrKind::Stmt { query, statement } => {
                self.execute_statement(thd, protocol, rctx, *query, statement)?;
            }
            SpInstrKind::Set { offset, value } => {
                clear_da(thd);
                let field = &frame.share.fields[*offset as usize];
                let Some(value) = value else {
                    field.set_null(thd, &mut frame.variables.borrow_mut());
                    return Ok(next);
                };
                let store = |cx: &mut EvalContext, item| cx.sp_eval_expr(item, field, &frame.variables);
                let done = self.evaluate(thd, ip, value, None, store);
                if done.is_err() {
                    field.set_null(thd, &mut frame.variables.borrow_mut());
                }
                done?;
            }
            SpInstrKind::SetTriggerField { name, value } => {
                clear_da(thd);
                let (share, rows) = frame.trigger.as_ref().expect("it is a trigger");
                let same = |f: &&::handler::Field| query::same_name(f.field_name.as_bytes(), name);
                let Some(field) = share.fields.iter().find(same) else {
                    let args = [name.as_bytes().into(), "NEW".into()];
                    return Err(thd.my_error(ER_BAD_FIELD_ERROR, &args));
                };
                check_trigger_column(thd, UPDATE_ACL, share, field)?;
                self.evaluate(thd, ip, value, None, |cx, item| cx.set_trigger_field(item, field, rows))?;
            }
            SpInstrKind::Jump { dest } => return Ok(Next::Instr(*dest)),
            SpInstrKind::JumpIfNot { dest, expr, .. } => {
                clear_da(thd);
                let holds = self.evaluate(thd, ip, expr, None, |cx, item| cx.val_bool(item))?;
                if holds != Some(true) {
                    return Ok(Next::Instr(*dest));
                }
            }
            SpInstrKind::SetCaseExpr { id, expr, .. } => {
                clear_da(thd);
                let value = self.evaluate(thd, ip, expr, None, |cx, item| {
                    Ok((cx.items[item].base.clone(), cx.val_native(item)?))
                });
                let mut held = frame.case_exprs.borrow_mut();
                let held = &mut held[*id as usize];
                match value {
                    Ok(value) => *held = Some(value),
                    Err(e) => {
                        // It has a value even if a handler goes on.
                        let null = Item::null();
                        held.get_or_insert((
                            ItemBase {
                                fixed: true,
                                ..null.base
                            },
                            item::CachedValue::Null,
                        ));
                        return Err(e);
                    }
                }
            }
            SpInstrKind::JumpCaseWhen { dest, id, expr, .. } => {
                clear_da(thd);
                let holds = self.evaluate(thd, ip, expr, Some(*id), |cx, item| cx.val_bool(item))?;
                if holds != Some(true) {
                    return Ok(Next::Instr(*dest));
                }
            }
            SpInstrKind::Freturn(expr) => {
                clear_da(thd);
                rctx.return_value_set = true;
                let (share, row) = frame.result.as_ref().expect("only a function returns a value");
                self.evaluate(thd, ip, expr, None, |cx, item| {
                    cx.sp_eval_expr(item, &share.fields[0], row)
                })?;
                return Ok(Next::End);
            }
            SpInstrKind::HpushJump { dest, handler } => {
                rctx.push_handler(*handler, ip as u32 + 1);
                return Ok(Next::Instr(*dest));
            }
            SpInstrKind::Hpop => rctx.pop_handlers(&self.program, instr.ctx),
            SpInstrKind::Hreturn { dest } => {
                let to = match *dest {
                    0 => rctx.last_handler_continue_ip(),
                    dest => dest,
                };
                let target = self.program.instructions.get(to as usize);
                let target = target.map_or(SpPcontextId(0), |instr| instr.ctx);
                rctx.exit_handler(thd, &self.program, target);
                return Ok(Next::Instr(to));
            }
            SpInstrKind::Cpush { .. } => rctx.push_cursor(ip),
            SpInstrKind::Cpop { count } => rctx.pop_cursors(thd, *count),
            SpInstrKind::Copen { cursor_idx } => {
                clear_da(thd);
                let push = rctx.cursor_to_open(thd, *cursor_idx)?;
                let SpInstrKind::Cpush { select, query, .. } = &self.program.instructions[push].kind else {
                    unreachable!("a cursor is declared by it");
                };
                self.show_query(thd, query.start, self.query_text(*query, false));
                let done = open_cursor(self.command(thd, protocol), (**select).clone());
                release_locks(thd);
                let mut made = thd.slot::<CursorWish>().made.take();
                if done.is_err() {
                    sql_cursor::close(thd, &mut made);
                }
                done?;
                let table = sql_cursor::open(thd, made.expect("the query has run"))?;
                rctx.open_cursor(*cursor_idx, table);
            }
            SpInstrKind::Cclose { cursor_idx } => {
                clear_da(thd);
                rctx.close_cursor(thd, *cursor_idx)?;
            }
            SpInstrKind::Cfetch { cursor_idx, vars } => {
                clear_da(thd);
                rctx.fetch(thd, *cursor_idx, vars)?;
            }
            SpInstrKind::Error { code } => {
                thd.my_error(*code, &[]);
                return Err(thd.check_error().expect_err("it was just raised"));
            }
        }
        Ok(next)
    }

    fn query_text(&self, at: SymbolLocation, is_set: bool) -> Arc<[u8]> {
        let text = &self.raw_text[at.range()];
        match is_set {
            true => [b"SET", text].concat().into(),
            false => text.into(),
        }
    }

    fn show_query(&self, thd: &mut Thd, start: u32, text: Arc<[u8]>) {
        *thd.slot() = StatementStart(Some(start));
        thd.query_id = next_query_id();
        thd.set_query_for_display(&text);
        thd.set_query(Some(text));
    }

    fn command<'a>(&self, thd: &'a mut Thd, protocol: &'a mut Protocol) -> Command<'a> {
        Command {
            thd,
            protocol,
            text: self.text.clone(),
            param_list: Vec::new(),
            params: Vec::new(),
            only_prepare: None,
        }
    }

    /// `sp_instr_stmt::execute`
    fn execute_statement(
        &self,
        thd: &mut Thd,
        protocol: &mut Protocol,
        rctx: &mut SpRcontext,
        query: SpQuery,
        statement: &Statement,
    ) -> Result<(), Reported> {
        self.show_query(thd, query.at.start, self.query_text(query.at, query.is_set));
        let is_logged = thd.variables.option_bits & OPTION_LOG_OFF == 0;
        if is_logged && let Some(text) = thd.query().cloned() {
            general_log_write(thd, EnumServerCommand::Query, &text);
        }
        // A statement before the program may have failed in the middle of its rows.
        thd.result_set_started = false;
        let again = std::mem::replace(&mut thd.is_resolved_again, true);
        thd.leave_stage();
        let result = execute_command(self.command(thd, protocol), statement.clone(), false);
        thd.enter_stage(session::stages::stage_closing_tables);
        thd.is_resolved_again = again;
        // A result set is told at once, since another may follow.
        if matches!(thd.da().status, DiagnosticsStatus::Eof) {
            thd.update_slow_query_status();
            protocol.send_statement_status(thd);
        }
        rctx.end_partial_result_set = std::mem::take(&mut thd.result_set_started) && result.is_err();
        if result.is_ok() && thd.enable_slow_log {
            log_slow_statement(thd);
        }
        result?;
        thd.check_error()
    }

    /// `sp_lex_instr::execute_expression`: resolves the expression and gives it to `use_it`. With `case_id` it is `CASE = expression`.
    fn evaluate<R>(
        &self,
        thd: &mut Thd,
        ip: usize,
        expr: &SpExpr,
        case_id: Option<u32>,
        use_it: impl FnOnce(&mut EvalContext, ItemId) -> Result<R, Reported>,
    ) -> Result<R, Reported> {
        thd.query_id = next_query_id();
        // It is taken out while it runs: a recursive call resolves its own.
        let state = std::mem::take(&mut *self.states[ip].borrow_mut());
        if let SpInstrState::Expression(resolved) = state {
            let (items, item) = &*resolved;
            let result = use_it(
                &mut EvalContext {
                    thd,
                    items,
                    tables: &mut OpenTables::default(),
                    services: &NoServices,
                },
                *item,
            );
            items.cleanup();
            *self.states[ip].borrow_mut() = SpInstrState::Expression(resolved);
            let result = result?;
            thd.check_error()?;
            return Ok(result);
        }
        let (mut items, mut tables) = (Items::default(), OpenTables::default());
        let mut lex = Lex {
            text: self.text.clone(),
            sql_command: Sqlcom::Select,
            ..Default::default()
        };
        let mut r = Resolver {
            thd,
            items: &mut items,
            tables: &mut tables,
            lex: &mut lex,
        };
        let result = resolve_and_use(&mut r, expr, case_id, use_it);
        let uses_tables = !r.lex.query_tables.is_empty();
        let result = statement_ends(r.thd, result);
        close_thread_tables(r.thd, r.tables);
        if uses_tables || !r.lex.sroutines.is_empty() {
            release_locks(r.thd);
        }
        let (item, result) = result?;
        r.thd.check_error()?;
        if is_simple(r.lex, r.items, item) {
            items.cleanup();
            *self.states[ip].borrow_mut() = SpInstrState::Expression(Box::new((items, item)));
        }
        Ok(result)
    }
}

fn resolve_and_use<R>(
    r: &mut Resolver,
    expr: &SpExpr,
    case_id: Option<u32>,
    use_it: impl FnOnce(&mut EvalContext, ItemId) -> Result<R, Reported>,
) -> Result<(ItemId, R), Reported> {
    let block = r.new_top_level_query()?;
    let mut item = r.itemize(&mut ParseContext::new(block), expr.expr.clone())?;
    if let Some(id) = case_id {
        let case = r.items.add(Item {
            base: ItemBase {
                used_tables: item::INNER_TABLE_BIT,
                ..Default::default()
            },
            kind: ItemKind::CaseExpr { id },
        });
        item = r.items.new_comparison(r.thd, Functype::Eq, case, item)?;
    }
    open_tables(r)?;
    r.fix_fields(&mut item)?;
    r.check_cols(item, 1)?;
    if r.items[item].base.data_type == ::handler::FieldType::Invalid {
        r.items_context()
            .propagate_default_type(item, ::handler::FieldType::Varchar)?;
    }
    lock_tables(r)?;
    r.optimize_lone_subqueries(block)?;
    let result = r.eval(|cx| use_it(cx, item))?;
    Ok((item, result))
}

/// The expression can be evaluated again as it is.
fn is_simple(lex: &Lex, items: &Items, item: ItemId) -> bool {
    lex.query_expressions.len() == 1
        && lex.sroutines.is_empty()
        && !items.walk(item, Walk::Postfix, &mut |items, id| match &items[id].kind {
            ItemKind::Subselect(_) | ItemKind::CaseExpr { .. } => true,
            ItemKind::Func(f) => matches!(f.imp.functype(), Functype::Guservar | Functype::Suservar),
            _ => false,
        })
}

/// `sp_instr::clear_da`
fn clear_da(thd: &mut Thd) {
    let da = thd.da();
    da.reset_status();
    da.reset_conditions();
}
