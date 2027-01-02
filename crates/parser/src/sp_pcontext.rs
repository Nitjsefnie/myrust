// Copyright (c) 2002, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4: sql/sp_pcontext.h, sql/sp_pcontext.cc.

//! The names of a stored program by scope: variables, conditions, cursors, handlers. The scopes lie in one list and are named by their
//! place in it, since the program looks for its handlers in them when it runs.

use crate::lex_string::LexString;
use crate::parse_tree_column_attrs::PtType;
use crate::parse_tree_helpers::c_str;
use std::rc::Rc;
use strings::{CharsetInfo, my_charset_utf8mb3_general_ci};

/// `sp_condition_value`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpConditionValue {
    ErrorCode(u32),
    Sqlstate([u8; 5]),
    Warning,
    NotFound,
    Exception,
}

/// `sp_variable::enum_mode`
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpVariableMode {
    In,
    Out,
    Inout,
}

/// The type of a variable as it is declared; what `Create_field::init()` refuses (lengths, values of an `ENUM`) is not checked.
#[derive(Clone, Debug)]
pub struct SpType {
    pub type_: Box<PtType>,
    pub collation: Option<&'static CharsetInfo>,
}

/// `sp_variable`
#[derive(Clone, Debug)]
pub struct SpVariable {
    pub name: LexString,
    pub mode: SpVariableMode,
    /// Its place among all variables of the program.
    pub offset: u32,
    /// `None` while its declaration is read.
    pub type_: Option<Rc<SpType>>,
}

/// `sp_handler`
#[derive(Clone, Debug)]
pub struct SpHandler {
    /// `CONTINUE`, not `EXIT`.
    pub is_continue: bool,
    pub condition_values: Vec<SpConditionValue>,
}

/// A handler: its scope, and its place there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpHandlerId {
    pub scope: SpPcontextId,
    pub index: u32,
}

/// A scope, by its place in `SpPcontexts`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpPcontextId(pub u32);

/// `sp_pcontext`: one block, or one handler.
#[derive(Clone, Debug, Default)]
pub struct SpPcontext {
    pub level: u32,
    pub parent: Option<SpPcontextId>,
    /// `HANDLER_SCOPE`: labels outside are not seen, and the handlers around it do not see its errors.
    is_handler: bool,
    var_offset: u32,
    max_var_index: u32,
    cursor_offset: u32,
    max_cursor_index: u32,
    num_case_exprs: u32,
    /// So many of the last variables are being declared, and are not seen yet.
    pub(crate) pboundary: usize,
    pub(crate) vars: Vec<SpVariable>,
    case_expr_ids: Vec<u32>,
    conditions: Vec<(LexString, SpConditionValue)>,
    pub(crate) cursors: Vec<LexString>,
    pub(crate) handlers: Vec<SpHandler>,
    pub(crate) labels: Vec<SpLabel>,
}

/// `sp_label`
#[derive(Clone, Debug)]
pub(crate) struct SpLabel {
    /// Tells it from others without a name.
    pub id: u32,
    pub name: LexString,
    pub ip: u32,
    pub type_: SpLabelType,
    pub ctx: SpPcontextId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SpLabelType {
    Implicit,
    Begin,
    Iteration,
}

/// All scopes of a program; the first is the outermost, with the parameters.
#[derive(Clone, Debug)]
pub struct SpPcontexts {
    list: Vec<SpPcontext>,
    pub(crate) current: SpPcontextId,
}

/// `my_strnncoll(system_charset_info, ...)`
fn same(a: &[u8], b: &[u8]) -> bool {
    my_charset_utf8mb3_general_ci.strnncoll(a, b, false) == 0
}

/// `my_strcasecmp(system_charset_info, ...)`
pub(crate) fn same_label(a: &[u8], b: &[u8]) -> bool {
    my_charset_utf8mb3_general_ci.strcasecmp(c_str(a), c_str(b)) == 0
}

impl std::ops::Index<SpPcontextId> for SpPcontexts {
    type Output = SpPcontext;
    fn index(&self, id: SpPcontextId) -> &SpPcontext {
        &self.list[id.0 as usize]
    }
}

impl std::ops::IndexMut<SpPcontextId> for SpPcontexts {
    fn index_mut(&mut self, id: SpPcontextId) -> &mut SpPcontext {
        &mut self.list[id.0 as usize]
    }
}

impl std::ops::Index<SpHandlerId> for SpPcontexts {
    type Output = SpHandler;
    fn index(&self, id: SpHandlerId) -> &SpHandler {
        &self[id.scope].handlers[id.index as usize]
    }
}

impl Default for SpPcontexts {
    fn default() -> SpPcontexts {
        SpPcontexts {
            list: vec![SpPcontext::default()],
            current: SpPcontextId(0),
        }
    }
}

impl SpPcontexts {
    pub fn root(&self) -> &SpPcontext {
        &self.list[0]
    }

    /// The variables that a statement here sees, as those of one scope
    pub(crate) fn seen_from_here(&self) -> SpPcontexts {
        let mut scopes: Vec<_> = self.scopes_around(self.current).map(|(_, scope)| scope).collect();
        scopes.reverse();
        let seen = scopes.iter().flat_map(|s| &s.vars[..s.vars.len() - s.pboundary]);
        let mut all = SpPcontexts::default();
        all.top().vars = seen.cloned().collect();
        all
    }

    pub(crate) fn top(&mut self) -> &mut SpPcontext {
        let current = self.current;
        &mut self[current]
    }

    /// A scope and those around it, from the inside.
    fn scopes_around(&self, from: SpPcontextId) -> impl Iterator<Item = (SpPcontextId, &SpPcontext)> {
        let parent = |id: &SpPcontextId| self[*id].parent;
        std::iter::successors(Some(from), parent).map(|id| (id, &self[id]))
    }

    pub(crate) fn push_context(&mut self, is_handler: bool) {
        let parent = &self[self.current];
        let child = SpPcontext {
            level: parent.level + 1,
            parent: Some(self.current),
            is_handler,
            var_offset: parent.var_offset + parent.max_var_index,
            cursor_offset: parent.current_cursor_count(),
            num_case_exprs: parent.num_case_exprs,
            ..Default::default()
        };
        self.current = SpPcontextId(self.list.len() as u32);
        self.list.push(child);
    }

    pub(crate) fn pop_context(&mut self) {
        let child = &self[self.current];
        let (vars, cursors, cases) = (child.max_var_index, child.max_cursor_index(), child.num_case_exprs);
        self.current = child.parent.expect("a scope was pushed");
        let parent = self.top();
        parent.max_var_index += vars;
        parent.max_cursor_index = parent.max_cursor_index.max(cursors);
        parent.num_case_exprs = parent.num_case_exprs.max(cases);
    }

    /// `diff_handlers`, `diff_cursors`: how many (`count`) were declared between here and the scope of a label; `exclusive`: without those of
    /// the scope right below that one.
    pub(crate) fn diff(&self, to: SpPcontextId, exclusive: bool, count: impl Fn(&SpPcontext) -> usize) -> u32 {
        let mut counts: Vec<usize> = Vec::new();
        for (id, scope) in self.scopes_around(self.current) {
            if id == to {
                if exclusive {
                    counts.pop();
                }
                return counts.iter().sum::<usize>() as u32;
            }
            counts.push(count(scope));
        }
        0
    }

    /// `find_variable`
    pub(crate) fn find_variable(&self, name: &[u8]) -> Option<&SpVariable> {
        self.scopes_around(self.current).find_map(|(_, scope)| {
            let seen = scope.vars.len() - scope.pboundary;
            scope.vars[..seen].iter().rev().find(|var| same(name, &var.name))
        })
    }

    /// `find_condition`
    pub(crate) fn find_condition(&self, name: &[u8]) -> Option<SpConditionValue> {
        self.scopes_around(self.current)
            .find_map(|(_, scope)| scope.find_condition(name))
    }

    /// `find_cursor`: its place in the stack of cursors.
    pub(crate) fn find_cursor(&self, name: &[u8]) -> Option<u32> {
        self.scopes_around(self.current).find_map(|(_, scope)| {
            let place = scope.cursors.iter().rposition(|cursor| same(name, cursor))?;
            Some(scope.cursor_offset + place as u32)
        })
    }

    /// `find_label`
    pub(crate) fn find_label(&self, name: &[u8]) -> Option<&SpLabel> {
        for (_, scope) in self.scopes_around(self.current) {
            if let Some(label) = scope.labels.iter().rev().find(|label| same_label(name, &label.name)) {
                return Some(label);
            }
            if scope.is_handler {
                break;
            }
        }
        None
    }

    /// `last_label`
    pub(crate) fn last_label(&self) -> &SpLabel {
        self.scopes_around(self.current)
            .find_map(|(_, scope)| scope.labels.last())
            .expect("a label was pushed")
    }

    /// `find_handler`: the most specific one of the innermost scope that has one for the condition.
    pub fn find_handler(
        &self,
        from: SpPcontextId,
        sqlstate: &[u8; 5],
        sql_errno: u32,
        is_error: bool,
        is_warning: bool,
    ) -> Option<SpHandlerId> {
        let mut scope = from;
        loop {
            let mut found: Option<(u8, usize)> = None;
            for (index, handler) in self[scope].handlers.iter().enumerate() {
                for value in &handler.condition_values {
                    let rank = match value {
                        SpConditionValue::ErrorCode(code) if *code == sql_errno => 0,
                        SpConditionValue::Sqlstate(state) if state == sqlstate => 1,
                        SpConditionValue::Warning if sqlstate.starts_with(b"01") || is_warning => 2,
                        SpConditionValue::NotFound if sqlstate.starts_with(b"02") => 2,
                        SpConditionValue::Exception
                            if is_error && ![&b"00"[..], b"01", b"02"].contains(&&sqlstate[..2]) =>
                        {
                            2
                        }
                        _ => continue,
                    };
                    if found.is_none_or(|(best, _)| rank < best) {
                        found = Some((rank, index));
                    }
                }
            }
            if let Some((_, index)) = found {
                let index = index as u32;
                return Some(SpHandlerId { scope, index });
            }
            // What fails in a handler is not caught by the others of its block.
            while self[scope].is_handler {
                scope = self[scope].parent?;
            }
            scope = self[scope].parent?;
        }
    }

    /// `retrieve_field_definitions`: all variables by their offset.
    pub fn variables(&self) -> Vec<&SpVariable> {
        let mut all: Vec<&SpVariable> = self.list.iter().flat_map(|scope| &scope.vars).collect();
        all.sort_by_key(|var| var.offset);
        all
    }
}

impl SpPcontext {
    /// `context_var_count`
    pub fn context_var_count(&self) -> u32 {
        self.vars.len() as u32
    }

    /// `find_variable(i)`: of this scope.
    pub fn variable(&self, i: usize) -> &SpVariable {
        &self.vars[i]
    }

    /// `max_var_index`
    pub fn max_var_index(&self) -> u32 {
        self.max_var_index
    }

    fn current_cursor_count(&self) -> u32 {
        self.cursor_offset + self.cursors.len() as u32
    }

    /// `max_cursor_index`
    pub fn max_cursor_index(&self) -> u32 {
        self.max_cursor_index + self.cursors.len() as u32
    }

    /// `get_num_case_exprs`
    pub fn num_case_exprs(&self) -> u32 {
        self.num_case_exprs
    }

    /// `find_variable(name, true)`
    pub(crate) fn has_variable(&self, name: &[u8]) -> bool {
        self.vars.iter().any(|var| same(name, &var.name))
    }

    pub(crate) fn add_variable(&mut self, name: &LexString, mode: SpVariableMode, type_: Option<Rc<SpType>>) {
        self.vars.push(SpVariable {
            name: name.clone(),
            mode,
            offset: self.var_offset + self.vars.len() as u32,
            type_,
        });
        self.max_var_index += 1;
    }

    pub(crate) fn find_condition(&self, name: &[u8]) -> Option<SpConditionValue> {
        let found = self.conditions.iter().rev().find(|(known, _)| same(name, known));
        found.map(|(_, value)| *value)
    }

    pub(crate) fn add_condition(&mut self, name: LexString, value: SpConditionValue) {
        self.conditions.push((name, value));
    }

    pub(crate) fn has_cursor(&self, name: &[u8]) -> bool {
        self.cursors.iter().any(|cursor| same(name, cursor))
    }

    /// `add_cursor`: gives its place in the stack of cursors.
    pub(crate) fn add_cursor(&mut self, name: LexString) -> u32 {
        let place = self.current_cursor_count();
        if self.cursors.len() as u32 == self.max_cursor_index {
            self.max_cursor_index += 1;
        }
        self.cursors.push(name);
        place
    }

    pub(crate) fn push_case_expr_id(&mut self) -> u32 {
        self.case_expr_ids.push(self.num_case_exprs);
        self.num_case_exprs += 1;
        self.num_case_exprs - 1
    }

    pub(crate) fn pop_case_expr_id(&mut self) {
        self.case_expr_ids.pop();
    }

    pub(crate) fn current_case_expr_id(&self) -> u32 {
        *self.case_expr_ids.last().expect("a CASE is being read")
    }
}
