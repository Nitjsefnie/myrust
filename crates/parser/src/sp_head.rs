// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4: sql/sp_head.h, sql/sp_head.cc (sp_parser_data), the actions of sql/sql_yacc.yy for stored programs,
// sql/sp.cc (sp_start_parsing, sp_finish_parsing, sp_get_flags_for_command).

//! A stored program while it is parsed: its instructions, where they jump to, and what its statements do.

use crate::error::{ErrorArg, Message, Reported};
use crate::lex_string::LexString;
use crate::lex_user::LexUser;
use crate::parse_location::{Pos, SymbolLocation};
use crate::parse_tree_column_attrs::{BINCMP_FLAG, FieldTypes, PtType};
use crate::parse_tree_ddl::{TableType, merge_charset_and_collation};
use crate::parse_tree_helpers::{c_str, expr};
use crate::parse_tree_items::{Expr, PtExprKind, VarType};
use crate::parse_tree_nodes::PtSelectStmt;
use crate::parse_tree_server::HandlerStatement;
use crate::parse_tree_set::{OptionValueKind, PtOptionValue, PtSet, PtStartOptionValueList};
use crate::parse_tree_show::PtShow;
use crate::parse_tree_sp::*;
use crate::reported;
use crate::sp_name::sp_check_name;
use crate::sp_pcontext::*;
use crate::sql_parse::Parser;
use crate::statement::Statement;
use errors::*;
use std::rc::Rc;
use strings::CharsetInfo;

type Result<T> = std::result::Result<T, Reported>;

/// What a part of a statement in a stored program needs to be parsed on its own: the names of variables and of rows of a trigger
#[derive(Clone, Debug)]
pub struct SpNames {
    contexts: SpPcontexts,
    trigger: Option<(TriggerEvent, bool)>,
}

/// `sp_head`, as far as the parser needs it.
pub(crate) struct SpHead {
    type_: EnumSpType,
    /// The event of a trigger, and whether it comes before it.
    trigger: Option<(TriggerEvent, bool)>,
    pub flags: u32,
    pub contexts: SpPcontexts,
    instructions: Vec<SpInstr>,
    /// `sp_parser_data::m_backpatch`: instructions that jump to where a label (its number) will be resolved.
    backpatch: Vec<(u32, usize)>,
    /// `m_cont_backpatch`: those whose `cont_dest` is open, with the level they were made at.
    cont_backpatch: Vec<(u32, usize)>,
    cont_level: u32,
    labels: u32,
    body_start: u32,
    /// Of the statement around the body, which must not go to those in it.
    pub definer: Option<Box<LexUser>>,
    pub chistics: Box<SpChistics>,
}

impl SpHead {
    pub(crate) fn new(type_: EnumSpType, definer: Option<Box<LexUser>>) -> SpHead {
        SpHead {
            type_,
            trigger: None,
            flags: 0,
            contexts: SpPcontexts::default(),
            instructions: Vec::new(),
            backpatch: Vec::new(),
            cont_backpatch: Vec::new(),
            cont_level: 0,
            labels: 0,
            body_start: 0,
            definer,
            chistics: Box::new(SpChistics {
                language: Some("SQL".into()),
                ..Default::default()
            }),
        }
    }

    pub(crate) fn of_trigger(definer: Option<Box<LexUser>>, event: TriggerEvent, is_before: bool) -> SpHead {
        SpHead {
            trigger: Some((event, is_before)),
            ..SpHead::new(EnumSpType::Trigger, definer)
        }
    }

    pub(crate) fn of_names(names: &SpNames) -> SpHead {
        SpHead {
            trigger: names.trigger,
            contexts: names.contexts.clone(),
            ..SpHead::new(EnumSpType::Procedure, None)
        }
    }

    pub(crate) fn names(&self) -> SpNames {
        SpNames {
            contexts: self.contexts.seen_from_here(),
            trigger: self.trigger,
        }
    }

    /// `is_sql`
    fn is_sql(&self) -> bool {
        let language = self.chistics.language.as_ref();
        language.is_none_or(|language| language.eq_ignore_ascii_case(b"SQL"))
    }

    /// `add_instr`: gives its number.
    pub(crate) fn add_instr(&mut self, kind: SpInstrKind) -> usize {
        self.instructions.push(SpInstr {
            ctx: self.contexts.current,
            kind,
        });
        self.instructions.len() - 1
    }

    fn ip(&self) -> u32 {
        self.instructions.len() as u32
    }

    /// `sp_pcontext::push_label`
    fn push_label(&mut self, name: LexString, type_: SpLabelType, ip: u32) {
        self.labels += 1;
        let (id, ctx) = (self.labels, self.contexts.current);
        let label = SpLabel {
            id,
            name,
            ip,
            type_,
            ctx,
        };
        self.contexts.top().labels.push(label);
    }

    fn pop_label(&mut self) -> SpLabel {
        self.contexts.top().labels.pop().expect("a label was pushed")
    }

    /// `add_backpatch_entry` for the innermost label.
    fn jump_to_last_label(&mut self, instr: usize) {
        self.backpatch.push((self.contexts.last_label().id, instr));
    }

    /// `do_backpatch`: what jumps to the label jumps here.
    fn do_backpatch(&mut self, label: u32) {
        let to = self.ip();
        for &(_, instr) in self.backpatch.iter().filter(|(of, _)| *of == label) {
            let kind = &mut self.instructions[instr].kind;
            if let SpInstrKind::Jump { dest }
            | SpInstrKind::JumpIfNot { dest, .. }
            | SpInstrKind::JumpCaseWhen { dest, .. }
            | SpInstrKind::HpushJump { dest, .. }
            | SpInstrKind::Hreturn { dest } = kind
            {
                *dest = to;
            }
        }
    }

    /// `do_cont_backpatch`
    fn do_cont_backpatch(&mut self) {
        let to = self.ip();
        while let Some((_, instr)) = self.cont_backpatch.pop_if(|(level, _)| *level == self.cont_level) {
            let kind = &mut self.instructions[instr].kind;
            if let SpInstrKind::JumpIfNot { cont_dest, .. }
            | SpInstrKind::JumpCaseWhen { cont_dest, .. }
            | SpInstrKind::SetCaseExpr { cont_dest, .. } = kind
            {
                *cont_dest = to;
            }
        }
        self.cont_level -= 1;
    }

    fn add_cont_backpatch(&mut self, instr: usize) {
        self.cont_backpatch.push((self.cont_level, instr));
    }

    /// `is_not_allowed_in_function`
    fn check_allowed_in_function(&self, place: &str) -> Result<()> {
        match not_allowed_in_function(self.flags, place) {
            None => Ok(()),
            Some((code, None)) => Err(reported!(code)),
            Some((code, Some(what))) => Err(reported!(code, what)),
        }
    }
}

/// `is_integer_type`
fn is_integer_type(field_type: FieldTypes) -> bool {
    matches!(
        field_type,
        FieldTypes::Tiny | FieldTypes::Short | FieldTypes::Int24 | FieldTypes::Long | FieldTypes::Longlong
    )
}

/// `merge_sp_var_charset_and_collation`
pub(crate) fn check_sp_type(type_: &PtType, collation: Option<&'static CharsetInfo>) -> Result<()> {
    match (type_.charset, collation) {
        (None, Some(_)) => {
            let what = "COLLATE with no CHARACTER SET in SP parameters, RETURNS, DECLARE";
            Err(reported!(ER_NOT_SUPPORTED_YET, what))
        }
        (charset, Some(collation)) => merge_charset_and_collation(charset, collation).map(|_| ()),
        _ => Ok(()),
    }
}

/// `sqlstate`
pub(crate) fn sqlstate(text: &[u8]) -> Result<SpConditionValue> {
    let is_valid = |state: &&[u8; 5]| {
        let is_right = |c: &u8| c.is_ascii_digit() || c.is_ascii_uppercase();
        state.iter().all(is_right) && !state.starts_with(b"00")
    };
    match <&[u8; 5]>::try_from(text).ok().filter(is_valid) {
        Some(state) => Ok(SpConditionValue::Sqlstate(*state)),
        None => Err(reported!(ER_SP_BAD_SQLSTATE, c_str(text))),
    }
}

/// The body of an event, and the definer of the event.
pub(crate) type EventBody = (Option<Box<LexUser>>, SpBody);

/// The type that a function `RETURNS`.
pub(crate) fn check_function_type(type_: &PtType, collation: Option<&'static CharsetInfo>) -> Result<()> {
    check_sp_type(type_, collation)?;
    match matches!(type_.field_type, FieldTypes::String | FieldTypes::Varchar) && type_.type_flags & BINCMP_FLAG != 0 {
        true => Err(reported!(ER_NOT_SUPPORTED_YET, "return value collation")),
        false => Ok(()),
    }
}

/// The raw text of an expression, from the end of `before` on.
pub(crate) fn sp_expr(before: Pos, pos: Pos, expr: Expr) -> SpExpr {
    let query = SymbolLocation {
        start: before.raw.end,
        end: pos.raw.end,
    };
    SpExpr { expr, query }
}

impl Parser<'_> {
    /// `LEX::sphead` where the grammar has seen to it that there is one.
    pub(crate) fn sp(&mut self) -> &mut SpHead {
        self.sphead.as_mut().expect("the rule stands in a stored program only")
    }

    /// `sp_start_parsing`; `what` cannot be made within a stored program.
    pub(crate) fn sp_start_parsing(&mut self, sp: SpHead, what: &str) -> Result<()> {
        if self.sphead.is_some() {
            return Err(reported!(ER_SP_NO_RECURSIVE_CREATE, what));
        }
        self.sphead = Some(Box::new(sp));
        Ok(())
    }

    /// `sp_head::set_body_start`
    pub(crate) fn set_body_start(&mut self, begin: u32) {
        self.sp().body_start = begin;
        self.lip.body_utf8_start(begin);
    }

    /// `sp_finish_parsing` of a body in SQL.
    pub(crate) fn sp_finish_parsing(&mut self) -> SpBody {
        let end = self.lip.cpp_ptr();
        self.lip.body_utf8_append(end, end);
        let sp = self.sp();
        let (start, flags) = (sp.body_start, sp.flags);
        let program = SpProgram {
            instructions: std::mem::take(&mut sp.instructions),
            contexts: std::mem::take(&mut sp.contexts),
        };
        SpBody {
            code: SpCode::Sql(Box::new(program)),
            body: self.trim_whitespace(&self.lip.cpp_text(start, end)).into(),
            body_utf8: self.trim_whitespace(self.lip.body_utf8()).into(),
            definition_end: end,
            flags,
        }
    }

    /// `trim_whitespace(thd->charset(), ...)`
    fn trim_whitespace<'t>(&self, text: &'t [u8]) -> &'t [u8] {
        crate::lex_user::trim_whitespace(text)
    }

    /// `stored_routine_body`
    pub(crate) fn sql_routine_body(&mut self) -> Result<Box<SpBody>> {
        match self.sp().is_sql() {
            true => Ok(Box::new(self.sp_finish_parsing())),
            false => Err(self.syntax_error()),
        }
    }

    /// `stored_routine_body: AS routine_string`
    pub(crate) fn external_routine_body(&mut self, code: LexString) -> Result<Box<SpBody>> {
        if self.sp().is_sql() {
            return Err(self.syntax_error());
        }
        let body = self.convert_string(strings::my_charset_utf8mb4_0900_ai_ci, code, false)?;
        // MySQL makes the body twice, and warns each time.
        self.convert_string(strings::my_charset_utf8mb3_general_ci, body.clone(), false)?;
        let body_utf8 = self.convert_string(strings::my_charset_utf8mb3_general_ci, body.clone(), false)?;
        let program = SpProgram {
            instructions: Vec::new(),
            contexts: std::mem::take(&mut self.sp().contexts),
        };
        Ok(Box::new(SpBody {
            code: SpCode::External(Box::new(program)),
            body: body.as_bytes().into(),
            body_utf8: body_utf8.as_bytes().into(),
            definition_end: self.lip.cpp_ptr(),
            flags: self.sp().flags,
        }))
    }

    /// The end of a stored program: what `CREATE` takes from it.
    pub(crate) fn take_sp(&mut self) -> SpHead {
        *self.sphead.take().expect("the rule stands in a stored program only")
    }

    /// `sf_tail`: what a function must and must not have.
    pub(crate) fn check_function(&mut self, sp: &SpHead, name: &[u8]) -> Result<()> {
        sp.check_allowed_in_function("function")?;
        if sp.is_sql() && sp.flags & SP_HAS_RETURN == 0 {
            return Err(reported!(ER_SP_NORETURN, c_str(name)));
        }
        if self.is_native_function(name) {
            let message = Message::new(ER_NATIVE_FCT_NAME_COLLISION, vec![c_str(name).into()]);
            self.lip.push_note(message);
        }
        Ok(())
    }

    /// `trigger_tail`
    pub(crate) fn check_trigger(&self, sp: &SpHead) -> Result<()> {
        sp.check_allowed_in_function("trigger")
    }

    /// `udf_tail`
    pub(crate) fn check_udf_name(&self, name: &[u8], if_not_exists: bool) -> Result<()> {
        match (self.is_native_function(name), if_not_exists) {
            (false, _) => Ok(()),
            (_, true) => Err(reported!(
                ER_IF_NOT_EXISTS_UNSUPPORTED_UDF_NATIVE_FCT_NAME_COLLISION,
                c_str(name)
            )),
            _ => Err(reported!(ER_NATIVE_FCT_NAME_COLLISION, c_str(name))),
        }
    }

    /// `sp_fdparam`, `sp_pdparam`
    pub(crate) fn sp_param(
        &mut self,
        mode: SpVariableMode,
        name: LexString,
        type_: Box<PtType>,
        collation: Option<&'static CharsetInfo>,
    ) -> Result<()> {
        if self.sp().type_ == EnumSpType::Function {
            check_sp_type(&type_, collation)?;
        }
        sp_check_name(&name)?;
        if self.sp().contexts.top().has_variable(&name) {
            return Err(reported!(ER_SP_DUP_PARAM, c_str(&name)));
        }
        check_sp_type(&type_, collation)?;
        let type_ = Some(Rc::new(SpType { type_, collation }));
        self.sp().contexts.top().add_variable(&name, mode, type_);
        Ok(())
    }

    /// `add_imported_libraries`: `USING` once at most.
    pub(crate) fn add_chistic(&self, chistics: &mut SpChistics, pos: Pos, chistic: SpChistic) -> Result<()> {
        match chistic {
            SpChistic::Comment(comment) => chistics.comment = Some(comment),
            SpChistic::Language(language) => chistics.language = Some(language),
            SpChistic::DataAccess(access) => chistics.daccess = Some(access),
            SpChistic::Suid(is_definer) => chistics.suid = Some(is_definer),
            SpChistic::Deterministic(is) => chistics.detistic = Some(is),
            SpChistic::Using(libraries) => {
                if chistics.imported_libraries.replace(libraries).is_some() {
                    let text = "You have an error in your SQL syntax; Multiple USING clauses are not supported";
                    return Err(self.syntax_error_text(pos, text));
                }
            }
        }
        Ok(())
    }

    /// `is_native_function`
    fn is_native_function(&self, name: &[u8]) -> bool {
        (self.is_native_function)(name) || crate::sql_lex_hash::sql_keyword_or_func(name).is_some()
    }

    /// The characteristics of `CREATE`, whose language is `SQL` where none is given.
    pub(crate) fn set_chistics(&mut self, mut chistics: Box<SpChistics>) {
        chistics.language.get_or_insert_with(|| "SQL".into());
        self.sp().chistics = chistics;
    }

    /// `ALTER` and `DROP` of a stored program in one.
    pub(crate) fn no_drop_sp(&self, what: &str) -> Result<()> {
        match self.in_stored_program() {
            true => Err(reported!(ER_SP_NO_DROP_SP, what)),
            false => Ok(()),
        }
    }

    /// The names of a masking policy, which `make_cmd()` looks at.
    pub(crate) fn masking_policy_name(&mut self, name: &[u8]) {
        if let Err(error) = sp_check_name(name) {
            self.defer_error(error);
        }
    }

    /// `ev_sql_stmt`; `begin`: the end of `DO`.
    pub(crate) fn start_event_body(&mut self, begin: u32) -> Result<()> {
        if self.sphead.is_some() {
            return Err(reported!(ER_EVENT_RECURSION_FORBIDDEN));
        }
        let sp = SpHead::new(EnumSpType::Event, self.definer.take());
        self.sphead = Some(Box::new(sp));
        self.set_body_start(begin);
        Ok(())
    }

    // Declarations.

    /// `sp_decl_idents`: the variable is there, but not seen until the declaration ends.
    pub(crate) fn sp_decl_ident(&mut self, name: &LexString) -> Result<()> {
        let context = self.sp().contexts.top();
        if context.has_variable(name) {
            return Err(reported!(ER_SP_DUP_VAR, c_str(name)));
        }
        context.add_variable(name, SpVariableMode::In, None);
        context.pboundary += 1;
        Ok(())
    }

    /// `sp_decl` of `n` variables.
    pub(crate) fn sp_decl_vars(
        &mut self,
        n: usize,
        type_: Box<PtType>,
        collation: Option<&'static CharsetInfo>,
        default: SpDefault,
    ) -> Result<SpDecls> {
        check_sp_type(&type_, collation)?;
        self.raise_deferred()?;
        let type_ = Rc::new(SpType { type_, collation });
        let sp = self.sp();
        let context = sp.contexts.top();
        context.pboundary = 0;
        let first = context.vars.len() - n;
        let mut offsets = Vec::with_capacity(n);
        for var in &mut context.vars[first..] {
            var.type_ = Some(type_.clone());
            offsets.push(var.offset);
        }
        for offset in offsets {
            let value = default.as_deref().cloned();
            sp.add_instr(SpInstrKind::Set { offset, value });
        }
        Ok(SpDecls {
            vars_or_conds: true,
            ..Default::default()
        })
    }

    /// `DECLARE ... CONDITION FOR`
    pub(crate) fn sp_decl_condition(&mut self, name: LexString, value: SpConditionValue) -> Result<SpDecls> {
        let context = self.sp().contexts.top();
        if context.find_condition(&name).is_some() {
            return Err(reported!(ER_SP_DUP_COND, c_str(&name)));
        }
        context.add_condition(name, value);
        Ok(SpDecls {
            vars_or_conds: true,
            ..Default::default()
        })
    }

    /// `DECLARE ... HANDLER FOR`, before its conditions.
    pub(crate) fn begin_handler(&mut self, is_continue: bool) {
        let sp = self.sp();
        let scope = sp.contexts.current;
        let handlers = &mut sp.contexts.top().handlers;
        let index = handlers.len() as u32;
        handlers.push(SpHandler {
            is_continue,
            condition_values: Vec::new(),
        });
        sp.contexts.push_context(true);
        let handler = SpHandlerId { scope, index };
        let instr = sp.add_instr(SpInstrKind::HpushJump { dest: 0, handler });
        sp.push_label(LexString::default(), SpLabelType::Implicit, 0);
        sp.jump_to_last_label(instr);
    }

    /// `sp_hcond_element`: no two handlers of a block for one condition.
    pub(crate) fn sp_hcond_element(&mut self, value: SpConditionValue) -> Result<()> {
        let contexts = &mut self.sp().contexts;
        let block = contexts.top().parent.expect("a handler stands in a block");
        let handlers = &mut contexts[block].handlers;
        if handlers.iter().any(|handler| handler.condition_values.contains(&value)) {
            return Err(reported!(ER_SP_DUP_HANDLER));
        }
        handlers
            .last_mut()
            .expect("it was just added")
            .condition_values
            .push(value);
        Ok(())
    }

    /// The end of `DECLARE ... HANDLER`.
    pub(crate) fn end_handler(&mut self, is_continue: bool) -> SpDecls {
        let sp = self.sp();
        let after = sp.pop_label();
        let instr = sp.add_instr(SpInstrKind::Hreturn { dest: 0 });
        if !is_continue {
            // It ends the block.
            sp.jump_to_last_label(instr);
        }
        sp.do_backpatch(after.id);
        sp.contexts.pop_context();
        SpDecls {
            handlers: true,
            ..Default::default()
        }
    }

    /// `sp_hcond: ident`, `signal_value: ident`
    pub(crate) fn sp_condition(&self, name: &[u8]) -> Result<SpConditionValue> {
        let known = self.sphead.as_ref().and_then(|sp| sp.contexts.find_condition(name));
        known.ok_or_else(|| reported!(ER_SP_COND_MISMATCH, c_str(name)))
    }

    /// `signal_value: ident`
    pub(crate) fn signal_condition(&self, name: &[u8]) -> Result<SpConditionValue> {
        match self.sp_condition(name)? {
            value @ SpConditionValue::Sqlstate(_) => Ok(value),
            _ => Err(reported!(ER_SIGNAL_BAD_CONDITION_TYPE)),
        }
    }

    /// `DECLARE ... CURSOR FOR`
    pub(crate) fn sp_decl_cursor(
        &mut self,
        name: LexString,
        select: Box<PtSelectStmt>,
        query: SymbolLocation,
    ) -> Result<SpDecls> {
        self.raise_deferred()?;
        if select.has_into() {
            return Err(reported!(ER_SP_BAD_CURSOR_SELECT));
        }
        let sp = self.sp();
        if sp.contexts.top().has_cursor(&name) {
            return Err(reported!(ER_SP_DUP_CURS, c_str(&name)));
        }
        let cursor_idx = sp.contexts.top().add_cursor(name);
        sp.add_instr(SpInstrKind::Cpush {
            cursor_idx,
            select,
            query,
        });
        Ok(SpDecls {
            cursors: 1,
            ..Default::default()
        })
    }

    // Statements.

    /// `sp_head::reset_lex`: a statement within a stored program begins.
    pub(crate) fn reset_lex(&mut self) {
        self.create_json_duality_view = false;
        self.definer = None;
        self.create_view = Default::default();
        self.mi = Default::default();
        self.replica_connection = Default::default();
        self.server_options = Default::default();
        self.has_query_tables = false;
        self.stmt_start = self.lip.yylloc.raw.start;
    }

    /// The error of `make_cmd()` or `itemize()` that waited for the end of the statement or expression.
    pub(crate) fn raise_deferred(&mut self) -> Result<()> {
        self.deferred.take().map_or(Ok(()), Err)
    }

    /// `sp_proc_stmt_statement`
    pub(crate) fn sp_statement(&mut self, mut pos: Pos, statement: Box<Statement>) -> Result<()> {
        self.raise_deferred()?;
        // An empty rule at its front would count the space before it.
        pos.raw.start = self.stmt_start;
        let sp = self.sp();
        sp.flags |= sp_get_flags_for_command(&statement);
        match *statement {
            Statement::Set(set) => match *set {
                PtSet {
                    list: PtStartOptionValueList::Values(values),
                    pos,
                    set_pos,
                } => sp.set_statements(values, pos, set_pos),
                set => {
                    let query = SpQuery {
                        at: pos.raw,
                        is_set: false,
                    };
                    let statement = Box::new(Statement::Set(Box::new(set)));
                    sp.add_instr(SpInstrKind::Stmt { query, statement });
                }
            },
            statement => {
                let query = SpQuery {
                    at: pos.raw,
                    is_set: false,
                };
                let statement = Box::new(statement);
                sp.add_instr(SpInstrKind::Stmt { query, statement });
            }
        }
        Ok(())
    }

    /// `sp_proc_stmt_return`
    pub(crate) fn sp_return(&mut self, value: SpExpr) -> Result<()> {
        self.raise_deferred()?;
        let sp = self.sp();
        if sp.type_ != EnumSpType::Function {
            return Err(reported!(ER_SP_BADRETURN));
        }
        sp.flags |= SP_HAS_RETURN;
        sp.add_instr(SpInstrKind::Freturn(value));
        Ok(())
    }

    /// `sp_labeled_control`, `sp_labeled_block`
    pub(crate) fn push_label(&mut self, name: &LexString, type_: SpLabelType) -> Result<()> {
        let sp = self.sp();
        if sp.contexts.find_label(name).is_some() {
            return Err(reported!(ER_SP_LABEL_REDEFINE, c_str(name)));
        }
        let ip = sp.ip();
        sp.push_label(name.clone(), type_, ip);
        Ok(())
    }

    /// A label that nobody can name, for what jumps here.
    pub(crate) fn push_secret_label(&mut self, type_: SpLabelType) {
        let ip = self.sp().ip();
        self.sp().push_label(LexString::default(), type_, ip);
    }

    /// The end of a labelled statement: the label there, if there is one, is that at the start. Jumps out of a loop come here.
    pub(crate) fn pop_label(&mut self, at_end: Option<LexString>) -> Result<()> {
        let label = self.sp().pop_label();
        if let Some(name) = at_end
            && !same_label(&name, &label.name)
        {
            return Err(reported!(ER_SP_LABEL_MISMATCH, c_str(&name)));
        }
        if label.type_ != SpLabelType::Begin {
            self.sp().do_backpatch(label.id);
        }
        Ok(())
    }

    /// `sp_block_content`
    pub(crate) fn begin_block(&mut self) {
        self.sp().contexts.push_context(false);
    }

    pub(crate) fn end_block(&mut self, decls: SpDecls) {
        let sp = self.sp();
        let label = sp.contexts.last_label().id;
        sp.do_backpatch(label);
        if decls.handlers {
            sp.add_instr(SpInstrKind::Hpop);
        }
        if decls.cursors > 0 {
            sp.add_instr(SpInstrKind::Cpop { count: decls.cursors });
        }
        sp.contexts.pop_context();
    }

    /// `sp_proc_stmt_leave`, `sp_proc_stmt_iterate`
    pub(crate) fn leave_or_iterate(&mut self, name: &[u8], is_iterate: bool) -> Result<()> {
        let sp = self.sp();
        let label = sp.contexts.find_label(name).cloned();
        let Some(label) = label.filter(|label| label.type_ == SpLabelType::Iteration || !is_iterate) else {
            let what = if is_iterate { "ITERATE" } else { "LEAVE" };
            return Err(reported!(ER_SP_LILABEL_MISMATCH, what, c_str(name)));
        };
        // The end of a block gives back its own handlers and cursors.
        let exclusive = !is_iterate && label.type_ == SpLabelType::Begin;
        if sp.contexts.diff(label.ctx, exclusive, |scope| scope.handlers.len()) > 0 {
            sp.add_instr(SpInstrKind::Hpop);
        }
        let count = sp.contexts.diff(label.ctx, exclusive, |scope| scope.cursors.len());
        if count > 0 {
            sp.add_instr(SpInstrKind::Cpop { count });
        }
        let dest = if is_iterate { label.ip } else { 0 };
        let instr = sp.add_instr(SpInstrKind::Jump { dest });
        if !is_iterate {
            sp.backpatch.push((label.id, instr));
        }
        Ok(())
    }

    /// `sp_if`, after the condition of `IF` or `ELSEIF`.
    pub(crate) fn if_condition(&mut self, expr: SpExpr) -> Result<()> {
        self.raise_deferred()?;
        let sp = self.sp();
        let instr = sp.add_instr(SpInstrKind::JumpIfNot {
            dest: 0,
            cont_dest: 0,
            expr,
        });
        sp.push_label(LexString::default(), SpLabelType::Implicit, 0);
        sp.jump_to_last_label(instr);
        sp.add_cont_backpatch(instr);
        Ok(())
    }

    /// After the statements of `THEN`: they jump over what follows.
    pub(crate) fn if_then(&mut self) {
        let sp = self.sp();
        let instr = sp.add_instr(SpInstrKind::Jump { dest: 0 });
        let label = sp.pop_label();
        sp.do_backpatch(label.id);
        sp.push_label(LexString::default(), SpLabelType::Implicit, 0);
        sp.jump_to_last_label(instr);
    }

    /// After all of `ELSE`.
    pub(crate) fn end_else(&mut self) {
        let sp = self.sp();
        let label = sp.pop_label();
        sp.do_backpatch(label.id);
    }

    /// `new_cont_backpatch`
    pub(crate) fn new_cont_backpatch(&mut self) {
        self.sp().cont_level += 1;
    }

    pub(crate) fn do_cont_backpatch(&mut self) {
        self.sp().do_cont_backpatch();
    }

    /// `case_stmt_action_case`
    pub(crate) fn begin_case(&mut self) {
        self.new_cont_backpatch();
        self.push_secret_label(SpLabelType::Implicit);
    }

    pub(crate) fn case_expr(&mut self, expr: SpExpr) -> Result<()> {
        self.raise_deferred()?;
        let sp = self.sp();
        let id = sp.contexts.top().push_case_expr_id();
        let instr = sp.add_instr(SpInstrKind::SetCaseExpr { cont_dest: 0, id, expr });
        sp.add_cont_backpatch(instr);
        Ok(())
    }

    /// `WHEN` of either kind of `CASE`.
    pub(crate) fn case_when(&mut self, expr: SpExpr, is_simple: bool) -> Result<()> {
        self.raise_deferred()?;
        let sp = self.sp();
        let (dest, cont_dest) = (0, 0);
        let kind = match is_simple {
            true => SpInstrKind::JumpCaseWhen {
                dest,
                cont_dest,
                id: sp.contexts.top().current_case_expr_id(),
                expr,
            },
            false => SpInstrKind::JumpIfNot { dest, cont_dest, expr },
        };
        let instr = sp.add_instr(kind);
        sp.push_label(LexString::default(), SpLabelType::Implicit, 0);
        sp.jump_to_last_label(instr);
        sp.add_cont_backpatch(instr);
        Ok(())
    }

    /// `case_stmt_action_then`
    pub(crate) fn case_then(&mut self) {
        let sp = self.sp();
        let instr = sp.add_instr(SpInstrKind::Jump { dest: 0 });
        let label = sp.pop_label();
        sp.do_backpatch(label.id);
        sp.jump_to_last_label(instr);
    }

    /// `case_stmt_action_end_case`
    pub(crate) fn end_case(&mut self, is_simple: bool) {
        let sp = self.sp();
        let label = sp.pop_label();
        sp.do_backpatch(label.id);
        if is_simple {
            sp.contexts.top().pop_case_expr_id();
        }
        sp.do_cont_backpatch();
    }

    /// `else_clause_opt` without `ELSE`
    pub(crate) fn case_not_found(&mut self) {
        let code = ER_SP_CASE_NOT_FOUND;
        self.sp().add_instr(SpInstrKind::Error { code });
    }

    /// The end of `LOOP` and `WHILE`: back to the start.
    pub(crate) fn loop_back(&mut self) {
        let sp = self.sp();
        let dest = sp.contexts.last_label().ip;
        sp.add_instr(SpInstrKind::Jump { dest });
    }

    pub(crate) fn while_condition(&mut self, expr: SpExpr) -> Result<()> {
        self.raise_deferred()?;
        let sp = self.sp();
        let instr = sp.add_instr(SpInstrKind::JumpIfNot {
            dest: 0,
            cont_dest: 0,
            expr,
        });
        sp.jump_to_last_label(instr);
        sp.cont_level += 1;
        sp.add_cont_backpatch(instr);
        Ok(())
    }

    pub(crate) fn until_condition(&mut self, expr: SpExpr) -> Result<()> {
        self.raise_deferred()?;
        let sp = self.sp();
        let dest = sp.contexts.last_label().ip;
        let cont_dest = sp.ip() + 1;
        sp.add_instr(SpInstrKind::JumpIfNot { dest, cont_dest, expr });
        Ok(())
    }

    /// `find_cursor`, for a statement that needs it.
    pub(crate) fn cursor(&mut self, name: &[u8]) -> Result<u32> {
        let found = self.sp().contexts.find_cursor(name);
        found.ok_or_else(|| reported!(ER_SP_CURSOR_MISMATCH, c_str(name)))
    }

    // Variables.

    /// `sp_pcontext::find_variable` in the stored program around: its offset.
    pub(crate) fn find_sp_variable(&self, name: &[u8]) -> Option<u32> {
        let variable = self.sphead.as_ref()?.contexts.find_variable(name)?;
        Some(variable.offset)
    }

    /// `create_item_for_sp_var`, `PT_select_sp_var`: a name that can only be a variable.
    pub(crate) fn sp_variable(&self, name: &[u8]) -> Result<u32> {
        let found = self.find_sp_variable(name);
        found.ok_or_else(|| reported!(ER_SP_UNDECLARED_VAR, c_str(name)))
    }

    /// `PTI_simple_ident_ident`: a variable hides a column.
    pub(crate) fn simple_ident(&self, pos: Pos, ident: LexString) -> Expr {
        let kind = match self.find_sp_variable(&ident) {
            Some(offset) => PtExprKind::SpLocal { name: ident, offset },
            None => PtExprKind::SimpleIdentIdent { ident },
        };
        expr(pos, kind)
    }

    /// `PTI_int_splocal::do_itemize`: `LIMIT x`, `NTILE(x)`.
    pub(crate) fn int_splocal(&mut self, pos: Pos, name: LexString) -> Expr {
        let variable = self.sphead.as_ref().and_then(|sp| sp.contexts.find_variable(&name));
        let error = match variable {
            None => reported!(ER_SP_UNDECLARED_VAR, c_str(&name)),
            Some(variable) => {
                let field_type = variable.type_.as_ref().map(|t| t.type_.field_type);
                let offset = variable.offset;
                if field_type.is_none_or(is_integer_type) {
                    return expr(pos, PtExprKind::SpLocal { name, offset });
                }
                let message = Message::new(ER_SPVAR_NONINTEGER_TYPE, vec![c_str(&name).into()]);
                self.lip
                    .parse_error_at(pos.raw.start, ErrorArg::Message(Box::new(message)))
            }
        };
        self.defer_error(error);
        expr(pos, PtExprKind::SpLocal { name, offset: 0 })
    }

    // Triggers.

    fn trigger(&self) -> Option<(TriggerEvent, bool)> {
        self.sphead.as_ref()?.trigger
    }

    /// `is_any_transition_variable_prefix`: `NEW` or `OLD` in a trigger.
    pub(crate) fn is_transition_variable_prefix(&self, prefix: &[u8]) -> bool {
        self.trigger().is_some() && (same_label(prefix, b"NEW") || same_label(prefix, b"OLD"))
    }

    /// `SET NEW.x = ...`, `SET OLD.x = ...` in a trigger.
    pub(crate) fn check_transition_variable(&self, prefix: &[u8], expr_pos: Pos, has_expr: bool) -> Result<()> {
        match self.trigger() {
            _ if same_label(prefix, b"OLD") => Err(reported!(ER_TRG_CANT_CHANGE_ROW, "OLD", "")),
            _ if !has_expr => Err(self.syntax_error_at(expr_pos)),
            Some((TriggerEvent::Delete, _)) => Err(reported!(ER_TRG_NO_SUCH_ROW_IN_TRG, "NEW", "on DELETE")),
            Some((_, false)) => Err(reported!(ER_TRG_CANT_CHANGE_ROW, "NEW", "after ")),
            _ => Ok(()),
        }
    }

    /// `PTI_simple_ident_q_2d`: a column of a table, or of the row of a trigger.
    pub(crate) fn simple_ident_q(&mut self, pos: Pos, table: LexString, field: LexString) -> Expr {
        if !self.is_transition_variable_prefix(&table) {
            let kind = PtExprKind::SimpleIdentQ { db: None, table, field };
            return expr(pos, kind);
        }
        let new_row = same_label(&table, b"NEW");
        let trigger = self.trigger();
        match trigger {
            Some((TriggerEvent::Insert, _)) if !new_row => {
                self.defer_error(reported!(ER_TRG_NO_SUCH_ROW_IN_TRG, "OLD", "on INSERT"));
            }
            Some((TriggerEvent::Delete, _)) if new_row => {
                self.defer_error(reported!(ER_TRG_NO_SUCH_ROW_IN_TRG, "NEW", "on DELETE"));
            }
            _ => {}
        }
        expr(pos, PtExprKind::TriggerField { new_row, name: field })
    }
}

/// What a declaration, or all of them so far, declared.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SpDecls {
    vars_or_conds: bool,
    handlers: bool,
    cursors: u32,
}

impl SpDecls {
    /// `sp_decls: sp_decls sp_decl ';'`: variables and conditions, then cursors, then handlers.
    pub(crate) fn and(self, next: SpDecls) -> Result<SpDecls> {
        if next.vars_or_conds && (self.cursors > 0 || self.handlers) {
            return Err(reported!(ER_SP_VARCOND_AFTER_CURSHNDLR));
        }
        if next.cursors > 0 && self.handlers {
            return Err(reported!(ER_SP_CURSOR_AFTER_HANDLER));
        }
        Ok(SpDecls {
            vars_or_conds: self.vars_or_conds || next.vars_or_conds,
            handlers: self.handlers || next.handlers,
            cursors: self.cursors + next.cursors,
        })
    }
}

impl SpHead {
    /// `SET a = 1, @b = 2`: each value is an instruction of its own (`sp_create_assignment_instr`).
    fn set_statements(&mut self, values: Vec<PtOptionValue>, pos: Pos, set_pos: Pos) {
        let mut scope = VarType::Session;
        for mut option in values {
            scope = option.type_.unwrap_or(scope);
            match option.value {
                OptionValueKind::Variable {
                    opt_prefix: None,
                    ref name,
                    ref mut opt_expr,
                    expr_pos,
                    ..
                } if opt_expr.is_some()
                    && let Some(variable) = self.contexts.find_variable(name) =>
                {
                    let (offset, query) = (variable.offset, expr_pos.raw);
                    let value = opt_expr.take().map(|expr| SpExpr { expr, query });
                    self.add_instr(SpInstrKind::Set { offset, value });
                    continue;
                }
                OptionValueKind::Variable {
                    opt_prefix: Some(ref prefix),
                    ref name,
                    ref mut opt_expr,
                    expr_pos,
                    ..
                } if self.trigger.is_some() && same_label(prefix, b"NEW") => {
                    let (name, query) = (name.clone(), expr_pos.raw);
                    if let Some(expr) = opt_expr.take() {
                        let value = SpExpr { expr, query };
                        self.add_instr(SpInstrKind::SetTriggerField { name, value });
                    }
                    continue;
                }
                _ => {}
            }
            option.type_ = Some(scope);
            let at = SymbolLocation {
                start: option.delimiter_pos.raw.end,
                end: option.pos.raw.end,
            };
            let set = PtSet {
                pos,
                set_pos,
                list: PtStartOptionValueList::Values(vec![option]),
            };
            let statement = Box::new(Statement::Set(Box::new(set)));
            let query = SpQuery { at, is_set: true };
            self.add_instr(SpInstrKind::Stmt { query, statement });
        }
    }
}

/// `sp_get_flags_for_command`
fn sp_get_flags_for_command(statement: &Statement) -> u32 {
    use Statement::*;
    match statement {
        Select(select) if select.has_into() => 0,
        Select(_)
        | AnalyzeTable { .. }
        | OptimizeTable { .. }
        | LoadIndex { .. }
        | CacheIndex { .. }
        | ChecksumTable { .. }
        | CheckTable { .. }
        | RepairTable { .. } => SP_MULTI_RESULTS,
        Handler(handler) => match **handler {
            HandlerStatement::Open { .. } | HandlerStatement::Close { .. } => 0,
            _ => SP_MULTI_RESULTS,
        },
        Show(show) => match **show {
            // MySQL's list lacks these.
            PtShow::CreateMaskingPolicy { .. }
            | PtShow::CreateUser(_)
            | PtShow::Plugins
            | PtShow::Profile { .. }
            | PtShow::Profiles
            | PtShow::Triggers { .. } => 0,
            _ => SP_MULTI_RESULTS,
        },
        Explain(explain) => match &explain.explainable {
            crate::Explainable::Statement(statement) => match **statement {
                Select(ref select) if select.has_into() => 0,
                _ => SP_MULTI_RESULTS,
            },
            crate::Explainable::ForConnection { .. } => SP_MULTI_RESULTS,
        },
        Execute { .. } => SP_MULTI_RESULTS | SP_CONTAINS_DYNAMIC_SQL,
        Prepare { .. } | DeallocatePrepare { .. } => SP_CONTAINS_DYNAMIC_SQL,
        CreateTable(create) if create.table_type == TableType::Temporary => SP_HAS_TEMP_TABLE_DDL,
        DropTable {
            drop_temporary: true, ..
        } => SP_HAS_TEMP_TABLE_DDL,
        Flush { .. } => SP_HAS_SQLCOM_FLUSH,
        Reset { .. } | ResetPersist { .. } => SP_HAS_SQLCOM_RESET,
        Set(set) => match &set.list {
            crate::PtStartOptionValueList::Password(_) => SP_HAS_SET_AUTOCOMMIT_STMT,
            crate::PtStartOptionValueList::Values(values) => {
                match values.iter().any(|value| is_autocommit(&value.value)) {
                    true => SP_HAS_SET_AUTOCOMMIT_STMT,
                    false => 0,
                }
            }
            crate::PtStartOptionValueList::Transaction { .. } => 0,
        },
        CreateTable(_)
        | DropTable { .. }
        | CreateIndex(_)
        | CreateDatabase { .. }
        | CreateView(_)
        | CreateTrigger(_)
        | CreateUser(_)
        | AlterTable(_)
        | Grant(_)
        | Begin { .. }
        | RenameTable(_)
        | RenameUser(_)
        | DropIndex(_)
        | DropDatabase { .. }
        | DropUser { .. }
        | DropView { .. }
        | DropTrigger { .. }
        | TruncateTable(_)
        | Commit { .. }
        | Rollback { .. }
        | LoadTable(_)
        | LockTables(_)
        | CreateRoutine(_)
        | AlterRoutine(_)
        | AlterLibrary { .. }
        | DropRoutine { .. }
        | Event(_)
        | DropEvent { .. }
        | InstallPlugin { .. }
        | UninstallPlugin { .. }
        | AlterDatabase { .. }
        | AlterUser(_)
        | CreateServer(_)
        | AlterServer(_)
        | DropServer { .. }
        | ChangeReplicationSource { .. }
        | ChangeReplicationFilter { .. }
        | StartReplica(_)
        | StopReplica { .. }
        | AlterInstance(_)
        | CreateRole { .. }
        | DropRole { .. }
        | CreateSrs(_)
        | DropSrs { .. }
        | CreateResourceGroup { .. }
        | AlterResourceGroup { .. }
        | DropResourceGroup { .. }
        | Tablespace(_) => SP_HAS_COMMIT_OR_ROLLBACK,
        _ => 0,
    }
}

/// `eq_static_sys_var(Sys_autocommit_ptr)`
fn is_autocommit(value: &crate::OptionValueKind) -> bool {
    use crate::OptionValueKind::*;
    match value {
        ScopedSystemVariable {
            opt_prefix: None, name, ..
        }
        | Variable {
            opt_prefix: None, name, ..
        }
        | SystemVariable {
            opt_prefix: None, name, ..
        } => name.eq_ignore_ascii_case(b"autocommit"),
        _ => false,
    }
}
