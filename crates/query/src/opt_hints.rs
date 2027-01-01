// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/opt_hints.h, sql/opt_hints.cc, sql/parse_tree_hints.cc.

//! Optimizer hints: `/*+ ... */` behind SELECT, INSERT, REPLACE, UPDATE and DELETE. They belong to the statement, a query block, a table or a
//! key, and a lower level that says nothing asks the level above it.

use crate::optimizer_switch::*;
use crate::sql_base::same_name;
use crate::sql_lex::Lex;
use crate::sql_optimizer::Optimizer;
use crate::Resolver;
use errors::*;
use item::{Printer, QT_NORMALIZED_FORMAT, QueryBlockId, TableId, TableMap};
pub use parser::OptHints;
use parser::{HintParamTable, HintValue, PtHint, PtHintList, SUBQ_MATERIALIZATION};
use session::query_options::SELECT_STRAIGHT_JOIN;
use session::security_ctx::append_identifier_with_backtick;
use session::set_var::{SetValue, SystemVariableRef, VarType, set_variable};
use session::Value;
use session::system_variables::find_sys_var;
use session::{InternalErrorHandler, Reported, Severity, SqlCondition, Sqlcom, Thd};

/// `opt_hint_info[].hint_name`
fn hint_name(hint: OptHints) -> &'static str {
    match hint {
        OptHints::Bka => "BKA",
        OptHints::Bnl => "BNL",
        OptHints::Icp => "ICP",
        OptHints::Mrr => "MRR",
        OptHints::NoRange => "NO_RANGE_OPTIMIZATION",
        OptHints::MaxExecTime => "MAX_EXECUTION_TIME",
        OptHints::QbName => "QB_NAME",
        OptHints::Semijoin => "SEMIJOIN",
        OptHints::Subquery => "SUBQUERY",
        OptHints::DerivedMerge => "MERGE",
        OptHints::JoinPrefix => "JOIN_PREFIX",
        OptHints::JoinSuffix => "JOIN_SUFFIX",
        OptHints::JoinOrder => "JOIN_ORDER",
        OptHints::JoinFixedOrder => "JOIN_FIXED_ORDER",
        OptHints::IndexMerge => "INDEX_MERGE",
        OptHints::ResourceGroup => "RESOURCE_GROUP",
        OptHints::SkipScan => "SKIP_SCAN",
        OptHints::HashJoin => "HASH_JOIN",
        OptHints::Index => "INDEX",
        OptHints::JoinIndex => "JOIN_INDEX",
        OptHints::GroupIndex => "GROUP_INDEX",
        OptHints::OrderIndex => "ORDER_INDEX",
        OptHints::DerivedConditionPushdown => "DERIVED_CONDITION_PUSHDOWN",
        OptHints::Max => "",
    }
}

/// In the order of their numbers, in which they are printed.
const ALL_HINTS: [OptHints; 23] = {
    use OptHints::*;
    [
        Bka,
        Bnl,
        Icp,
        Mrr,
        NoRange,
        MaxExecTime,
        QbName,
        Semijoin,
        Subquery,
        DerivedMerge,
        JoinPrefix,
        JoinSuffix,
        JoinOrder,
        JoinFixedOrder,
        IndexMerge,
        ResourceGroup,
        SkipScan,
        HashJoin,
        Index,
        JoinIndex,
        GroupIndex,
        OrderIndex,
        DerivedConditionPushdown,
    ]
};

/// `opt_hint_info[].check_upper_lvl`
fn asks_upper_level(hint: OptHints) -> bool {
    use OptHints::*;
    matches!(
        hint,
        Bka | Bnl | Icp | Mrr | NoRange | DerivedMerge | HashJoin | DerivedConditionPushdown
    )
}

/// `opt_hint_info[].switch_hint`: nothing but on or off.
fn is_switch(hint: OptHints) -> bool {
    asks_upper_level(hint) || hint == OptHints::JoinFixedOrder
}

/// `is_compound_hint`: about several keys of a table together.
fn compound_index(hint: OptHints) -> Option<usize> {
    use OptHints::*;
    [IndexMerge, SkipScan, Index, JoinIndex, GroupIndex, OrderIndex]
        .iter()
        .position(|&h| h == hint)
}

/// `Opt_hints_map`, with whether the object is there.
#[derive(Clone, Copy, Debug, Default)]
struct HintMap {
    specified: u32,
    on: u32,
    resolved: bool,
}

impl HintMap {
    fn is_specified(&self, hint: OptHints) -> bool {
        self.specified >> hint as u32 & 1 != 0
    }
    fn is_on(&self, hint: OptHints) -> bool {
        self.on >> hint as u32 & 1 != 0
    }
    /// `set_switch`: `true`: it says something already.
    fn set(&mut self, on: bool, hint: OptHints, parent: Option<&HintMap>) -> bool {
        if self.is_specified(hint) || parent.is_some_and(|p| p.is_specified(hint)) {
            return true;
        }
        self.specified |= 1 << hint as u32;
        self.on |= u32::from(on) << hint as u32;
        false
    }
    /// `get_hint_state`
    fn state(self, parent: &HintMap, hint: OptHints) -> Option<bool> {
        if self.is_specified(hint) && (is_switch(hint) || self.resolved) {
            return Some(self.is_on(hint));
        }
        (asks_upper_level(hint) && parent.is_specified(hint)).then(|| parent.is_on(hint))
    }
    fn all_specified(self) -> impl Iterator<Item = OptHints> {
        ALL_HINTS.into_iter().filter(move |&h| self.is_specified(h))
    }
}

/// `Opt_hints_key`
#[derive(Clone, Debug)]
struct KeyHints {
    name: Box<[u8]>,
    map: HintMap,
}

/// `Compound_key_hint`
#[derive(Clone, Debug, Default)]
struct CompoundKeyHint {
    /// The names in `pt_hint`.
    key_list: Vec<Box<[u8]>>,
    key_map: u64,
    resolved: bool,
}

/// `Opt_hints_table`
#[derive(Clone, Debug)]
pub struct TableHints {
    name: Box<[u8]>,
    map: HintMap,
    keys: Vec<KeyHints>,
    /// `keyinfo_array`: for each key of the table its hints among `keys`.
    of_key: Vec<Option<usize>>,
    compound: [CompoundKeyHint; 6],
}

impl TableHints {
    fn is_all_resolved(&self) -> bool {
        self.map.resolved && self.keys.iter().all(|k| k.map.resolved)
    }
    /// `is_resolved(type)`
    fn is_resolved(&self, hint: OptHints) -> bool {
        self.map.resolved && compound_index(hint).is_none_or(|i| self.compound[i].resolved)
    }
    /// `is_force_index_hint`
    fn forces_index(&self, hint: OptHints) -> bool {
        self.is_resolved(hint) && self.map.is_on(hint)
    }
    /// `is_hint_conflicting`
    fn conflicts_with(&self, key: Option<&KeyHints>, hint: OptHints) -> bool {
        match key {
            None => self.map.is_specified(hint),
            Some(key) => key.map.is_specified(hint),
        }
    }
    /// INDEX is JOIN_INDEX, GROUP_INDEX and ORDER_INDEX together.
    fn has_conflict(&self, key: Option<&KeyHints>, hint: OptHints) -> bool {
        use OptHints::*;
        match hint {
            Index => [JoinIndex, GroupIndex, OrderIndex]
                .iter()
                .any(|&h| self.conflicts_with(key, h)),
            JoinIndex | GroupIndex | OrderIndex => self.conflicts_with(key, Index),
            _ => false,
        }
    }
    /// `update_index_hint_map`
    fn update_keys(&self, keys: &mut u64, available: u64, hint: OptHints) {
        if !self.is_resolved(hint) {
            return;
        }
        let named = self.compound[compound_index(hint).expect("the caller knows")].key_map;
        *keys = match (self.map.is_on(hint), named) {
            (true, 0) => *keys | available,
            (true, _) => (*keys | named) & available,
            (false, 0) => 0,
            (false, _) => *keys & !named,
        };
    }
}

/// `Opt_hints_qb`
#[derive(Clone, Debug)]
pub struct QbHints {
    select_number: u32,
    name: Option<Box<[u8]>>,
    map: HintMap,
    tables: Vec<TableHints>,
    /// `semijoin_hint`: on or off, and for which strategies.
    semijoin: Option<(bool, u32)>,
    /// `subquery_hint`
    subquery: Option<u32>,
    join_order: Vec<(OptHints, Vec<HintParamTable>)>,
    /// Bit by number in `join_order`.
    join_order_ignored: u64,
}

impl QbHints {
    fn print_name(&self) -> Box<[u8]> {
        let own = || format!("select#{:x}", self.select_number).into_bytes().into();
        self.name.clone().unwrap_or_else(own)
    }
    fn is_named(&self, name: &[u8]) -> bool {
        same_name(&self.print_name(), name)
    }
    /// `Opt_hints_qb::semijoin_enabled`
    fn semijoin_enabled(&self, thd: &Thd) -> bool {
        match (self.subquery, self.semijoin) {
            (Some(_), _) => false,
            (_, Some((true, _))) => true,
            (_, Some((false, 0))) => false,
            _ => thd.optimizer_switch(OPTIMIZER_SWITCH_SEMIJOIN),
        }
    }
}

/// `Opt_hints_global`
#[derive(Clone, Debug, Default)]
pub struct GlobalHints {
    map: HintMap,
    blocks: Vec<QbHints>,
    /// `max_exec_time`
    pub max_execution_time: Option<u64>,
    /// `sys_var_hint`
    sys_vars: Vec<SysVarHint>,
}

/// `Hint_set_var`: a variable that has another value for this statement.
#[derive(Clone, Debug)]
struct SysVarHint {
    name: &'static str,
    value: SetValue,
    /// Its value before, once it was changed.
    saved: Option<SetValue>,
}

impl SysVarHint {
    /// `print_hint_specified`
    fn print(&self) -> Vec<u8> {
        let value = match &self.value {
            SetValue::Str(text) => [b"'", &text[..], b"'"].concat(),
            SetValue::Decimal(n) | SetValue::Real(n) => n.to_string().into_bytes(),
            SetValue::Uint(n) => n.to_string().into_bytes(),
            SetValue::Int(n) => n.to_string().into_bytes(),
            SetValue::Default | SetValue::Null => b"DEFAULT".to_vec(),
        };
        [b"SET_VAR(", self.name.as_bytes(), b"=", &value, b") "].concat()
    }
}

/// `Set_var_error_handler`: an assignment that fails is a warning, or nothing when the old value comes back.
struct SetVarErrorHandler {
    ignore_all: bool,
}

impl InternalErrorHandler for SetVarErrorHandler {
    fn handle_condition(&mut self, condition: &mut SqlCondition) -> bool {
        condition.severity = Severity::Warning;
        self.ignore_all
    }
    fn as_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

impl GlobalHints {
    /// `Sys_var_hint::update_vars`
    pub fn update_vars(&mut self, thd: &mut Thd) {
        for hint in &mut self.sys_vars {
            thd.push_internal_handler(Box::new(SetVarErrorHandler { ignore_all: false }));
            let before = SystemVariableRef::new(thd, VarType::Session, hint.name.as_bytes()).map(|v| v.read(thd));
            if set_variable(thd, VarType::Session, hint.name.as_bytes(), hint.value.clone()).is_ok() {
                hint.saved = before.ok().map(|value| match value {
                    Value::Null => SetValue::Null,
                    Value::Bool(b) => SetValue::Int(b.into()),
                    Value::Int(n) => SetValue::Int(n),
                    Value::Uint(n) => SetValue::Uint(n),
                    Value::Double(n) => SetValue::Real(n),
                    Value::Str(text) => SetValue::Str(text.to_vec()),
                });
            }
            thd.pop_internal_handler();
        }
    }

    /// `Sys_var_hint::restore_vars`
    pub fn restore_vars(&mut self, thd: &mut Thd) {
        for hint in &mut self.sys_vars {
            if let Some(saved) = hint.saved.take() {
                thd.push_internal_handler(Box::new(SetVarErrorHandler { ignore_all: true }));
                let _ = set_variable(thd, VarType::Session, hint.name.as_bytes(), saved);
                thd.pop_internal_handler();
            }
        }
    }
}

fn quoted(out: &mut Vec<u8>, name: &[u8]) {
    append_identifier_with_backtick(out, name);
}

/// `append_table_name`
fn table_name(out: &mut Vec<u8>, table: &HintParamTable) {
    quoted(out, &table.table);
    if let Some(block) = table.opt_query_block.as_ref().filter(|b| !b.is_empty()) {
        out.push(b'@');
        quoted(out, block);
    }
}

/// `PT_hint::append_args`
fn append_args(out: &mut Vec<u8>, hint: &PtHint) {
    match hint {
        PtHint::QbLevel {
            hint_type, args, table_list, ..
        } => append_qb_args(out, *hint_type, *args, table_list),
        PtHint::KeyLevel { key_list, hint_type, .. } if compound_index(*hint_type).is_some() => {
            append_keys(out, key_list.iter().map(|k| &k[..]))
        }
        PtHint::MaxExecutionTime { milliseconds } => out.extend(milliseconds.to_string().bytes()),
        PtHint::QbName { qb_name } => quoted(out, qb_name),
        _ => {}
    }
}

fn append_keys<'a>(out: &mut Vec<u8>, keys: impl Iterator<Item = &'a [u8]>) {
    for (i, key) in keys.enumerate() {
        out.extend_from_slice(if i > 0 { b", " } else { b" " });
        quoted(out, key);
    }
}

fn append_qb_args(out: &mut Vec<u8>, hint: OptHints, args: u32, tables: &[HintParamTable]) {
    match hint {
        OptHints::Semijoin => {
            let names = [
                (OPTIMIZER_SWITCH_FIRSTMATCH, " FIRSTMATCH"),
                (OPTIMIZER_SWITCH_LOOSE_SCAN, " LOOSESCAN"),
                (OPTIMIZER_SWITCH_MATERIALIZATION, " MATERIALIZATION"),
                (OPTIMIZER_SWITCH_DUPSWEEDOUT, " DUPSWEEDOUT"),
            ];
            let names = names.iter().filter(|(bit, _)| u64::from(args) & bit != 0);
            let names: Vec<_> = names.map(|(_, name)| *name).collect();
            out.extend(names.join(",").bytes());
        }
        OptHints::Subquery => out.extend_from_slice(match args {
            SUBQ_MATERIALIZATION => b" MATERIALIZATION",
            _ => b" INTOEXISTS",
        }),
        _ => {
            for (i, table) in tables.iter().enumerate() {
                out.extend_from_slice(if i > 0 { b"," } else { b"" });
                table_name(out, table);
            }
        }
    }
}

/// The number, the state and the name of a hint.
fn type_of(hint: &PtHint) -> (OptHints, bool) {
    match hint {
        PtHint::QbLevel {
            hint_type, switch_on, ..
        }
        | PtHint::TableLevel {
            hint_type, switch_on, ..
        }
        | PtHint::KeyLevel {
            hint_type, switch_on, ..
        } => (*hint_type, *switch_on),
        PtHint::QbName { .. } => (OptHints::QbName, true),
        PtHint::MaxExecutionTime { .. } => (OptHints::MaxExecTime, true),
        PtHint::ResourceGroup { .. } => (OptHints::ResourceGroup, true),
        PtHint::SysVar { .. } => (OptHints::Max, true),
    }
}

impl Resolver<'_> {
    /// `PT_hint::print_warn`
    fn hint_warning(
        &mut self,
        code: u32,
        hint: &PtHint,
        block: Option<&[u8]>,
        table: Option<&[u8]>,
        key: Option<&[u8]>,
        with_args: bool,
    ) {
        let (hint_type, on) = type_of(hint);
        let mut text = if on { Vec::new() } else { b"NO_".to_vec() };
        text.extend(hint_name(hint_type).bytes());
        if code == ER_WARN_UNKNOWN_QB_NAME {
            let mut name = Vec::new();
            quoted(&mut name, block.unwrap_or_default());
            let args = [(&name[..]).into(), (&text[..]).into()];
            return self.thd.push_warning(Severity::Warning, code, &args);
        }
        text.push(b'(');
        if let Some(table) = table.filter(|t| !t.is_empty()) {
            quoted(&mut text, table);
        }
        if let Some(block) = block.filter(|b| !b.is_empty()) {
            text.push(b'@');
            quoted(&mut text, block);
        }
        if let Some(key) = key.filter(|k| !k.is_empty()) {
            text.push(b' ');
            quoted(&mut text, key);
        }
        if with_args {
            // MySQL looks at the pointers: a name that is empty is there.
            if !matches!(hint, PtHint::QbName { .. } | PtHint::MaxExecutionTime { .. }) {
                text.push(b' ');
            }
            append_args(&mut text, hint);
        }
        text.push(b')');
        self.thd.push_warning(Severity::Warning, code, &[(&text[..]).into()]);
    }

    fn global_hints(&mut self) -> &mut GlobalHints {
        let hints = self.lex.opt_hints_global.get_or_insert_default();
        hints.map.resolved = true;
        hints
    }

    /// `get_qb_hints`
    fn qb_hints(&mut self, block: QueryBlockId) -> usize {
        if let Some(at) = self.lex[block].opt_hints_qb {
            return at;
        }
        let select_number = self.lex[block].select_number;
        let blocks = &mut self.global_hints().blocks;
        blocks.push(QbHints {
            select_number,
            name: None,
            map: HintMap {
                resolved: true,
                ..Default::default()
            },
            tables: Vec::new(),
            semijoin: None,
            subquery: None,
            join_order: Vec::new(),
            join_order_ignored: 0,
        });
        let at = blocks.len() - 1;
        self.lex[block].opt_hints_qb = Some(at);
        at
    }

    /// `find_qb_hints`
    fn find_qb_hints(&mut self, own: usize, name: Option<&[u8]>, hint: &PtHint) -> Option<usize> {
        let Some(name) = name.filter(|n| !n.is_empty()) else {
            return Some(own);
        };
        if let Some(at) = self.global_hints().blocks.iter().position(|b| b.is_named(name)) {
            return Some(at);
        }
        let system_name = |b: &crate::sql_lex::QueryBlock| format!("select#{:x}", b.select_number);
        let found = (self.lex.query_blocks.iter()).position(|b| same_name(system_name(b).as_bytes(), name));
        if let Some(block) = found {
            return Some(self.qb_hints(QueryBlockId(block as u32)));
        }
        self.hint_warning(ER_WARN_UNKNOWN_QB_NAME, hint, Some(name), None, None, false);
        None
    }

    /// `get_table_hints`
    fn table_hints(&mut self, qb: usize, name: &[u8]) -> usize {
        let tables = &mut self.global_hints().blocks[qb].tables;
        if let Some(at) = tables.iter().position(|t| *t.name == *name) {
            return at;
        }
        tables.push(TableHints {
            name: name.into(),
            map: HintMap::default(),
            keys: Vec::new(),
            of_key: Vec::new(),
            compound: Default::default(),
        });
        tables.len() - 1
    }

    /// `PT_hint_list::do_contextualize`
    pub fn contextualize_hints(&mut self, block: QueryBlockId, list: &PtHintList) {
        let own = self.qb_hints(block);
        for hint in &list.hints {
            let of_views = matches!(
                type_of(hint).0,
                OptHints::MaxExecTime | OptHints::ResourceGroup | OptHints::Max
            );
            if self.lex.sql_command == Sqlcom::CreateView && of_views {
                continue;
            }
            match hint {
                PtHint::QbLevel { .. } => self.qb_level_hint(block, own, hint),
                PtHint::TableLevel { .. } => self.table_level_hint(own, hint),
                PtHint::KeyLevel { .. } => self.key_level_hint(own, hint),
                PtHint::QbName { qb_name } => {
                    let blocks = &mut self.global_hints().blocks;
                    if blocks[own].name.is_some() || blocks.iter().any(|b| b.is_named(qb_name)) {
                        self.hint_warning(ER_WARN_CONFLICTING_HINT, hint, None, None, None, true);
                    } else {
                        blocks[own].name = Some(qb_name[..].into());
                    }
                }
                PtHint::MaxExecutionTime { milliseconds } => {
                    let is_outermost = (self.lex.unit).is_some_and(|unit| self.lex[unit].query_blocks[0] == block);
                    if self.lex.sql_command != Sqlcom::Select || !is_outermost {
                        let code = ER_WARN_UNSUPPORTED_MAX_EXECUTION_TIME;
                        self.thd.push_warning(Severity::Warning, code, &[]);
                    } else if self.global_hints().map.set(true, OptHints::MaxExecTime, None) {
                        self.hint_warning(ER_WARN_CONFLICTING_HINT, hint, None, None, None, true);
                    } else {
                        self.global_hints().max_execution_time = Some(*milliseconds);
                    }
                }
                PtHint::SysVar {
                    sys_var_name,
                    sys_var_value: Some(value),
                } => self.sys_var_hint(sys_var_name, value),
                // shortcut: there are no resource groups.
                PtHint::SysVar { .. } | PtHint::ResourceGroup { .. } => {}
            }
        }
    }

    /// `PT_hint_sys_var::do_contextualize`, `Sys_var_hint::add_var`
    fn sys_var_hint(&mut self, name: &[u8], value: &HintValue) {
        let quoted_name = [b"'", name, b"'"].concat();
        let Some(var) = find_sys_var(name) else {
            let args = [(&quoted_name[..]).into(), "SET_VAR".into()];
            return self
                .thd
                .push_warning(Severity::Warning, ER_UNRESOLVED_HINT_NAME, &args);
        };
        if !var.is_hint_updateable() {
            let args = [(&quoted_name[..]).into()];
            return self
                .thd
                .push_warning(Severity::Warning, ER_NOT_HINT_UPDATABLE_VARIABLE, &args);
        }
        let value = match value {
            HintValue::Int(n) => SetValue::Uint(*n),
            HintValue::Float(text) => {
                let text = String::from_utf8_lossy(text);
                SetValue::Decimal(text.parse().unwrap_or(0.0))
            }
            HintValue::String(text) => SetValue::Str(text.to_vec()),
        };
        let hint = SysVarHint {
            name: var.name,
            value,
            saved: None,
        };
        if self.global_hints().sys_vars.iter().any(|h| h.name == var.name) {
            let text = hint.print();
            let args = [(&text[..text.len() - 1]).into()];
            return self
                .thd
                .push_warning(Severity::Warning, ER_WARN_CONFLICTING_HINT, &args);
        }
        self.global_hints().sys_vars.push(hint);
    }

    /// `PT_qb_level_hint::do_contextualize`
    fn qb_level_hint(&mut self, block: QueryBlockId, own: usize, hint: &PtHint) {
        let PtHint::QbLevel {
            qb_name,
            switch_on,
            hint_type,
            args,
            table_list,
        } = hint
        else {
            return;
        };
        let name = qb_name.as_ref().map(|n| &n[..]);
        let Some(at) = self.find_qb_hints(own, name, hint) else {
            return;
        };
        let qb = &mut self.global_hints().blocks[at];
        let on = |qb: &QbHints, hints: &[OptHints]| hints.iter().any(|&h| qb.map.is_on(h));
        use OptHints::*;
        let conflict = match hint_type {
            Semijoin => qb.subquery.is_some(),
            Subquery => qb.semijoin.is_some(),
            JoinPrefix | JoinSuffix => on(qb, &[*hint_type, JoinFixedOrder]),
            JoinOrder => on(qb, &[JoinFixedOrder]),
            JoinFixedOrder => on(qb, &[JoinPrefix, JoinSuffix, JoinOrder]),
            _ => false,
        };
        let mut is_fixed = false;
        if !conflict {
            match hint_type {
                Semijoin => _ = qb.semijoin.get_or_insert((*switch_on, *args)),
                Subquery => _ = qb.subquery.get_or_insert(*args),
                JoinPrefix | JoinSuffix | JoinOrder => qb.join_order.push((*hint_type, table_list.clone())),
                _ => is_fixed = true,
            }
        }
        let repeated = !conflict && qb.map.set(*switch_on, *hint_type, None) && *hint_type != JoinOrder;
        if is_fixed {
            self.lex[block].base_options |= SELECT_STRAIGHT_JOIN;
            self.lex[block].active_options |= SELECT_STRAIGHT_JOIN;
        }
        if conflict || repeated {
            self.hint_warning(ER_WARN_CONFLICTING_HINT, hint, name, None, None, true);
        }
    }

    /// `PT_table_level_hint::do_contextualize`
    fn table_level_hint(&mut self, own: usize, hint: &PtHint) {
        let PtHint::TableLevel {
            qb_name,
            table_list,
            switch_on,
            hint_type,
        } = hint
        else {
            return;
        };
        let name = qb_name.as_ref().map(|n| &n[..]).filter(|n| !n.is_empty());
        if table_list.is_empty() {
            let Some(at) = self.find_qb_hints(own, name, hint) else {
                return;
            };
            if self.global_hints().blocks[at].map.set(*switch_on, *hint_type, None) {
                self.hint_warning(ER_WARN_CONFLICTING_HINT, hint, name, None, None, true);
            }
            return;
        }
        for table in table_list {
            let of_table = table.opt_query_block.as_ref().map(|n| &n[..]);
            let Some(at) = self.find_qb_hints(own, name.or(of_table), hint) else {
                return;
            };
            let place = self.table_hints(at, &table.table);
            let qb = &mut self.global_hints().blocks[at];
            if qb.tables[place].map.set(*switch_on, *hint_type, Some(&qb.map)) {
                let table = Some(&table.table[..]);
                self.hint_warning(ER_WARN_CONFLICTING_HINT, hint, of_table, table, None, true);
            }
        }
    }

    /// `PT_key_level_hint::do_contextualize`
    fn key_level_hint(&mut self, own: usize, hint: &PtHint) {
        let PtHint::KeyLevel {
            table_name,
            key_list,
            switch_on,
            hint_type,
        } = hint
        else {
            return;
        };
        let (on, hint_type) = (*switch_on, *hint_type);
        let of_table = table_name.opt_query_block.as_ref().map(|n| &n[..]);
        let Some(at) = self.find_qb_hints(own, of_table, hint) else {
            return;
        };
        let place = self.table_hints(at, &table_name.table);
        let table = &mut self.global_hints().blocks[at].tables[place];
        let compound = compound_index(hint_type);
        let named = Some(&table_name.table[..]);
        if key_list.is_empty() && (table.has_conflict(None, hint_type) || table.map.set(on, hint_type, None)) {
            return self.hint_warning(ER_WARN_CONFLICTING_HINT, hint, of_table, named, None, true);
        }
        if hint_type == OptHints::IndexMerge && key_list.len() == 1 && on {
            return self.hint_warning(ER_WARN_INVALID_HINT, hint, of_table, named, None, true);
        }
        let mut keys = Vec::new();
        for name in key_list {
            let table = &mut self.global_hints().blocks[at].tables[place];
            let key = table.keys.iter().position(|k| same_name(&k.name, name));
            let key = key.unwrap_or_else(|| {
                table.keys.push(KeyHints {
                    name: name[..].into(),
                    map: HintMap::default(),
                });
                table.keys.len() - 1
            });
            let is_specified = table.map.is_specified(hint_type) || table.keys[key].map.is_specified(hint_type);
            if is_specified && compound.is_none() {
                self.hint_warning(ER_WARN_CONFLICTING_HINT, hint, of_table, named, Some(name), true);
                continue;
            }
            if is_specified || table.has_conflict(Some(&table.keys[key]), hint_type) {
                return self.hint_warning(ER_WARN_CONFLICTING_HINT, hint, of_table, named, None, true);
            }
            keys.push(key);
        }
        let table = &mut self.global_hints().blocks[at].tables[place];
        for key in keys {
            table.keys[key].map.set(on, hint_type, Some(&table.map));
        }
        if let Some(i) = compound {
            table.compound[i].key_list = key_list.iter().map(|k| k[..].into()).collect();
            table.map.set(on, hint_type, None);
        }
    }

    /// `Opt_hints_qb::adjust_table_hints`, `update_index_hint_maps`: finds the hints of a table, and what they say about its keys; `true`:
    /// index hints of the old kind count no more.
    pub(crate) fn adjust_table_hints(&mut self, block: QueryBlockId, t: TableId) -> bool {
        let Some(at) = self.lex[block].opt_hints_qb else {
            return false;
        };
        self.lex[t].opt_hints_qb = Some(at);
        let qb = &mut self.lex.opt_hints_global.as_mut().expect("it has the blocks").blocks[at];
        let alias = self.lex.table_refs[t.0 as usize].alias.clone();
        let Some(place) = qb.tables.iter().position(|h| *h.name == *alias) else {
            return false;
        };
        let hints = &mut qb.tables[place];
        hints.map.resolved = true;
        for hint in hints.map.all_specified() {
            if let Some(i) = compound_index(hint) {
                hints.compound[i].resolved = true;
            }
        }
        let share = self.tables.tables[t.0 as usize].as_ref().map(|t| t.share.clone());
        if let Some(share) = share.as_ref().filter(|_| hints.of_key.is_empty()) {
            hints.of_key = vec![None; share.keys.len()];
            for (k, hint) in hints.keys.iter_mut().enumerate() {
                let Some(j) = share.keys.iter().position(|key| same_name(key.name.as_bytes(), &hint.name)) else {
                    continue;
                };
                hint.map.resolved = true;
                hints.of_key[j] = Some(k);
                for of in hint.map.all_specified().filter_map(compound_index) {
                    hints.compound[of].key_map |= 1 << j;
                }
            }
        }
        let hints = hints.clone();
        self.lex.table_refs[t.0 as usize].opt_hints_table = Some(place);
        use OptHints::*;
        let Some(share) = share.filter(|_| {
            [Index, JoinIndex, GroupIndex, OrderIndex]
                .iter()
                .any(|&h| hints.is_resolved(h))
        }) else {
            return false;
        };
        let usable = share.keys_in_use & share.visible_indexes & self.table(t).file.keys_in_use();
        let forced = hints.forces_index(Index);
        let r = &mut self.lex[t];
        r.force_index = forced || hints.forces_index(JoinIndex);
        r.force_index_group = forced || hints.forces_index(GroupIndex);
        r.force_index_order = forced || hints.forces_index(OrderIndex);
        let any = r.force_index || r.force_index_group || r.force_index_order;
        let of = |own: OptHints| {
            let mut keys = if any { 0 } else { usable };
            hints.update_keys(&mut keys, usable, Index);
            hints.update_keys(&mut keys, usable, own);
            keys
        };
        r.keys_in_use_for_query = of(JoinIndex);
        r.keys_in_use_for_group_by = of(GroupIndex);
        r.keys_in_use_for_order_by = of(OrderIndex);
        let all = r.keys_in_use_for_query | r.keys_in_use_for_group_by | r.keys_in_use_for_order_by;
        r.covering_keys = share.keys_for_keyread & all;
        r.merge_keys = 0;
        true
    }

    /// `check_unresolved` of a block: warns of names that no table or key has.
    pub(crate) fn check_unresolved_hints(&mut self, block: QueryBlockId) {
        let Some(at) = self.lex[block].opt_hints_qb else {
            return;
        };
        let qb = &mut self.lex.opt_hints_global.as_mut().expect("it has the blocks").blocks[at];
        let block_name = qb.print_name();
        let mut warnings = Vec::new();
        let mut warn = |name: &[u8], map: HintMap| {
            for hint in map.all_specified() {
                let on = if map.is_on(hint) { "" } else { "NO_" };
                warnings.push((name.to_vec(), format!("{on}{}", hint_name(hint))));
            }
        };
        for table in &mut qb.tables {
            let mut name = Vec::new();
            quoted(&mut name, &table.name);
            name.push(b'@');
            quoted(&mut name, &block_name);
            if !table.map.resolved {
                warn(&name, table.map);
            }
            if table.is_all_resolved() {
                continue;
            }
            for key in table.keys.iter().filter(|k| !k.map.resolved) {
                let mut name = name.clone();
                name.push(b' ');
                quoted(&mut name, &key.name);
                warn(&name, key.map);
                for of in key.map.all_specified().filter_map(compound_index) {
                    table.compound[of].resolved = false;
                }
            }
        }
        for (name, hint) in warnings {
            let args = [(&name[..]).into(), (&hint[..]).into()];
            self.thd
                .push_warning(Severity::Warning, ER_UNRESOLVED_HINT_NAME, &args);
        }
    }
}

impl Lex {
    fn qb_hints_of(&self, table: TableId) -> Option<(&QbHints, Option<&TableHints>)> {
        let t = &self[table];
        let qb = &self.opt_hints_global.as_ref()?.blocks[t.opt_hints_qb?];
        Some((qb, t.opt_hints_table.map(|i| &qb.tables[i])))
    }

    /// `hint_table_state`; `switch` 0: whether a hint asks for it.
    pub(crate) fn hint_table_state(&self, thd: &Thd, table: TableId, hint: OptHints, switch: u64) -> bool {
        let state = self.qb_hints_of(table).and_then(|(qb, table)| {
            let own = table.map(|t| HintMap {
                resolved: t.is_resolved(hint),
                ..t.map
            });
            own.unwrap_or_default().state(&qb.map, hint)
        });
        state.unwrap_or_else(|| thd.optimizer_switch(switch))
    }

    /// `hint_key_state`
    pub(crate) fn hint_key_state(&self, thd: &Thd, table: TableId, key: u32, hint: OptHints, switch: u64) -> bool {
        let state = self.qb_hints_of(table).and_then(|(qb, table)| {
            let table = table?;
            let own = table.of_key.get(key as usize).copied().flatten();
            let own = own.map_or(HintMap::default(), |k| table.keys[k].map);
            let of_table = table.map.state(&qb.map, hint);
            own.state(&HintMap::default(), hint).or(of_table)
        });
        state.unwrap_or_else(|| thd.optimizer_switch(switch))
    }

    /// For `choose_ds_mrr`: whether the key may be read by sorted positions, and whether a hint asks for it.
    pub(crate) fn mrr_hints(&self, thd: &Thd, table: TableId, key: u32) -> (bool, bool) {
        let is_on = self.hint_key_state(thd, table, key, OptHints::Mrr, OPTIMIZER_SWITCH_MRR);
        let forced = self.hint_key_state(thd, table, key, OptHints::Mrr, 0)
            || self.hint_table_state(thd, table, OptHints::Bka, 0);
        (is_on, forced)
    }

    /// `compound_hint_key_enabled`
    pub(crate) fn compound_hint_key_enabled(&self, table: TableId, key: u32, hint: OptHints) -> bool {
        let Some((_, Some(hints))) = self.qb_hints_of(table).filter(|h| h.1.is_some_and(|t| t.is_resolved(hint))) else {
            return true;
        };
        let (on, keys) = (
            hints.map.is_on(hint),
            hints.compound[compound_index(hint).expect("it is one")].key_map,
        );
        on == (keys == 0 || keys >> key & 1 != 0)
    }

    /// `idx_merge_hint_state`: whether an index merge is wanted, and if so, whether any will do.
    pub(crate) fn index_merge_hint(&self, thd: &Thd, table: TableId) -> (bool, bool) {
        let forced = self.hint_table_state(thd, table, OptHints::IndexMerge, 0);
        let any = || {
            let hints = self.qb_hints_of(table).and_then(|h| h.1);
            hints.is_some_and(|t| t.compound[0].key_map == 0)
        };
        (forced, forced && any())
    }

    fn hints_of_block(&self, block: QueryBlockId) -> Option<&QbHints> {
        Some(&self.opt_hints_global.as_ref()?.blocks[self[block].opt_hints_qb?])
    }

    /// `Query_block::semijoin_enabled`
    pub(crate) fn semijoin_enabled(&self, thd: &Thd, block: QueryBlockId) -> bool {
        match self.hints_of_block(block) {
            Some(hints) => hints.semijoin_enabled(thd),
            None => thd.optimizer_switch(OPTIMIZER_SWITCH_SEMIJOIN),
        }
    }

    /// `Opt_hints_qb::subquery_strategy`: `SUBQ_EXISTS` or `SUBQ_MATERIALIZATION` if a hint names one.
    pub(crate) fn subquery_hint(&self, block: QueryBlockId) -> Option<u32> {
        self.hints_of_block(block)?.subquery
    }

    /// `Opt_hints_qb::sj_enabled_strategies`, of the block that the table was written in.
    pub(crate) fn sj_enabled_strategies(&self, table: TableId, switches: u64) -> u64 {
        match self.qb_hints_of(table).and_then(|h| h.0.semijoin) {
            Some((true, 0)) | None => switches,
            Some((true, strategies)) => strategies.into(),
            Some((false, strategies)) => !u64::from(strategies) & switches,
        }
    }

    /// `Query_block::print_hints`
    pub(crate) fn print_hints(&self, p: &mut Printer, block: QueryBlockId) {
        let Some(all) = &self.opt_hints_global else {
            return;
        };
        let mut out = Vec::new();
        if let Some(name) = self.hints_of_block(block).and_then(|h| h.name.as_ref()) {
            out.extend_from_slice(b"QB_NAME(");
            quoted(&mut out, name);
            out.extend_from_slice(b") ");
        }
        let number = self[block].select_number;
        if number == 1 || number == 2 && self.sql_command == Sqlcom::ShowCreate {
            all.print(&mut out, p.has(QT_NORMALIZED_FORMAT));
        }
        if !out.is_empty() {
            p.text("/*+ ");
            p.out.extend(out);
            p.text("*/ ");
        }
    }
}

/// `Opt_hints::print`, of one object.
fn print_map(out: &mut Vec<u8>, map: HintMap, hint: OptHints, name: &[u8], args: impl FnOnce(&mut Vec<u8>)) {
    if !map.is_on(hint) {
        out.extend_from_slice(b"NO_");
    }
    out.extend(hint_name(hint).bytes());
    out.push(b'(');
    out.extend(name);
    args(out);
    out.extend_from_slice(b") ");
}

impl GlobalHints {
    fn print(&self, out: &mut Vec<u8>, normalized: bool) {
        use OptHints::*;
        if let Some(time) = self.max_execution_time {
            print_map(out, self.map, MaxExecTime, b"", |out| {
                out.extend(time.to_string().bytes());
            });
        }
        for hint in self.sys_vars.iter().filter(|h| h.saved.is_some()) {
            out.extend(hint.print());
        }
        for qb in &self.blocks {
            let mut name = vec![b'@'];
            quoted(&mut name, &qb.print_name());
            let irregular = [JoinPrefix, JoinSuffix, JoinOrder];
            for hint in qb.map.all_specified().filter(|h| !irregular.contains(h)) {
                print_map(out, qb.map, hint, &name, |out| match hint {
                    Semijoin => append_qb_args(out, hint, qb.semijoin.map_or(0, |s| s.1), &[]),
                    Subquery => append_qb_args(out, hint, qb.subquery.unwrap_or(0), &[]),
                    _ => {}
                });
            }
            for (i, (hint, tables)) in qb.join_order.iter().enumerate() {
                if qb.join_order_ignored >> i & 1 != 0 {
                    continue;
                }
                out.extend(hint_name(*hint).bytes());
                out.push(b'(');
                out.extend(&name);
                out.push(b' ');
                append_qb_args(out, *hint, 0, tables);
                out.extend_from_slice(b") ");
            }
            for table in &qb.tables {
                let mut of_table = Vec::new();
                quoted(&mut of_table, &table.name);
                of_table.extend(&name);
                for hint in table.map.all_specified() {
                    if table.is_resolved(hint) || normalized {
                        print_map(out, table.map, hint, &of_table, |out| {
                            if let Some(i) = compound_index(hint) {
                                append_keys(out, table.compound[i].key_list.iter().map(|k| &k[..]));
                            }
                        });
                    }
                }
                for key in table.keys.iter().filter(|k| k.map.resolved || normalized) {
                    let mut name = of_table.clone();
                    name.push(b' ');
                    quoted(&mut name, &key.name);
                    for hint in key.map.all_specified().filter(|&h| compound_index(h).is_none()) {
                        print_map(out, key.map, hint, &name, |_| {});
                    }
                }
            }
        }
    }
}

impl Optimizer<'_, '_> {
    /// `compare_table_name`: whether the hint means this table.
    fn is_hinted_table(&self, hint: &HintParamTable, tab: usize) -> bool {
        let table = self.j.tabs[tab].table();
        let of_hint = hint.opt_query_block.as_ref().filter(|b| !b.is_empty());
        let of_table = self.r.lex.qb_hints_of(table).and_then(|h| h.0.name.clone());
        if let Some((a, b)) = of_hint.zip(of_table)
            && !same_name(a, &b)
        {
            return false;
        }
        same_name(&hint.table, &self.r.lex[table].alias)
    }

    /// `Opt_hints_qb::apply_join_order_hints`: the tables that a hint puts first become ones that the others depend on.
    pub(crate) fn apply_join_order_hints(&mut self) -> Result<(), Reported> {
        let Some(at) = self.r.lex[self.block].opt_hints_qb else {
            return Ok(());
        };
        let hints = self.r.lex.opt_hints_global.as_ref().expect("it has the blocks");
        for (i, (hint, tables)) in hints.blocks[at].join_order.clone().into_iter().enumerate() {
            let before: Vec<TableMap> = self.j.tabs.iter().map(|t| t.dependent).collect();
            if !self.set_join_hint_deps(hint, &tables) {
                for (tab, dependent) in self.j.tabs.iter_mut().zip(before) {
                    tab.dependent = dependent;
                }
                let hints = self.r.lex.opt_hints_global.as_mut().expect("it has the blocks");
                hints.blocks[at].join_order_ignored |= 1 << i;
            }
        }
        Ok(())
    }

    /// `update_nested_join_deps`: of an outer join all tables depend on what one of them does.
    fn update_nested_join_deps(&mut self, hinted: usize, map: TableMap) {
        let own = self.r.lex[self.j.tabs[hinted].table()].embedding;
        if own.is_none() {
            return;
        }
        let nests = self.j.tabs[hinted].embedding_map;
        for tab in 0..self.j.tables {
            let Some(nest) = self.r.lex[self.j.tabs[tab].table()].embedding else {
                continue;
            };
            let nest = self.r.lex[nest].nested_join.as_ref().expect("it is a nest");
            if nests & nest.nj_map != 0 {
                let used = nest.used_tables;
                self.j.tabs[tab].dependent |= map & !used;
            }
        }
    }

    /// `set_join_hint_deps`; `false`: the hint cannot be followed.
    fn set_join_hint_deps(&mut self, hint: OptHints, tables: &[HintParamTable]) -> bool {
        let mut hinted: TableMap = 0;
        for table in tables {
            let Some(tab) = (0..self.j.tables).find(|&tab| self.is_hinted_table(table, tab)) else {
                let mut name = Vec::new();
                table_name(&mut name, table);
                let args = [(&name[..]).into(), hint_name(hint).into()];
                let code = ER_UNRESOLVED_HINT_NAME;
                self.r.thd.push_warning(Severity::Warning, code, &args);
                return false;
            };
            if self.j.const_table_map & self.map_of(tab) != 0 {
                continue;
            }
            self.j.tabs[tab].dependent |= hinted;
            self.update_nested_join_deps(tab, hinted);
            hinted |= self.map_of(tab);
        }
        for tab in 0..self.j.tables {
            let is_hinted = hinted & self.map_of(tab) != 0;
            // `get_other_dep`
            let others = match hint {
                OptHints::JoinPrefix if !is_hinted => hinted,
                OptHints::JoinSuffix if is_hinted => !hinted,
                _ => 0,
            };
            self.update_nested_join_deps(tab, others);
            self.j.tabs[tab].dependent |= others;
        }
        self.propagate_dependencies();
        (0..self.j.tables).all(|tab| self.j.tabs[tab].dependent & self.map_of(tab) == 0)
    }
}
