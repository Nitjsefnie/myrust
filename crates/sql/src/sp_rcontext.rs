// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sp_rcontext.h, sql/sp_rcontext.cc.

//! A stored program while it runs: its variables, the handlers and cursors that are declared, the handlers that are running.

use crate::sp_head::SpHead;
use crate::sql_cursor::MaterializedCursor;
use errors::*;
use item::{CachedValue, EvalContext, Item, ItemBase, ItemKind, Items, Literal, NoServices, OpenTables, SpFrame};
use parser::{SpHandlerId, SpPcontextId, SpProgram};
use session::{DiagnosticsArea, KilledState, Reported, Severity, SqlCondition, Thd};
use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

/// `sp_rcontext`; what expressions read of it is the `SpFrame`.
pub struct SpRcontext {
    /// `sp_head::m_sp_share`
    pub psi: Option<std::sync::Arc<psi::Program>>,
    pub frame: Rc<SpFrame>,
    /// `m_visible_handlers`: declared ones, with the instruction they begin at.
    visible_handlers: Vec<(SpHandlerId, u32)>,
    /// `m_activated_handlers`: each works in a diagnostics area of its own; where the program goes on after it, if that is not the end of a
    /// block; the condition it was called for.
    activated_handlers: Vec<HandlerCallFrame>,
    /// `m_cstack`: the statement of each cursor, and its rows while it is open.
    cursors: Vec<(usize, Option<MaterializedCursor>)>,
    pub return_value_set: bool,
    /// A result set was begun and not finished.
    pub end_partial_result_set: bool,
}

struct HandlerCallFrame {
    handler: SpHandlerId,
    continue_ip: u32,
}

impl SpRcontext {
    /// `create`
    pub fn new(thd: &Thd, sp: &SpHead, frame_of_trigger: Option<SpTriggerRows>) -> SpRcontext {
        let root = sp.program.contexts.root();
        let mut variables = sp.variables.new_record();
        for field in &sp.variables.fields {
            field.set_null(thd, &mut variables);
        }
        SpRcontext {
            psi: None,
            frame: Rc::new(SpFrame {
                share: sp.variables.clone(),
                variables: RefCell::new(variables),
                case_exprs: RefCell::new(vec![None; root.num_case_exprs() as usize]),
                trigger: frame_of_trigger,
                new_is_read_only: sp.new_is_read_only,
                result: sp.result.borrow().clone().map(|share| {
                    let row = RefCell::new(share.new_record());
                    (share, row)
                }),
                columns_set: RefCell::default(),
                raised: RefCell::default(),
            }),
            visible_handlers: Vec::new(),
            activated_handlers: Vec::new(),
            cursors: Vec::new(),
            return_value_set: false,
            end_partial_result_set: false,
        }
    }

    /// Makes it the one that expressions read, and gives the one before it.
    pub fn enter(&self, thd: &mut Thd) -> Option<Rc<dyn Any>> {
        thd.sp_runtime_ctx.replace(self.frame.clone())
    }

    /// `set_variable` to a value that is no item of the program.
    pub fn set_item(&self, thd: &mut Thd, offset: u32, value: Item) -> Result<(), Reported> {
        set_sp_variable(thd, &self.frame, offset, value)
    }

    pub fn push_handler(&mut self, handler: SpHandlerId, first_ip: u32) {
        self.visible_handlers.push((handler, first_ip));
    }

    /// `pop_handlers`: those of this scope and of the ones in it.
    pub fn pop_handlers(&mut self, program: &SpProgram, scope: SpPcontextId) {
        let level = program.contexts[scope].level;
        let inner = |(handler, _): &(SpHandlerId, u32)| program.contexts[handler.scope].level >= level;
        while self.visible_handlers.last().is_some_and(inner) {
            self.visible_handlers.pop();
        }
    }

    fn pop_handler_frame(&mut self, thd: &mut Thd) {
        self.activated_handlers.pop();
        self.frame.raised.borrow_mut().pop();
        let of_handler = thd.pop_diagnostics_area();
        let max = thd.variables.max_error_count;
        let da = thd.da();
        da.reset_conditions();
        da.copy_conditions_from(&of_handler, true, max);
    }

    /// `exit_handler`: the handlers inside of `target` have ended.
    pub fn exit_handler(&mut self, thd: &mut Thd, program: &SpProgram, target: SpPcontextId) {
        self.pop_handler_frame(thd);
        let level = |scope: SpPcontextId| program.contexts[scope].level;
        while let Some(frame) = self.activated_handlers.last() {
            if level(frame.handler.scope) <= level(target) {
                break;
            }
            self.pop_handler_frame(thd);
        }
        thd.da().current_statement_cond_count = 0;
    }

    /// `get_last_handler_continue_ip`
    pub fn last_handler_continue_ip(&self) -> u32 {
        self.activated_handlers.last().expect("a handler ends").continue_ip
    }

    /// `handle_sql_condition`: looks for a handler for what the instruction has raised, and gives the instruction it begins at.
    pub fn handle_sql_condition(
        &mut self,
        thd: &mut Thd,
        program: &SpProgram,
        scope: SpPcontextId,
        cont_dest: u32,
    ) -> Option<u32> {
        let find = |c: &SqlCondition| {
            let (is_error, is_warning) = (c.severity == Severity::Error, c.severity == Severity::Warning);
            let contexts = &program.contexts;
            contexts.find_handler(scope, &c.sqlstate, c.mysql_errno, is_error, is_warning)
        };
        let da = thd.da();
        let (handler, condition) = if let Some(error) = da.error() {
            (find(error)?, error_condition(da).unwrap_or(error).clone())
        } else if da.current_statement_cond_count > 0 {
            // The last warning that has a handler counts.
            let warnings = da.conditions.iter().filter(|c| c.severity != Severity::Error);
            let mut found = warnings.filter_map(|c| Some((find(c)?, c)));
            let (handler, condition) = found.next_back()?;
            (handler, condition.clone())
        } else {
            return None;
        };
        // One of the scope may not be declared yet.
        let &(_, first_ip) = self.visible_handlers.iter().find(|(visible, _)| *visible == handler)?;
        let is_continue = program.contexts[handler].is_continue;
        self.activated_handlers.push(HandlerCallFrame {
            handler,
            continue_ip: if is_continue { cont_dest } else { 0 },
        });
        self.frame.raised.borrow_mut().push(condition);
        thd.da().reset_status();
        thd.is_fatal_error = false;
        thd.shared.set_killed(KilledState::NotKilled);
        thd.push_copied_diagnostics_area();
        let da = thd.da();
        da.mark_preexisting_conditions();
        da.current_statement_cond_count = 0;
        Some(first_ip)
    }

    // Cursors.

    pub fn push_cursor(&mut self, instr: usize) {
        self.cursors.push((instr, None));
    }

    pub fn pop_cursors(&mut self, count: u32) {
        self.cursors.truncate(self.cursors.len() - count as usize);
    }

    /// The instruction that declared the cursor.
    pub fn cursor_to_open(&self, thd: &mut Thd, cursor_idx: u32) -> Result<usize, Reported> {
        match &self.cursors[cursor_idx as usize] {
            (_, Some(_)) => Err(thd.my_error(ER_SP_CURSOR_ALREADY_OPEN, &[])),
            (instr, None) => Ok(*instr),
        }
    }

    pub fn open_cursor(&mut self, cursor_idx: u32, rows: MaterializedCursor) {
        self.cursors[cursor_idx as usize].1 = Some(rows);
    }

    pub fn close_cursor(&mut self, thd: &mut Thd, cursor_idx: u32) -> Result<(), Reported> {
        match self.cursors[cursor_idx as usize].1.take() {
            Some(_) => Ok(()),
            None => Err(thd.my_error(ER_SP_CURSOR_NOT_OPEN, &[])),
        }
    }

    /// `sp_cursor::fetch`
    pub fn fetch(&mut self, thd: &mut Thd, cursor_idx: u32, vars: &[u32]) -> Result<(), Reported> {
        let Some(cursor) = &mut self.cursors[cursor_idx as usize].1 else {
            return Err(thd.my_error(ER_SP_CURSOR_NOT_OPEN, &[]));
        };
        if vars.len() != cursor.columns.len() {
            return Err(thd.my_error(ER_SP_WRONG_NO_OF_FETCH_ARGS, &[]));
        }
        let Some(row) = cursor.rows.next() else {
            return Err(thd.my_error(ER_SP_FETCH_NO_DATA, &[]));
        };
        let columns = cursor.columns.clone();
        for ((&offset, value), like) in vars.iter().zip(row).zip(columns.iter()) {
            self.set_item(thd, offset, constant_like(value, like))?;
        }
        Ok(())
    }
}

/// `Item_splocal::set_value`: in the program that runs, or in the one that called it.
pub fn set_sp_variable(thd: &mut Thd, frame: &SpFrame, offset: u32, value: Item) -> Result<(), Reported> {
    let mut items = Items::default();
    let id = items.add(value);
    let mut cx = EvalContext {
        thd,
        items: &items,
        tables: &mut OpenTables::default(),
        services: &NoServices,
    };
    cx.sp_eval_expr(id, &frame.share.fields[offset as usize], &frame.variables)
}

/// A constant with the type of an item that had this value.
pub fn constant_like(value: CachedValue, like: &ItemBase) -> Item {
    let base = ItemBase {
        used_tables: 0,
        fixed: true,
        ..like.clone()
    };
    let kind = match value {
        CachedValue::Null => ItemKind::Null,
        value => ItemKind::Literal(Literal {
            value,
            presentation: None,
            cs_specified: false,
            typed: false,
            converted_from: None,
        }),
    };
    Item { base, kind }
}

/// The table of a trigger, and its rows.
pub type SpTriggerRows = (std::sync::Arc<::handler::TableShare>, RefCell<[::handler::Record; 2]>);

/// `Diagnostics_area::error_condition`: that of the list which is the error of the statement.
fn error_condition(da: &DiagnosticsArea) -> Option<&SqlCondition> {
    let error = da.error()?;
    let same = |c: &&SqlCondition| {
        c.severity == Severity::Error && c.mysql_errno == error.mysql_errno && c.sqlstate == error.sqlstate
    };
    da.conditions.iter().find(same)
}
