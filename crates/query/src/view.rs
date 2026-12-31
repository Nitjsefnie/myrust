// Copyright (c) 2004, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_view.cc (parse_view_definition), sql/sql_lex.cc (Query_expression::is_mergeable),
// sql/error_handler.cc (View_error_handler).

//! A view in a query: its definition becomes the query expression of the `TableRef` that names it. The crate above reads the definition and
//! opens the tables in it.

use crate::sql_lex::*;
use crate::{ParseContext, Resolver, same_name};
use errors::*;
use handler::{MdlType, ThrLockType};
use item::{QueryBlockId, QueryExpressionId, TableId};
use parser::{PtSelectStmt, ViewCheck};
use session::{InternalErrorHandler, Reported, Severity, SqlCondition, Sqlcom, Thd};
use std::sync::Arc;

/// What a `Table_ref` knows of the view that it names.
#[derive(Clone, Debug, Default)]
pub struct ViewRef {
    /// As CREATE VIEW gave it; `TableRef::effective_algorithm` is what becomes of it.
    pub algorithm: ViewAlgorithm,
    pub with_check: ViewCheck,
    pub updatable_view: bool,
    /// `view_suid`: it runs with the rights of its definer.
    pub suid: bool,
    pub definer_user: Box<[u8]>,
    pub definer_host: Box<[u8]>,
    pub is_system_view: bool,
}

/// `MAX_SELECT_NESTING`
const MAX_SELECT_NESTING: i32 = 63;

impl Resolver<'_> {
    /// `open_and_read_view`: whether the view may stand here.
    pub fn check_view_reference(&mut self, table: TableId) -> Result<(), Reported> {
        let t = &self.lex[table];
        if let Some(hint) = t.index_hints.first() {
            let key: &[u8] = hint.key_name.as_deref().map_or(b"", |name| name);
            let args = [key.into(), (&t.table_name[..]).into()];
            return Err(self.thd.my_error(ER_KEY_DOES_NOT_EXITS, &args));
        }
        let mut precedent = t.referencing_view;
        while let Some(view) = precedent {
            let v = &self.lex[view];
            if same_name(&v.table_name, &t.table_name) && same_name(&v.db, &t.db) {
                let top = &self.lex[self.lex.top_table(table)];
                let args = [(&top.db[..]).into(), (&top.table_name[..]).into()];
                return Err(self.thd.my_error(ER_VIEW_RECURSIVE, &args));
            }
            precedent = v.referencing_view;
        }
        Ok(())
    }

    /// `parse_view_definition` from the parse tree on: takes the query of the view apart, with the names in it on their own, and hangs it below
    /// the block that names the view. `text` is the one in which the positions of the tree count.
    pub fn contextualize_view(
        &mut self,
        table: TableId,
        view: ViewRef,
        select: PtSelectStmt,
        text: Arc<[u8]>,
    ) -> Result<(), Reported> {
        let first_table = self.lex.table_refs.len();
        let first_query_table = self.lex.query_tables.len();
        let first_block = self.lex.query_blocks.len();
        let first_context = self.lex.contexts.len();
        let saved_text = std::mem::replace(&mut self.lex.text, text);
        let saved_params = std::mem::take(&mut self.lex.param_positions);
        let saved_command = std::mem::replace(&mut self.lex.sql_command, Sqlcom::Select);
        let saved_locks = (self.lex.yacc_lock_type, self.lex.yacc_mdl_type);
        (self.lex.yacc_lock_type, self.lex.yacc_mdl_type) = (ThrLockType::ReadDefault, MdlType::SharedRead);
        let saved_system = std::mem::replace(&mut self.lex.parsing_system_view, view.is_system_view);
        let result = self.contextualize_alone(select);
        self.lex.parsing_system_view = saved_system;
        (self.lex.yacc_lock_type, self.lex.yacc_mdl_type) = saved_locks;
        self.lex.sql_command = saved_command;
        self.lex.param_positions = saved_params;
        self.lex.text = saved_text;
        let expression = result?;

        let first = self.lex[expression].query_blocks[0];
        self.lex[first].remove_base_options(session::query_options::OPTION_FOUND_ROWS);
        let top = self.lex.top_table(table);
        for t in &mut self.lex.table_refs[first_table..] {
            t.belong_to_view = Some(top);
            t.referencing_view = Some(table);
        }
        // The tables of the view follow it.
        let new: Vec<TableId> = self.lex.query_tables.drain(first_query_table..).collect();
        let place = self.lex.query_tables.iter().position(|&t| t == table);
        let place = place.map_or(self.lex.query_tables.len(), |i| i + 1);
        self.lex.query_tables.splice(place..place, new);
        if view.algorithm != ViewAlgorithm::Temptable && self.lex.is_mergeable(expression) && !view.is_system_view {
            let (lock_type, action) = (self.lex[table].lock_type, self.lex[table].locked_row_action);
            for t in self.lex[first].table_list.clone() {
                self.lex.set_lock_for_table(t, lock_type, action);
            }
        }
        for context in &mut self.lex.contexts[first_context..] {
            context.view_error_handler_arg = Some(table);
        }
        if let Some(outer) = self.lex[table].query_block {
            if self.lex[outer].nest_level >= MAX_SELECT_NESTING {
                return Err(self.thd.my_error(ER_TOO_HIGH_LEVEL_OF_NESTING_FOR_SELECT, &[]));
            }
            self.lex[outer].derived_table_count += 1;
            self.lex.include_down(expression, outer);
        }
        debug_assert!(self.lex.query_blocks.len() > first_block);
        self.lex[expression].explain_marker = ParsingContext::Derived;
        self.lex[expression].derived_table = Some(table);
        let t = &mut self.lex[table];
        t.is_view = true;
        t.derived = Some(expression);
        t.view = Some(Box::new(view));
        Ok(())
    }

    /// The query as if it were a statement of its own.
    fn contextualize_alone(&mut self, select: PtSelectStmt) -> Result<QueryExpressionId, Reported> {
        let depth = self.lex.context_stack.len();
        self.lex.push_context(None);
        let block = self.new_query(None);
        let result = block.and_then(|block: QueryBlockId| {
            let mut pc = ParseContext::new(block);
            self.contextualize_query(&mut pc, select.qe)?;
            self.finalize_query_expression(&mut pc)?;
            Ok(self.lex[block].master.expect("it is part of a query"))
        });
        self.lex.context_stack.truncate(depth);
        result
    }
}

impl Lex {
    /// `Query_expression::is_mergeable`
    pub fn is_mergeable(&self, expression: QueryExpressionId) -> bool {
        let select = &self[self[expression].query_blocks[0]];
        self.is_simple(expression)
            && !select.is_grouped()
            && select.having_cond.is_none()
            && !select.is_distinct()
            && select.has_tables()
            && !select.has_limit()
            && select.windows.is_empty()
    }
}

/// `View_error_handler`: what is wrong in a view is told as this error, without the names in it.
pub struct ViewErrorHandler(SqlCondition);

impl ViewErrorHandler {
    /// For what stands in the query of `view`; the topmost view is told.
    pub fn new(thd: &Thd, lex: &Lex, view: TableId) -> Box<ViewErrorHandler> {
        let top = &lex[lex.top_table(view)];
        let args = [(&top.db[..]).into(), (&top.table_name[..]).into()];
        let text = session::message(ER_VIEW_INVALID, thd.message_language, &args);
        Box::new(ViewErrorHandler(SqlCondition::new(
            ER_VIEW_INVALID,
            Severity::Error,
            text,
        )))
    }
}

impl InternalErrorHandler for ViewErrorHandler {
    fn handle_condition(&mut self, condition: &mut SqlCondition) -> bool {
        if matches!(
            condition.mysql_errno,
            ER_BAD_FIELD_ERROR
                | ER_SP_DOES_NOT_EXIST
                | ER_PROCACCESS_DENIED_ERROR
                | ER_COLUMNACCESS_DENIED_ERROR
                | ER_TABLEACCESS_DENIED_ERROR
                | ER_NO_SUCH_TABLE
        ) {
            *condition = self.0.clone();
        }
        false
    }
    fn as_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}
