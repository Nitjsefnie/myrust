// Copyright (c) 2015, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/opt_hints.h, sql/opt_hints.cc, sql/parse_tree_hints.cc (the `do_contextualize` and `append_args` of each hint).

//! The optimizer hints of a statement, `/*+ ... */`: what each of them names, whether that is there, and what the optimizer asks.

use crate::optimizer_switch::{OPTIMIZER_SWITCH_MRR, OPTIMIZER_SWITCH_SEMIJOIN, OptimizerSwitch};
use crate::sql_optimizer::Optimizer;
use crate::{Lex, Resolver, same_name, same_table_name};
use errors::*;
use item::{
    Items, Printer, QT_IGNORE_QB_NAME, QT_NORMALIZED_FORMAT, QT_ONLY_QB_NAME, QT_ORDINARY, QueryBlockId,
    QueryExpressionId, SubqueryStrategy, TableId, TableMap,
};
use parser::{
    HintParamTable, HintValue, OPTIMIZER_SWITCH_DUPSWEEDOUT, OPTIMIZER_SWITCH_FIRSTMATCH, OPTIMIZER_SWITCH_LOOSE_SCAN,
    OPTIMIZER_SWITCH_MATERIALIZATION, OptHints, PtHint, PtHintList, SUBQ_MATERIALIZATION,
};
use session::query_options::SELECT_STRAIGHT_JOIN;
use session::set_var::{SetValue, SetVar, VarType};
use session::sys_vars::Value;
use session::{InternalErrorHandler, Reported, Severity, SqlCondition, Sqlcom, Thd};

/// `opt_hint_info`: the name, whether the level above is asked too (`check_upper_lvl`), and whether it is only on or off (`switch_hint`).
const OPT_HINT_INFO: [(&str, bool, bool); 23] = [
    ("BKA", true, true),
    ("BNL", true, true),
    ("ICP", true, true),
    ("MRR", true, true),
    ("NO_RANGE_OPTIMIZATION", true, true),
    ("MAX_EXECUTION_TIME", false, false),
    ("QB_NAME", false, false),
    ("SEMIJOIN", false, false),
    ("SUBQUERY", false, false),
    ("MERGE", true, true),
    ("JOIN_PREFIX", false, false),
    ("JOIN_SUFFIX", false, false),
    ("JOIN_ORDER", false, false),
    ("JOIN_FIXED_ORDER", false, true),
    ("INDEX_MERGE", false, false),
    ("RESOURCE_GROUP", false, false),
    ("SKIP_SCAN", false, false),
    ("HASH_JOIN", true, true),
    ("INDEX", false, false),
    ("JOIN_INDEX", false, false),
    ("GROUP_INDEX", false, false),
    ("ORDER_INDEX", false, false),
    ("DERIVED_CONDITION_PUSHDOWN", true, true),
];

/// `is_compound_hint`, in the order in which `TableHints::compound` has them
const COMPOUND: [OptHints; 6] = [
    OptHints::IndexMerge,
    OptHints::SkipScan,
    OptHints::Index,
    OptHints::JoinIndex,
    OptHints::GroupIndex,
    OptHints::OrderIndex,
];
const INDEX_LEVELS: [OptHints; 3] = [OptHints::JoinIndex, OptHints::GroupIndex, OptHints::OrderIndex];

fn compound_place(hint: OptHints) -> Option<usize> {
    COMPOUND.iter().position(|&c| c == hint)
}

/// `Opt_hints_map`
#[derive(Clone, Copy, Debug, Default)]
struct HintsMap {
    on: u32,
    specified: u32,
}

impl HintsMap {
    fn is_specified(self, hint: OptHints) -> bool {
        self.specified >> hint as u32 & 1 != 0
    }
    fn is_on(self, hint: OptHints) -> bool {
        self.on >> hint as u32 & 1 != 0
    }
    /// `get_hint_state` of one level
    fn state(self, hint: OptHints) -> Option<bool> {
        self.is_specified(hint).then(|| self.is_on(hint))
    }
    /// `set_switch`: `true` if it was there before.
    fn set(&mut self, hint: OptHints, on: bool) -> bool {
        let before = self.is_specified(hint);
        if !before {
            self.specified |= 1 << hint as u32;
            self.on |= u32::from(on) << hint as u32;
        }
        before
    }
    fn hints(self) -> impl Iterator<Item = usize> {
        (0..OPT_HINT_INFO.len()).filter(move |i| self.specified >> i & 1 != 0)
    }
    /// `append_hint_type`
    fn type_name(self, hint: usize) -> String {
        let no = if self.on >> hint & 1 != 0 { "" } else { "NO_" };
        format!("{no}{}", OPT_HINT_INFO[hint].0)
    }
}

/// `Opt_hints_key`
#[derive(Debug)]
struct KeyHints {
    name: Vec<u8>,
    map: HintsMap,
    resolved: bool,
}

/// `Compound_key_hint`
#[derive(Debug, Default)]
struct CompoundKeyHint {
    hint: Option<PtHint>,
    key_map: u64,
    resolved: bool,
}

/// `Opt_hints_table`
#[derive(Debug)]
struct TableHints {
    name: Vec<u8>,
    map: HintsMap,
    keys: Vec<KeyHints>,
    /// `keyinfo_array`: by key number, the place in `keys`.
    keyinfo: Vec<Option<usize>>,
    compound: [CompoundKeyHint; 6],
    resolved: bool,
}

/// `Opt_hints_qb`
#[derive(Debug)]
struct QbHints {
    name: Option<Vec<u8>>,
    sys_name: Vec<u8>,
    map: HintsMap,
    tables: Vec<TableHints>,
    subquery: Option<PtHint>,
    semijoin: Option<PtHint>,
    join_order: Vec<PtHint>,
    /// `join_order_hints_ignored`
    join_order_ignored: u64,
}

/// `Opt_hints_global`: the hints of a statement, or of a view in it.
#[derive(Debug, Default)]
pub struct GlobalHints {
    max_execution_time: Option<u64>,
    sys_vars: Vec<HintSetVar>,
    qbs: Vec<QbHints>,
    /// `deferred_hints`: they name a query block that comes later.
    deferred: Vec<PtHint>,
}

/// `Hint_set_var`, with the value that the variable had.
#[derive(Debug)]
struct HintSetVar {
    var: SetVar,
    save_value: Option<Value>,
}

/// Of which `GlobalHints` which query block.
pub type QbHintsId = (u32, u32);

impl TableHints {
    /// `is_resolved`
    fn is_resolved(&self, hint: OptHints) -> bool {
        self.resolved && compound_place(hint).is_none_or(|i| self.compound[i].resolved)
    }
    fn compound(&self, hint: OptHints) -> &CompoundKeyHint {
        &self.compound[compound_place(hint).expect("such a hint names indexes")]
    }
    fn compound_mut(&mut self, hint: OptHints) -> &mut CompoundKeyHint {
        &mut self.compound[compound_place(hint).expect("such a hint names indexes")]
    }
    fn is_force_index_hint(&self, hint: OptHints) -> bool {
        self.compound(hint).resolved && self.map.is_on(hint)
    }

    /// `is_hint_conflicting` of the compound hint and of the table: INDEX excludes the three that say for what, and they exclude it.
    fn is_conflicting(&self, hint: OptHints, key: Option<usize>) -> bool {
        let others: &[OptHints] = match hint {
            OptHints::Index => &INDEX_LEVELS,
            _ if INDEX_LEVELS.contains(&hint) => &[OptHints::Index],
            _ => &[],
        };
        let map = key.map_or(self.map, |k| self.keys[k].map);
        others.iter().any(|&other| map.is_specified(other))
    }

    /// `update_index_hint_map`
    fn update_index_hint_map(&self, keys: &mut u64, available: u64, hint: OptHints) {
        if !self.is_resolved(hint) {
            return;
        }
        let named = self.compound(hint).key_map;
        *keys = match (self.map.is_on(hint), named) {
            (true, 0) => *keys | available,
            (true, _) => (*keys | named) & available,
            (false, 0) => 0,
            (false, _) => *keys & !named,
        };
    }
}

impl QbHints {
    /// `get_print_name`
    fn print_name(&self) -> &[u8] {
        self.name.as_ref().unwrap_or(&self.sys_name)
    }

    fn append_name(&self, p: &mut Printer) {
        p.text("@");
        p.identifier(self.print_name());
    }
}

/// `append_table_name`
fn append_table_name(p: &mut Printer, qb_name: &[u8], table: &[u8]) {
    p.identifier(table);
    if !qb_name.is_empty() {
        p.text("@");
        p.identifier(qb_name);
    }
}

fn name_of(name: &Option<parser::LexString>) -> &[u8] {
    name.as_ref().map_or(b"", |n| &n[..])
}

/// `type()`
fn hint_type(hint: &PtHint) -> OptHints {
    match hint {
        PtHint::QbLevel { hint_type, .. }
        | PtHint::TableLevel { hint_type, .. }
        | PtHint::KeyLevel { hint_type, .. } => *hint_type,
        PtHint::QbName { .. } => OptHints::QbName,
        PtHint::MaxExecutionTime { .. } => OptHints::MaxExecTime,
        PtHint::SysVar { .. } => OptHints::Max,
        PtHint::ResourceGroup { .. } => OptHints::ResourceGroup,
    }
}

fn switch_on(hint: &PtHint) -> bool {
    match hint {
        PtHint::QbLevel { switch_on, .. }
        | PtHint::TableLevel { switch_on, .. }
        | PtHint::KeyLevel { switch_on, .. } => *switch_on,
        _ => true,
    }
}

/// `append_args`
fn append_args(p: &mut Printer, hint: &PtHint) {
    match hint {
        PtHint::QbLevel {
            hint_type: OptHints::Semijoin,
            args,
            ..
        } => {
            let strategies = [
                (OPTIMIZER_SWITCH_FIRSTMATCH, " FIRSTMATCH"),
                (OPTIMIZER_SWITCH_LOOSE_SCAN, " LOOSESCAN"),
                (OPTIMIZER_SWITCH_MATERIALIZATION, " MATERIALIZATION"),
                (OPTIMIZER_SWITCH_DUPSWEEDOUT, " DUPSWEEDOUT"),
            ];
            let named = strategies.iter().filter(|s| args & s.0 != 0).map(|s| s.1);
            p.text(&named.collect::<Vec<_>>().join(","));
        }
        PtHint::QbLevel {
            hint_type: OptHints::Subquery,
            args,
            ..
        } => p.text(match *args {
            SUBQ_MATERIALIZATION => " MATERIALIZATION",
            _ => " INTOEXISTS",
        }),
        PtHint::QbLevel {
            hint_type, table_list, ..
        } if *hint_type != OptHints::JoinFixedOrder => {
            for (i, table) in table_list.iter().enumerate() {
                p.text(if i > 0 { "," } else { "" });
                append_table_name(p, name_of(&table.opt_query_block), &table.table);
            }
        }
        PtHint::KeyLevel {
            hint_type, key_list, ..
        } if compound_place(*hint_type).is_some() => {
            for (i, key) in key_list.iter().enumerate() {
                p.text(if i > 0 { ", " } else { " " });
                p.identifier(key);
            }
        }
        PtHint::QbName { qb_name: name }
        | PtHint::ResourceGroup {
            resource_group_name: name,
        } => p.identifier(name),
        PtHint::MaxExecutionTime { milliseconds } => p.text(&milliseconds.to_string()),
        _ => {}
    }
}

fn printed(thd: &Thd, f: impl FnOnce(&mut Printer)) -> Vec<u8> {
    let mut out = Vec::new();
    f(&mut Printer::new(&Items::default(), thd, &mut out, QT_ORDINARY));
    out
}

/// What `PT_hint::print_warn` is given beside the hint.
#[derive(Default)]
struct Named<'a> {
    qb_name: Option<&'a [u8]>,
    table: Option<&'a [u8]>,
    key: Option<&'a [u8]>,
}

impl Resolver<'_> {
    /// A warning about a hint; who runs a prepared statement again has had it.
    fn warn_of_hint(&mut self, code: u32, args: &[Arg]) {
        if !self.thd.is_resolved_again {
            self.thd.push_warning(Severity::Warning, code, args);
        }
    }

    /// `PT_hint::print_warn` with `ER_WARN_UNKNOWN_QB_NAME`
    fn warn_unknown_qb(&mut self, hint: &PtHint, qb_name: &[u8]) {
        let name = printed(self.thd, |p| p.identifier(qb_name));
        let what = self.hint_name(hint);
        self.warn_of_hint(ER_WARN_UNKNOWN_QB_NAME, &[(&name).into(), (&what).into()]);
    }

    fn hint_name(&self, hint: &PtHint) -> String {
        let no = if switch_on(hint) { "" } else { "NO_" };
        format!("{no}{}", OPT_HINT_INFO[hint_type(hint) as usize].0)
    }

    /// `PT_hint::print_warn`
    fn warn_hint(&mut self, code: u32, hint: &PtHint, named: Named) {
        let what = self.hint_name(hint);
        let text = printed(self.thd, |p| {
            p.text(&what);
            p.text("(");
            if let Some(table) = named.table.filter(|t| !t.is_empty()) {
                p.identifier(table);
            }
            if let Some(qb) = named.qb_name.filter(|q| !q.is_empty()) {
                p.text("@");
                p.identifier(qb);
            }
            if let Some(key) = named.key.filter(|k| !k.is_empty()) {
                p.text(" ");
                p.identifier(key);
            }
            if named.qb_name.is_some() || named.table.is_some() || named.key.is_some() {
                p.text(" ");
            }
            append_args(p, hint);
            p.text(")");
        });
        self.warn_of_hint(code, &[(&text).into()]);
    }

    fn global_hints(&mut self) -> usize {
        if self.lex.own_hints.is_none() {
            self.lex.own_hints = Some(self.lex.opt_hints.len() as u32);
            self.lex.opt_hints.push(GlobalHints::default());
        }
        self.lex.own_hints.expect("just made") as usize
    }

    /// `get_qb_hints`
    fn qb_hints(&mut self, select: QueryBlockId) -> QbHintsId {
        if let Some(id) = self.lex[select].opt_hints_qb {
            return id;
        }
        let global = self.global_hints();
        let sys_name = self.sys_qb_name(select);
        let qbs = &mut self.lex.opt_hints[global].qbs;
        qbs.push(QbHints {
            name: None,
            sys_name,
            map: HintsMap::default(),
            tables: Vec::new(),
            subquery: None,
            semijoin: None,
            join_order: Vec::new(),
            join_order_ignored: 0,
        });
        let id = (global as u32, qbs.len() as u32 - 1);
        self.lex[select].opt_hints_qb = Some(id);
        id
    }

    fn sys_qb_name(&self, select: QueryBlockId) -> Vec<u8> {
        format!("select#{:x}", self.lex[select].select_number).into_bytes()
    }

    /// `find_qb_hints`
    fn find_qb_hints(&mut self, select: QueryBlockId, qb_name: &[u8], hint: Option<&PtHint>) -> Option<QbHintsId> {
        if qb_name.is_empty() {
            return Some(self.qb_hints(select));
        }
        let global = self.global_hints();
        let qbs = &self.lex.opt_hints[global].qbs;
        if let Some(i) = qbs.iter().position(|qb| same_name(qb.print_name(), qb_name)) {
            return Some((global as u32, i as u32));
        }
        // By the name that the server gives it, as it stands in the text of a view.
        let first = self.lex.hint_first_block as usize..self.lex.query_blocks.len();
        let mut blocks = first.map(|i| QueryBlockId(i as u32));
        let found = blocks.find(|&b| same_name(&self.sys_qb_name(b), qb_name));
        if let Some(block) = found {
            return Some(self.qb_hints(block));
        }
        if let Some(hint) = hint {
            self.warn_unknown_qb(hint, qb_name);
        }
        None
    }

    fn qb(&mut self, (global, qb): QbHintsId) -> &mut QbHints {
        &mut self.lex.opt_hints[global as usize].qbs[qb as usize]
    }

    /// `get_table_hints`: the place in `tables`.
    fn table_hints(&mut self, qb: QbHintsId, name: &[u8]) -> usize {
        let tables = &mut self.qb(qb).tables;
        let found = tables.iter().position(|t| same_table_name(&t.name, name));
        found.unwrap_or_else(|| {
            tables.push(TableHints {
                name: name.to_vec(),
                map: HintsMap::default(),
                keys: Vec::new(),
                keyinfo: Vec::new(),
                compound: Default::default(),
                resolved: false,
            });
            tables.len() - 1
        })
    }

    /// `PT_hint_list::do_contextualize`
    pub fn contextualize_hints(
        &mut self,
        select: QueryBlockId,
        hints: Option<Box<PtHintList>>,
    ) -> Result<(), Reported> {
        let Some(hints) = hints else {
            return Ok(());
        };
        self.qb_hints(select);
        for hint in hints.hints {
            // `supports_view`
            let in_view = hint_type(&hint) == OptHints::Index || INDEX_LEVELS.contains(&hint_type(&hint));
            if self.lex.sql_command == Sqlcom::CreateView && !in_view {
                continue;
            }
            self.contextualize_hint(select, hint, false)?;
        }
        Ok(())
    }

    /// Those of a query inside this one were asked about when it ended.
    pub(crate) fn forget_deferred_hints(&mut self) {
        let global = self.global_hints();
        self.lex.opt_hints[global].deferred.clear();
    }

    /// `contextualize_deferred_hints`
    pub(crate) fn contextualize_deferred_hints(&mut self, select: QueryBlockId) -> Result<(), Reported> {
        let Some(global) = self.lex.own_hints else {
            return Ok(());
        };
        for hint in std::mem::take(&mut self.lex.opt_hints[global as usize].deferred) {
            self.contextualize_hint(select, hint, true)?;
        }
        Ok(())
    }

    fn contextualize_hint(&mut self, select: QueryBlockId, hint: PtHint, deferred: bool) -> Result<(), Reported> {
        match &hint {
            PtHint::QbLevel { .. } => self.contextualize_qb_level(select, hint),
            PtHint::TableLevel { .. } => self.contextualize_table_level(select, &hint),
            PtHint::KeyLevel { .. } => self.contextualize_key_level(select, hint, deferred),
            PtHint::QbName { qb_name } => {
                let id = self.qb_hints(select);
                let qbs = &self.lex.opt_hints[id.0 as usize].qbs;
                if qbs[id.1 as usize].name.is_some() || qbs.iter().any(|qb| same_name(qb.print_name(), qb_name)) {
                    self.warn_hint(ER_WARN_CONFLICTING_HINT, &hint, Named::default());
                } else {
                    self.qb(id).name = Some(qb_name.to_vec());
                }
            }
            PtHint::MaxExecutionTime { milliseconds } => {
                let is_program = self.thd.in_stored_program;
                if self.lex.sql_command != Sqlcom::Select || is_program || !self.is_outermost(select) {
                    self.warn_of_hint(ER_WARN_UNSUPPORTED_MAX_EXECUTION_TIME, &[]);
                    return Ok(());
                }
                let global = self.global_hints();
                if self.lex.opt_hints[global].max_execution_time.is_some() {
                    self.warn_hint(ER_WARN_CONFLICTING_HINT, &hint, Named::default());
                } else {
                    self.lex.max_execution_time = Some(*milliseconds);
                    self.lex.opt_hints[global].max_execution_time = Some(*milliseconds);
                }
            }
            PtHint::SysVar {
                sys_var_name,
                sys_var_value: Some(value),
            } => return self.contextualize_sys_var(sys_var_name, value),
            // The parser has warned.
            PtHint::SysVar { .. } => {}
            PtHint::ResourceGroup { resource_group_name } => {
                self.contextualize_resource_group(select, resource_group_name);
            }
        }
        Ok(())
    }

    fn is_outermost(&self, select: QueryBlockId) -> bool {
        let of = |unit: QueryExpressionId| self.lex[unit].query_blocks[0] == select;
        self.lex.unit.is_some_and(of)
    }

    /// `PT_hint_resource_group`, and the warning of `mysql_execute_command`.
    /// shortcut: a session stays in `USR_default`, the only group for sessions as long as CREATE RESOURCE GROUP is not ported.
    fn contextualize_resource_group(&mut self, select: QueryBlockId, name: &[u8]) {
        if self.thd.in_stored_program || !self.is_outermost(select) {
            let what = "Subquery or Stored procedure or Trigger";
            self.warn_of_hint(ER_WARN_UNSUPPORTED_HINT, &[what.into()]);
        } else if !same_name(name, b"USR_default") && !same_name(name, b"SYS_default") {
            self.warn_of_hint(ER_RESOURCE_GROUP_NOT_EXISTS, &[name.into()]);
        } else if !["SUPER", "RESOURCE_GROUP_ADMIN", "RESOURCE_GROUP_USER"]
            .iter()
            .any(|p| self.thd.security_ctx.has_global_grant(p))
        {
            let what = "SUPER OR RESOURCE_GROUP_ADMIN OR RESOURCE_GROUP_USER";
            self.warn_of_hint(ER_SPECIFIC_ACCESS_DENIED_ERROR, &[what.into()]);
        } else if same_name(name, b"SYS_default") {
            let why = "System resource group can't be bound with a session thread";
            let thread = psi::find_session(self.thd.shared.thread_id.into()).map_or(0, |t| t.thread_internal_id);
            self.warn_of_hint(ER_RESOURCE_GROUP_BIND_FAILED, &[name.into(), thread.into(), why.into()]);
        }
    }

    /// `PT_qb_level_hint::do_contextualize`
    fn contextualize_qb_level(&mut self, select: QueryBlockId, hint: PtHint) {
        use OptHints::*;
        let PtHint::QbLevel { qb_name, hint_type, .. } = &hint else {
            return;
        };
        let (qb_name, hint_type) = (qb_name.clone(), *hint_type);
        let Some(id) = self.find_qb_hints(select, name_of(&qb_name), Some(&hint)) else {
            return;
        };
        let qb = self.qb(id);
        let is_on = |h: OptHints| qb.map.is_on(h);
        let conflict = match hint_type {
            Semijoin => qb.subquery.is_some(),
            Subquery => qb.semijoin.is_some(),
            JoinPrefix | JoinSuffix => is_on(hint_type) || is_on(JoinFixedOrder),
            JoinOrder => is_on(JoinFixedOrder),
            _ => is_on(JoinPrefix) || is_on(JoinSuffix) || is_on(JoinOrder),
        };
        if !conflict {
            match hint_type {
                Semijoin if qb.semijoin.is_none() => qb.semijoin = Some(hint.clone()),
                Subquery if qb.subquery.is_none() => qb.subquery = Some(hint.clone()),
                JoinPrefix | JoinSuffix | JoinOrder => qb.join_order.push(hint.clone()),
                JoinFixedOrder => {
                    self.lex[select].add_base_options(SELECT_STRAIGHT_JOIN);
                }
                _ => {}
            }
        }
        // There may be several of JOIN_ORDER.
        if conflict || self.qb(id).map.set(hint_type, switch_on(&hint)) && hint_type != JoinOrder {
            let named = Named {
                qb_name: Some(name_of(&qb_name)),
                ..Default::default()
            };
            self.warn_hint(ER_WARN_CONFLICTING_HINT, &hint, named);
        }
    }

    /// `PT_table_level_hint::do_contextualize`
    fn contextualize_table_level(&mut self, select: QueryBlockId, hint: &PtHint) {
        let PtHint::TableLevel {
            qb_name,
            table_list,
            switch_on,
            hint_type,
        } = hint
        else {
            return;
        };
        let qb_name = name_of(qb_name);
        if table_list.is_empty() {
            if let Some(id) = self.find_qb_hints(select, qb_name, Some(hint))
                && self.qb(id).map.set(*hint_type, *switch_on)
            {
                let named = Named {
                    qb_name: Some(qb_name),
                    ..Default::default()
                };
                self.warn_hint(ER_WARN_CONFLICTING_HINT, hint, named);
            }
            return;
        }
        for table in table_list {
            let own = name_of(&table.opt_query_block);
            let of = if qb_name.is_empty() { own } else { qb_name };
            let Some(id) = self.find_qb_hints(select, of, Some(hint)) else {
                return;
            };
            let place = self.table_hints(id, &table.table);
            let qb = self.qb(id);
            if qb.map.is_specified(*hint_type) || qb.tables[place].map.set(*hint_type, *switch_on) {
                let named = Named {
                    qb_name: Some(own),
                    table: Some(&table.table),
                    key: None,
                };
                self.warn_hint(ER_WARN_CONFLICTING_HINT, hint, named);
            }
        }
    }

    /// `PT_key_level_hint::do_contextualize`
    fn contextualize_key_level(&mut self, select: QueryBlockId, hint: PtHint, deferred: bool) {
        let PtHint::KeyLevel {
            table_name: HintParamTable { table, opt_query_block },
            key_list,
            switch_on,
            hint_type,
        } = &hint
        else {
            return;
        };
        let (on, hint_type) = (*switch_on, *hint_type);
        let qb_name = name_of(opt_query_block);
        let Some(id) = self.find_qb_hints(select, qb_name, None) else {
            if !deferred && hint_type == OptHints::Index {
                let global = self.global_hints();
                self.lex.opt_hints[global].deferred.push(hint);
            } else {
                self.warn_unknown_qb(&hint, qb_name);
            }
            return;
        };
        let place = self.table_hints(id, table);
        let is_compound = compound_place(hint_type).is_some();
        let named = |key| Named {
            qb_name: Some(qb_name),
            table: Some(&table[..]),
            key,
        };
        let qb = self.qb(id);
        let tab = &mut qb.tables[place];
        if key_list.is_empty() && (tab.is_conflicting(hint_type, None) || tab.map.set(hint_type, on)) {
            return self.warn_hint(ER_WARN_CONFLICTING_HINT, &hint, named(None));
        }
        if hint_type == OptHints::IndexMerge && key_list.len() == 1 && on {
            return self.warn_hint(ER_WARN_INVALID_HINT, &hint, named(None));
        }
        let mut keys = Vec::new();
        for name in key_list {
            let tab = &mut self.qb(id).tables[place];
            let found = tab.keys.iter().position(|k| same_name(&k.name, name));
            let key = found.unwrap_or_else(|| {
                tab.keys.push(KeyHints {
                    name: name.to_vec(),
                    map: HintsMap::default(),
                    resolved: false,
                });
                tab.keys.len() - 1
            });
            let is_specified = tab.map.is_specified(hint_type) || tab.keys[key].map.is_specified(hint_type);
            if is_specified && !is_compound {
                self.warn_hint(ER_WARN_CONFLICTING_HINT, &hint, named(Some(name)));
                continue;
            }
            if is_specified || tab.is_conflicting(hint_type, Some(key)) {
                return self.warn_hint(ER_WARN_CONFLICTING_HINT, &hint, named(None));
            }
            keys.push(key);
        }
        let qb = self.qb(id);
        let of_qb = qb.map.is_specified(hint_type);
        let tab = &mut qb.tables[place];
        for key in keys {
            if !of_qb && !tab.map.is_specified(hint_type) {
                tab.keys[key].map.set(hint_type, on);
            }
        }
        if is_compound {
            tab.map.set(hint_type, on);
            tab.compound_mut(hint_type).hint = Some(hint);
        }
    }

    /// `PT_hint_sys_var::do_contextualize`, `Sys_var_hint::add_var`
    fn contextualize_sys_var(&mut self, name: &[u8], value: &HintValue) -> Result<(), Reported> {
        let quoted = [b"'", name, b"'"].concat();
        let Some(var) = session::find_sys_var(name) else {
            self.warn_of_hint(ER_UNRESOLVED_HINT_NAME, &[(&quoted).into(), "SET_VAR".into()]);
            return Ok(());
        };
        if !var.is_hint_updateable() {
            self.warn_of_hint(ER_NOT_HINT_UPDATABLE_VARIABLE, &[(&quoted).into()]);
            return Ok(());
        }
        let global = self.global_hints();
        let vars = &self.lex.opt_hints[global].sys_vars;
        if let Some(known) = vars.iter().find(|v| v.var.var.name == var.name) {
            // `print_hint_specified`: a number that is no integer is not told.
            let text = match value {
                HintValue::Int(v) => v.to_string().into_bytes(),
                HintValue::String(v) => [b"'", &v[..], b"'"].concat(),
                HintValue::Float(_) => Vec::new(),
            };
            let text = [b"SET_VAR(", known.var.var.name.as_bytes(), b"=", &text, b") "].concat();
            self.warn_of_hint(ER_WARN_CONFLICTING_HINT, &[(&text).into()]);
            return Ok(());
        }
        let value = match value {
            HintValue::Int(v) => i64::try_from(*v).map_or(SetValue::Uint(*v), SetValue::Int),
            HintValue::Float(v) => SetValue::Real(String::from_utf8_lossy(v).parse().unwrap_or(0.0)),
            HintValue::String(v) => SetValue::Str(v.to_vec()),
        };
        let var = SetVar::new(self.thd, VarType::Session, name, value)?;
        self.lex.opt_hints[global]
            .sys_vars
            .push(HintSetVar { var, save_value: None });
        Ok(())
    }

    /// `Opt_hints_qb::adjust_table_hints`, `Opt_hints_table::adjust_key_hints`
    pub(crate) fn adjust_table_hints(&mut self, qb_id: QbHintsId, table: TableId) {
        self.lex[table].opt_hints_qb = Some(qb_id);
        let alias = self.lex[table].alias.clone();
        let tables = &self.qb(qb_id).tables;
        let Some(place) = tables.iter().position(|t| same_table_name(&t.name, &alias)) else {
            return;
        };
        self.lex[table].opt_hints_table = Some(place as u32);
        let is_base = self.lex[table].is_base_table() && self.has_table(table);
        let share = is_base.then(|| self.table(table).share.clone());
        let tab = &mut self.qb(qb_id).tables[place];
        tab.resolved = true;
        for (hint, compound) in COMPOUND.iter().zip(&mut tab.compound) {
            compound.resolved |= tab.map.is_specified(*hint);
        }
        let Some(share) = share.filter(|_| !tab.keys.is_empty() && tab.keyinfo.is_empty()) else {
            return;
        };
        tab.keyinfo = vec![None; share.keys.len()];
        for (k, key) in tab.keys.iter_mut().enumerate() {
            let named = share
                .keys
                .iter()
                .position(|info| same_name(&key.name, info.name.as_bytes()));
            let Some(i) = named else {
                continue;
            };
            key.resolved = true;
            tab.keyinfo[i] = Some(k);
            for (hint, compound) in COMPOUND.iter().zip(&mut tab.compound) {
                compound.key_map |= u64::from(key.map.is_specified(*hint)) << i;
            }
        }
    }

    /// `Opt_hints::check_unresolved`: warns of the tables and indexes that are not there.
    pub(crate) fn check_unresolved_hints(&mut self, qb_id: QbHintsId) {
        for t in 0..self.qb(qb_id).tables.len() {
            let qb = &self.lex.opt_hints[qb_id.0 as usize].qbs[qb_id.1 as usize];
            let tab = &qb.tables[t];
            let mut unresolved = Vec::new();
            let table_name = printed(self.thd, |p| {
                p.identifier(&tab.name);
                qb.append_name(p);
            });
            if !tab.resolved {
                unresolved.push((table_name.clone(), tab.map));
            }
            for key in tab.keys.iter().filter(|k| !k.resolved) {
                let key_name = printed(self.thd, |p| p.identifier(&key.name));
                unresolved.push(([&table_name[..], b" ", &key_name].concat(), key.map));
            }
            for (i, (name, map)) in unresolved.into_iter().enumerate() {
                for hint in map.hints() {
                    let what = map.type_name(hint);
                    self.warn_of_hint(ER_UNRESOLVED_HINT_NAME, &[(&name).into(), (&what).into()]);
                    let tab = &mut self.qb(qb_id).tables[t];
                    // An index that is not there takes the whole hint away.
                    if (i > 0 || tab.resolved)
                        && let Some(c) = COMPOUND.iter().position(|&c| c as usize == hint)
                    {
                        tab.compound[c].resolved = false;
                    }
                }
            }
        }
    }

    /// `Opt_hints_table::update_index_hint_maps`; `false`: no such hint, so USE INDEX and the like count.
    pub(crate) fn update_index_hint_maps(&mut self, table: TableId) -> bool {
        let Some(hints) = self.lex.table_hints_of(table) else {
            return false;
        };
        let [join, group, order] = INDEX_LEVELS;
        if !hints.is_resolved(OptHints::Index) && !INDEX_LEVELS.iter().any(|&h| hints.is_resolved(h)) {
            return false;
        }
        let open = self.table(table);
        let usable = open.share.keys_in_use & open.share.visible_indexes & open.file.keys_in_use();
        let force = hints.is_force_index_hint(OptHints::Index);
        let [f_join, f_group, f_order] = INDEX_LEVELS.map(|h| force || hints.is_force_index_hint(h));
        let start = if f_join || f_group || f_order { 0 } else { usable };
        let of = |hint| {
            let mut keys = start;
            hints.update_index_hint_map(&mut keys, usable, OptHints::Index);
            hints.update_index_hint_map(&mut keys, usable, hint);
            keys
        };
        let (for_query, for_group, for_order) = (of(join), of(group), of(order));
        let covering = open.share.keys_for_keyread & (for_query | for_group | for_order);
        let t = &mut self.lex[table];
        (
            t.keys_in_use_for_query,
            t.keys_in_use_for_group_by,
            t.keys_in_use_for_order_by,
        ) = (for_query, for_group, for_order);
        (t.force_index, t.force_index_group, t.force_index_order) = (f_join, f_group, f_order);
        (t.covering_keys, t.merge_keys) = (covering, 0);
        true
    }

    /// `Query_block::semijoin_enabled`
    pub(crate) fn semijoin_enabled(&self, block: QueryBlockId) -> bool {
        let qb = self.lex[block].opt_hints_qb.map(|id| self.lex.qb_hints(id));
        if qb.is_some_and(|qb| qb.subquery.is_some()) {
            return false;
        }
        match qb.and_then(|qb| qb.semijoin.as_ref()) {
            Some(PtHint::QbLevel { switch_on: true, .. }) => true,
            Some(PtHint::QbLevel { args: 0, .. }) => false,
            _ => self.thd.optimizer_switch(OPTIMIZER_SWITCH_SEMIJOIN),
        }
    }

    /// `Opt_hints_qb::sj_enabled_strategies`, by the hints of the query block that `table` came from.
    pub(crate) fn sj_enabled_strategies(&self, table: TableId, switches: u64) -> u64 {
        match self.lex.qb_hints_of(table).and_then(|qb| qb.semijoin.as_ref()) {
            Some(PtHint::QbLevel {
                args, switch_on: true, ..
            }) => match args {
                0 => switches,
                _ => u64::from(*args),
            },
            Some(PtHint::QbLevel { args, .. }) => switches & !u64::from(*args),
            _ => switches,
        }
    }

    /// `Opt_hints_qb::subquery_strategy`
    pub(crate) fn hinted_subquery_strategy(&self, block: QueryBlockId) -> Option<SubqueryStrategy> {
        let qb = self.lex.qb_hints(self.lex[block].opt_hints_qb?);
        match qb.subquery.as_ref()? {
            PtHint::QbLevel {
                args: SUBQ_MATERIALIZATION,
                ..
            } => Some(SubqueryStrategy::Materialization),
            _ => Some(SubqueryStrategy::Exists),
        }
    }

    /// The join order hints of a block: their types and the tables that they name.
    pub(crate) fn join_order_hints(&self, block: QueryBlockId) -> Vec<(OptHints, Vec<HintParamTable>)> {
        let Some(id) = self.lex[block].opt_hints_qb else {
            return Vec::new();
        };
        let hints = self.lex.qb_hints(id).join_order.iter();
        hints
            .filter_map(|hint| match hint {
                PtHint::QbLevel {
                    hint_type, table_list, ..
                } => Some((*hint_type, table_list.clone())),
                _ => None,
            })
            .collect()
    }

    /// EXPLAIN does not tell of a hint that was ignored.
    pub(crate) fn ignore_join_order_hint(&mut self, block: QueryBlockId, hint: usize) {
        if let Some(id) = self.lex[block].opt_hints_qb {
            self.qb(id).join_order_ignored |= 1 << hint;
        }
    }

    /// `compare_table_name`: whether a join order hint means the table.
    pub(crate) fn hint_names_table(&self, hint: &HintParamTable, table: TableId) -> bool {
        let qb = self.lex.qb_hints_of(table).and_then(|qb| qb.name.as_deref());
        let wanted = name_of(&hint.opt_query_block);
        let other_qb = qb.is_some_and(|name| !name.is_empty() && !wanted.is_empty() && !same_name(wanted, name));
        !other_qb && same_name(&hint.table, &self.lex[table].alias)
    }

    /// `print_join_order_warn`
    pub(crate) fn warn_join_order(&mut self, hint: OptHints, table: &HintParamTable) {
        let name = printed(self.thd, |p| {
            append_table_name(p, name_of(&table.opt_query_block), &table.table);
        });
        let what = OPT_HINT_INFO[hint as usize].0;
        self.thd.push_warning(
            Severity::Warning,
            ER_UNRESOLVED_HINT_NAME,
            &[(&name).into(), what.into()],
        );
    }
}

impl Optimizer<'_, '_> {
    /// `Opt_hints_qb::apply_join_order_hints`
    pub(crate) fn apply_join_order_hints(&mut self) {
        for (i, (hint, tables)) in self.r.join_order_hints(self.block).into_iter().enumerate() {
            let before: Vec<TableMap> = self.j.tabs.iter().map(|t| t.dependent).collect();
            if !self.set_join_hint_deps(hint, &tables) {
                for (tab, dependent) in self.j.tabs.iter_mut().zip(before) {
                    tab.dependent = dependent;
                }
                self.r.ignore_join_order_hint(self.block, i);
            }
        }
    }

    /// `set_join_hint_deps`; `false`: a table is not there, or would have to stand before itself.
    fn set_join_hint_deps(&mut self, hint: OptHints, tables: &[HintParamTable]) -> bool {
        let count = self.j.primary_tables;
        let mut hint_tab_map = 0;
        for hinted in tables {
            let Some(tab) = (0..count).find(|&i| self.r.hint_names_table(hinted, self.j.tabs[i].table())) else {
                self.r.warn_join_order(hint, hinted);
                return false;
            };
            // Constant tables come first anyway.
            if self.j.const_table_map & self.map_of(tab) != 0 {
                continue;
            }
            self.j.tabs[tab].dependent |= hint_tab_map;
            self.update_nested_join_deps(tab, hint_tab_map);
            hint_tab_map |= self.map_of(tab);
        }
        for tab in 0..count {
            // `get_other_dep`
            let is_hinted = hint_tab_map & self.map_of(tab) != 0;
            let other = match hint {
                OptHints::JoinPrefix if !is_hinted => hint_tab_map,
                OptHints::JoinSuffix if is_hinted => !hint_tab_map,
                _ => 0,
            };
            self.update_nested_join_deps(tab, other);
            self.j.tabs[tab].dependent |= other;
        }
        self.propagate_dependencies()
    }

    /// `update_nested_join_deps`: what a table of an outer join waits for, all of that join waits for.
    fn update_nested_join_deps(&mut self, hint_tab: usize, hint_tab_map: TableMap) {
        let hinted = &self.j.tabs[hint_tab];
        if self.r.lex[hinted.table()].embedding.is_none() {
            return;
        }
        let embedding_map = hinted.embedding_map;
        for tab in &mut self.j.tabs[..self.j.primary_tables] {
            let nest = self.r.lex[tab.table()].embedding;
            if let Some(nest) = nest.and_then(|n| self.r.lex[n].nested_join.as_ref())
                && embedding_map & nest.nj_map != 0
            {
                tab.dependent |= hint_tab_map & !nest.used_tables;
            }
        }
    }
}

/// `Set_var_error_handler`: of what a variable has to say the first counts, as a warning.
struct SetVarErrorHandler {
    ignore_warn: bool,
    ignore_subsequent_messages: bool,
}

impl InternalErrorHandler for SetVarErrorHandler {
    fn handle_condition(&mut self, condition: &mut SqlCondition) -> bool {
        if condition.severity == Severity::Error {
            condition.severity = Severity::Warning;
        }
        std::mem::replace(&mut self.ignore_subsequent_messages, true) || self.ignore_warn
    }
    fn as_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

fn with_set_var_handler(thd: &mut Thd, ignore_warn: bool, f: impl FnOnce(&mut Thd) -> Result<(), Reported>) -> bool {
    thd.push_internal_handler(Box::new(SetVarErrorHandler {
        ignore_warn,
        ignore_subsequent_messages: false,
    }));
    let result = f(thd);
    thd.pop_internal_handler();
    result.is_ok()
}

impl Lex {
    /// `hint_table_state`: the hint for the table or its query block, else the switch. One that names an index that is not there is none.
    pub(crate) fn hint_table_state(&self, thd: &Thd, table: TableId, hint: OptHints, switch: u64) -> bool {
        let of_hint = self.qb_hints_of(table).and_then(|qb| {
            let is_whole = |t: &&TableHints| compound_place(hint).is_none_or(|i| t.compound[i].resolved);
            let of_table = self.table_hints_of(table).filter(is_whole);
            let of_table = of_table.and_then(|t| t.map.state(hint));
            of_table.or_else(|| qb.map.state(hint))
        });
        of_hint.unwrap_or_else(|| thd.optimizer_switch(switch))
    }

    /// `compound_hint_key_enabled`: whether the hint, if there is one, lets this index be used so.
    pub(crate) fn compound_hint_key_enabled(&self, table: TableId, key: u32, hint: OptHints) -> bool {
        let hints = self.table_hints_of(table).filter(|t| t.is_resolved(hint));
        hints.is_none_or(|t| match t.compound(hint).key_map {
            0 => t.map.is_on(hint),
            map => (map >> key & 1 != 0) == t.map.is_on(hint),
        })
    }

    /// Whether the table has such a hint that names no index (`is_key_map_clear_all`).
    pub(crate) fn has_hint_for_all_keys(&self, table: TableId, hint: OptHints) -> bool {
        let hints = self.table_hints_of(table);
        hints.is_some_and(|t| t.compound(hint).key_map == 0)
    }

    /// `hint_key_state`: the hint for the index or its table, else the switch.
    pub(crate) fn hint_key_state(&self, thd: &Thd, table: TableId, key: u32, hint: OptHints, switch: u64) -> bool {
        let of_hint = self.table_hints_of(table).and_then(|t| {
            let of_key = t.keyinfo.get(key as usize).copied().flatten();
            of_key
                .and_then(|k| t.keys[k].map.state(hint))
                .or_else(|| t.map.state(hint))
        });
        of_hint.unwrap_or_else(|| thd.optimizer_switch(switch))
    }

    /// Whether multi-range reads in the order of the rows are on, and whether a hint asks for them (`choose_mrr_impl`).
    pub(crate) fn mrr_hints(&self, thd: &Thd, table: TableId, key: u32) -> (bool, bool) {
        let is_on = self.hint_key_state(thd, table, key, OptHints::Mrr, OPTIMIZER_SWITCH_MRR);
        let forced = self.hint_key_state(thd, table, key, OptHints::Mrr, 0)
            || self.hint_table_state(thd, table, OptHints::Bka, 0);
        (is_on, forced)
    }

    fn qb_hints(&self, (global, qb): QbHintsId) -> &QbHints {
        &self.opt_hints[global as usize].qbs[qb as usize]
    }

    fn qb_hints_of(&self, table: TableId) -> Option<&QbHints> {
        self[table].opt_hints_qb.map(|id| self.qb_hints(id))
    }

    fn table_hints_of(&self, table: TableId) -> Option<&TableHints> {
        let place = self[table].opt_hints_table?;
        self.qb_hints_of(table).map(|qb| &qb.tables[place as usize])
    }

    /// `Sys_var_hint::update_vars`: gives the variables of SET_VAR their values for the statement.
    pub fn update_hint_vars(&mut self, thd: &mut Thd) {
        let Some(global) = self.own_hints.filter(|_| !thd.is_slave_thread()) else {
            return;
        };
        for hint in &mut self.opt_hints[global as usize].sys_vars {
            let HintSetVar { var, save_value } = hint;
            with_set_var_handler(thd, false, |thd| {
                var.resolve(thd)?;
                var.check(thd)?;
                let before = var.var.session_value(thd);
                var.update(thd)?;
                *save_value = Some(before);
                Ok(())
            });
        }
    }

    /// `Sys_var_hint::restore_vars`
    pub fn restore_hint_vars(&mut self, thd: &mut Thd) {
        let Some(global) = self.own_hints else {
            return;
        };
        for hint in &mut self.opt_hints[global as usize].sys_vars {
            if let Some(before) = hint.save_value.take() {
                hint.var.save = before;
                with_set_var_handler(thd, true, |thd| hint.var.update(thd));
            }
        }
    }

    /// `Query_block::print_hints`
    pub(crate) fn print_hints(&self, p: &mut Printer, block: QueryBlockId) {
        let Some(global) = self.own_hints else {
            return;
        };
        let b = &self[block];
        let start = p.out.len();
        p.text("/*+ ");
        let empty = p.out.len();
        let is_first = b.select_number == 1;
        let name = b.opt_hints_qb.and_then(|id| self.qb_hints(id).name.as_deref());
        if let Some(name) = name.filter(|_| !(is_first && p.has(QT_IGNORE_QB_NAME))) {
            p.text("QB_NAME(");
            p.identifier(name);
            p.text(") ");
        }
        if is_first && !p.has(QT_ONLY_QB_NAME) {
            self.print_global_hints(p, &self.opt_hints[global as usize]);
        }
        if p.out.len() == empty {
            p.out.truncate(start);
        } else {
            p.text("*/ ");
        }
    }

    /// `Opt_hints::print` of the whole statement
    fn print_global_hints(&self, p: &mut Printer, global: &GlobalHints) {
        if let Some(time) = global.max_execution_time {
            p.text(&format!("MAX_EXECUTION_TIME({time}) "));
        }
        for hint in global.sys_vars.iter().filter(|h| h.save_value.is_some()) {
            p.text(&format!("SET_VAR({}=", hint.var.var.name));
            match &hint.var.value {
                SetValue::Str(s) => {
                    p.text("'");
                    p.bytes(s);
                    p.text("'");
                }
                SetValue::Int(v) => p.text(&v.to_string()),
                SetValue::Uint(v) => p.text(&v.to_string()),
                SetValue::Real(v) | SetValue::Decimal(v) => p.text(&v.to_string()),
                SetValue::Null => p.text("NULL"),
                SetValue::Default => p.text("DEFAULT"),
            }
            p.text(") ");
        }
        for qb in &global.qbs {
            for i in qb.map.hints() {
                // Those of the join order come after all others.
                if (OptHints::JoinPrefix as usize..=OptHints::JoinOrder as usize).contains(&i) {
                    continue;
                }
                p.text(&qb.map.type_name(i));
                p.text("(");
                qb.append_name(p);
                let complex = match i {
                    _ if i == OptHints::Semijoin as usize => &qb.semijoin,
                    _ if i == OptHints::Subquery as usize => &qb.subquery,
                    _ => &None,
                };
                if let Some(hint) = complex {
                    append_args(p, hint);
                }
                p.text(") ");
            }
            for (i, hint) in qb.join_order.iter().enumerate() {
                if qb.join_order_ignored >> i & 1 != 0 {
                    continue;
                }
                p.text(OPT_HINT_INFO[hint_type(hint) as usize].0);
                p.text("(");
                qb.append_name(p);
                p.text(" ");
                append_args(p, hint);
                p.text(") ");
            }
            for table in &qb.tables {
                print_table_hints(p, qb, table);
            }
        }
    }

    /// The hints for a table that stands in a view, which EXPLAIN tells behind its name.
    pub(crate) fn print_hints_of_view(&self, p: &mut Printer, table: TableId) {
        if !self.is_explain || self[table].belong_to_view.is_none() {
            return;
        }
        if let Some((qb, hints)) = self.qb_hints_of(table).zip(self.table_hints_of(table)) {
            p.text(" /*+ ");
            print_table_hints(p, qb, hints);
            p.text("*/ ");
        }
    }
}

/// `Opt_hints::print` of a table and its indexes
fn print_table_hints(p: &mut Printer, qb: &QbHints, table: &TableHints) {
    // Before the names were looked up, all are told.
    let all = p.has(QT_NORMALIZED_FORMAT);
    for i in table.map.hints() {
        let compound = COMPOUND
            .iter()
            .position(|&c| c as usize == i)
            .map(|c| &table.compound[c]);
        if !all && !(table.resolved && compound.is_none_or(|c| c.resolved)) {
            continue;
        }
        p.text(&table.map.type_name(i));
        p.text("(");
        p.identifier(&table.name);
        qb.append_name(p);
        if let Some(hint) = compound.and_then(|c| c.hint.as_ref()) {
            append_args(p, hint);
        }
        p.text(") ");
    }
    for key in table.keys.iter().filter(|k| all || k.resolved) {
        let is_compound = |i: &usize| COMPOUND.iter().any(|&c| c as usize == *i);
        for i in key.map.hints().filter(|i| !is_compound(i)) {
            p.text(&key.map.type_name(i));
            p.text("(");
            p.identifier(&table.name);
            qb.append_name(p);
            p.text(" ");
            p.identifier(&key.name);
            p.text(") ");
        }
    }
}
