// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/opt_explain.cc, sql/sql_union.cc (Query_expression::explain_query_term).

//! EXPLAIN FORMAT=TRADITIONAL, and JSON in its version 1: what there is to say about each table of the plan, read from `Join` and `JoinTab`.
//! Not here: pushed joins, secondary engines.

use crate::explain_access_path::text;
use crate::opt_costmodel::row_evaluate_cost;
use crate::opt_explain_format::*;
use crate::opt_explain_json::ExplainFormatJson;
use crate::opt_trace::format_g;
use crate::range_optimizer::QuickRange;
use crate::sql_lex::*;
use crate::sql_opt_exec_shared::{JoinCache, JoinTab, JoinType, QuickType, SemijoinMatExec};
use crate::{
    AccessPath, AccessPathKind, Join, ModificationPlan, Resolver, SortClause, SortProperty, UNCACHEABLE_DEPENDENT,
};
use handler::{Bitmap, Table};
use item::{
    ItemId, ItemKind, Printer, QT_NO_DB, QT_NO_TABLE, QT_SHOW_SELECT_NUMBER, QueryBlockId, QueryExpressionId, TableId,
    Walk,
};
use session::{SERVER_QUERY_NO_GOOD_INDEX_USED, SERVER_QUERY_NO_INDEX_USED, Sqlcom};

/// The plan as its format shows it.
pub enum Explained {
    Rows(Vec<QepRow>),
    Json(Vec<u8>),
}

struct Explain<'r, 'a> {
    r: &'r mut Resolver<'a>,
    fmt: ExplainFormat,
}

/// `plan_not_ready`
const NOT_OPTIMIZED: &str = "Not optimized, outer query is empty";

/// `join_type_str`
pub(crate) fn join_type_text(t: JoinType) -> &'static str {
    match t {
        JoinType::System => "system",
        JoinType::Const => "const",
        JoinType::EqRef => "eq_ref",
        JoinType::Ref => "ref",
        JoinType::Unknown | JoinType::All => "ALL",
        JoinType::Range => "range",
        JoinType::IndexScan => "index",
        JoinType::Ft => "fulltext",
        JoinType::RefOrNull => "ref_or_null",
        JoinType::IndexMerge => "index_merge",
    }
}

/// `human_readable_num_bytes`
fn human_readable_num_bytes(mut value: f64) -> String {
    let mut units = ["", "K", "M", "G", "T", "P", "E", "Z", "Y"].into_iter();
    let mut unit = units.next();
    while value > 1024.0 && units.len() > 0 {
        value /= 1024.0;
        unit = units.next();
    }
    match value > u64::MAX as f64 {
        true => "+INF".into(),
        false => format!("{}{}", value as u64, unit.unwrap_or_default()),
    }
}

/// What `Explain_table_base` keeps of the table it describes.
struct TableUse<'t> {
    table: TableId,
    range: Option<&'t AccessPathKind>,
    condition: Option<ItemId>,
    /// The keys of a range that is chosen for each row.
    dynamic_range: Option<u64>,
    reversed_access: bool,
    pushed_condition: Option<ItemId>,
    not_exists: bool,
}

/// What the engine is told about a full-text search, for `Ft_hints:`.
fn ft_hints(hints: &handler::FtHints) -> String {
    let rank = format_g(hints.op_value, 1);
    let told = [
        match hints.flags {
            flags if flags & handler::FT_SORTED != 0 => Some("sorted".into()),
            flags if flags & handler::FT_NO_RANKING != 0 => Some("no_ranking".into()),
            _ => None,
        },
        match hints.op_type {
            handler::FtOperation::Gt => Some(format!("rank > {rank}")),
            handler::FtOperation::Ge => Some(format!("rank >= {rank}")),
            _ => None,
        },
        (hints.limit != handler::HA_POS_ERROR).then(|| format!("limit = {}", hints.limit)),
    ];
    told.into_iter().flatten().collect::<Vec<_>>().join(", ")
}

impl Resolver<'_> {
    fn explain(&mut self, json: bool, f: impl FnOnce(&mut Explain)) -> Explained {
        let fmt = match json {
            true => ExplainFormat::Json(Box::new(ExplainFormatJson {
                end_markers: self.thd.variables.end_markers_in_json,
                ..Default::default()
            })),
            false => ExplainFormat::Traditional {
                row: Box::default(),
                rows: Vec::new(),
            },
        };
        let mut explain = Explain { r: self, fmt };
        f(&mut explain);
        match explain.fmt {
            ExplainFormat::Traditional { rows, .. } => Explained::Rows(rows),
            ExplainFormat::Json(json) => Explained::Json(json.text),
        }
    }

    /// `explain_query`, once the query is optimized.
    pub fn explain_query(&mut self, json: bool) -> Explained {
        let unit = self.lex.unit.expect("the statement has a query");
        self.explain(json, |e| e.query_expression(unit, false))
    }

    /// `explain_single_table_modification`
    pub fn explain_modification(&mut self, plan: &ModificationPlan, json: bool) -> Explained {
        let block = self.lex.current();
        self.explain(json, |e| match plan.message.filter(|_| plan.zero_result) {
            Some(message) => e.no_table(block, message, Ctx::Join, true),
            None => e.changed_table(block, plan),
        })
    }
}

impl Explain<'_, '_> {
    fn lex(&self) -> &Lex {
        self.r.lex
    }

    fn push_extra(&mut self, tag: ExtraTag) {
        self.fmt.entry().extra.push((tag, None));
    }

    fn push_extra_with(&mut self, tag: ExtraTag, data: String) {
        let data = Some(data).filter(|d| !d.is_empty());
        self.fmt.entry().extra.push((tag, data));
    }

    fn begin(&mut self, ctx: Ctx) {
        self.fmt.begin_context(ctx, None, SortFlags::default());
    }

    /// `mysql_explain_query_expression`; `unplanned`: it was not optimized, since the query around it has no rows.
    fn query_expression(&mut self, expression: QueryExpressionId, unplanned: bool) {
        let term = self.lex()[expression]
            .query_term
            .expect("the query expression is complete");
        match self.lex().is_simple(expression) {
            true => self.query_specification(term, Ctx::Join, unplanned),
            false => self.query_term(term, unplanned),
        }
    }

    /// `explain_query_term`
    fn query_term(&mut self, term: QueryTermId, unplanned: bool) {
        let t = &self.lex()[term];
        let (ctx, result) = match t.term_type {
            QueryTermType::QueryBlock => {
                self.begin(Ctx::QuerySpec);
                self.query_specification(term, Ctx::Join, unplanned);
                return self.fmt.end_context(Ctx::QuerySpec);
            }
            QueryTermType::Union => (Ctx::Union, Ctx::UnionResult),
            QueryTermType::Intersect => (Ctx::Intersect, Ctx::IntersectResult),
            QueryTermType::Except => (Ctx::Except, Ctx::ExceptResult),
            QueryTermType::Unary => (Ctx::Unary, Ctx::UnaryResult),
        };
        let (children, is_materialized) = (t.children.clone(), t.is_materialized);
        self.begin(ctx);
        for child in children {
            self.query_term(child, unplanned);
        }
        if is_materialized || ctx != Ctx::Union {
            self.query_specification(term, result, unplanned);
        }
        self.fmt.end_context(ctx);
    }

    /// `explain_query_specification`
    fn query_specification(&mut self, term: QueryTermId, ctx: Ctx, unplanned: bool) {
        let t = &self.lex()[term];
        let (block, is_block) = (t.query_block, t.term_type == QueryTermType::QueryBlock);
        let join = match &self.lex()[block].join {
            Some(join) if !unplanned => join,
            _ => return self.no_table(block, NOT_OPTIMIZED, ctx, false),
        };
        if let Some(cause) = join.zero_result_cause {
            return self.no_table(block, cause, ctx, true);
        }
        if !is_block {
            return self.setop_result(term, ctx);
        }
        if join.tabs.is_empty() {
            return match self.insert_table_of(block) {
                Some(table) => {
                    let (mod_type, _) = self.command_type();
                    self.changed_table(block, &ModificationPlan::insert_values(table, mod_type))
                }
                None => self.no_table(block, "No tables used", Ctx::Join, true),
            };
        }
        self.join(block);
    }

    /// `insert_table_leaf`, if this is the query whose rows are inserted.
    fn insert_table_of(&self, block: QueryBlockId) -> Option<TableId> {
        let lex = self.lex();
        let is_insert = matches!(lex.sql_command, Sqlcom::InsertSelect | Sqlcom::ReplaceSelect);
        let unit = lex.unit.expect("the statement has a query");
        lex.insert_table_leaf
            .filter(|_| is_insert && lex[unit].query_blocks.first() == Some(&block))
    }

    /// What the statement does to rows, and whether it is INSERT or REPLACE.
    fn command_type(&self) -> (ModType, bool) {
        let replaces = self.lex().replaces;
        match self.lex().sql_command {
            Sqlcom::Update | Sqlcom::UpdateMulti => (ModType::Update, false),
            Sqlcom::Delete | Sqlcom::DeleteMulti => (ModType::Delete, false),
            Sqlcom::Insert | Sqlcom::InsertSelect if !replaces => (ModType::Insert, true),
            Sqlcom::Insert | Sqlcom::InsertSelect | Sqlcom::Replace | Sqlcom::ReplaceSelect => (ModType::Replace, true),
            _ => (ModType::None, false),
        }
    }

    /// `Query_block::type`
    fn select_type(&self, block: QueryBlockId) -> (&'static str, bool) {
        let lex = self.lex();
        let expression = lex[block].master.expect("it is part of a query");
        let e = &lex[expression];
        let term = lex.query_terms.iter().find(|t| t.query_block == block);
        let term = term.expect("every block is part of one");
        let is_first = e.query_blocks.first() == Some(&block);
        let select_type = match term.term_type {
            QueryTermType::Union => "UNION RESULT",
            QueryTermType::Intersect => "INTERSECT RESULT",
            QueryTermType::Except => "EXCEPT RESULT",
            QueryTermType::Unary => "UNARY RESULT",
            QueryTermType::QueryBlock if is_first && e.outer_query_block.is_none() => {
                let simple = lex[block].inner_query_expressions.is_empty() && term.parent.is_none();
                return (if simple { "SIMPLE" } else { "PRIMARY" }, true);
            }
            QueryTermType::QueryBlock if is_first && e.derived_table.is_some() => "DERIVED",
            QueryTermType::QueryBlock if is_first => "SUBQUERY",
            QueryTermType::QueryBlock => {
                let parent = &lex[term.parent.expect("it is an operand")];
                let first = &lex[parent.children[0]];
                match parent.term_type {
                    _ if first.query_block == block => return ("PRIMARY", true),
                    QueryTermType::Except => "EXCEPT",
                    QueryTermType::Intersect => "INTERSECT",
                    _ => "UNION",
                }
            }
        };
        (select_type, false)
    }

    /// `explain_id`, `explain_select_type`
    fn id_and_type(&mut self, block: QueryBlockId, planned: bool) {
        let (select_type, is_top) = self.select_type(block);
        let b = &self.lex()[block];
        let (number, uncacheable) = (b.select_number, b.uncacheable);
        let expression = b.master.expect("it is part of a query");
        let is_inner = self.lex()[expression].outer_query_block.is_some();
        let row = self.fmt.entry();
        row.id = Some(number);
        (row.select_type, row.is_top) = (select_type, is_top);
        if is_inner && planned {
            row.is_dependent = uncacheable & UNCACHEABLE_DEPENDENT != 0;
            if select_type != "DERIVED" {
                row.is_uncacheable = uncacheable != 0;
            }
        }
    }

    /// `Explain::send`, around what describes the block itself.
    fn send(
        &mut self,
        block: QueryBlockId,
        ctx: Ctx,
        no_table: Option<&'static str>,
        describe: impl FnOnce(&mut Self),
    ) {
        self.begin(ctx);
        self.r.thd.server_status &= !(SERVER_QUERY_NO_INDEX_USED | SERVER_QUERY_NO_GOOD_INDEX_USED);
        describe(self);
        self.subqueries(block, no_table);
        self.fmt.end_context(ctx);
    }

    /// `Explain_no_table`
    fn no_table(&mut self, block: QueryBlockId, message: &'static str, ctx: Ctx, planned: bool) {
        self.send(block, ctx, Some(message), |e| {
            e.begin(Ctx::Message);
            e.id_and_type(block, planned);
            let (mod_type, _) = e.command_type();
            let row = e.fmt.entry();
            (row.mod_type, row.message) = (mod_type, Some(message));
            e.fmt.flush_entry();
            e.mark_subqueries(e.lex()[block].where_cond);
            e.fmt.end_context(Ctx::Message);
        });
    }

    /// `mark_subqueries`: those in the condition are part of what the table has to do.
    fn mark_subqueries(&mut self, condition: Option<ItemId>) {
        let ExplainFormat::Json(json) = &mut self.fmt else {
            return;
        };
        if let Some(condition) = condition {
            self.r.items.walk(condition, Walk::Prefix, &mut |items, id| {
                if let ItemKind::Subselect(s) = &items[id].kind {
                    json.register_where_subquery(s.query);
                }
                false
            });
        }
    }

    /// `get_subquery_context`. `no_table`: the block has no tables to read, and this is why.
    fn subquery_context(&self, expression: QueryExpressionId, no_table: Option<&'static str>) -> Ctx {
        use ParsingContext as P;
        let e = &self.lex()[expression];
        let ctx = match e.explain_marker {
            P::Derived => Ctx::Derived,
            _ if e.derived_table.is_some() => Ctx::Derived,
            P::SelectList => Ctx::SelectList,
            P::UpdateValue => Ctx::UpdateValue,
            P::InsertValues => Ctx::InsertValues,
            P::InsertUpdate => Ctx::InsertUpdate,
            P::Where | P::On => Ctx::Where,
            P::Having => Ctx::Having,
            P::Qualify => Ctx::Qualify,
            P::OrderBy => Ctx::OrderBySq,
            P::GroupBy => Ctx::GroupBySq,
            _ => Ctx::OptimizedAwaySubquery,
        };
        match no_table {
            Some(message) if message != NOT_OPTIMIZED && ctx != Ctx::Derived => Ctx::OptimizedAwaySubquery,
            _ => ctx,
        }
    }

    /// Whether MySQL has left the query without a plan: the block around it has no rows, and nothing asked for its value.
    fn is_unplanned(&self, expression: QueryExpressionId) -> bool {
        !self.lex()[expression].optimized
    }

    /// `explain_subqueries`
    fn subqueries(&mut self, block: QueryBlockId, no_table: Option<&'static str>) {
        for expression in self.lex()[block].inner_query_expressions.clone() {
            let ctx = self.subquery_context(expression, no_table);
            let mut clone_id = 0;
            if let Some(table) = self.lex()[expression].derived_table.filter(|_| ctx == Ctx::Derived) {
                let shown = self.query_block_id_for_explain(table);
                let first = self.lex()[expression].query_blocks[0];
                if shown != self.lex()[first].select_number {
                    clone_id = shown;
                    if !self.fmt.is_hierarchical() {
                        continue;
                    }
                }
            }
            self.fmt.begin_context(ctx, Some(expression), SortFlags::default());
            if clone_id != 0 {
                self.fmt.entry().derived_clone_id = clone_id;
            }
            let unplanned = no_table == Some(NOT_OPTIMIZED) || self.is_unplanned(expression);
            self.query_expression(expression, unplanned);
            if self.fmt.is_hierarchical() && !unplanned && ctx != Ctx::Derived {
                self.materialized_subquery(expression);
            }
            self.fmt.end_context(ctx);
        }
    }

    /// The table that holds the rows of a subquery which is materialized (`HASH_SJ_ENGINE`).
    fn materialized_subquery(&mut self, expression: QueryExpressionId) {
        let Some(path) = &self.lex()[expression].materialized_path else {
            return;
        };
        let mut path = &**path;
        let lookup = loop {
            path = match &path.kind {
                AccessPathKind::Filter { child, .. } => child,
                AccessPathKind::Materialize(m) => &m.table_path,
                AccessPathKind::IndexLookup { lookup, .. } => break lookup,
                _ => return,
            };
        };
        let parts = lookup.items.iter().enumerate();
        let reference = parts
            .map(|(i, &item)| lookup.reference(self.r.items, item, i))
            .collect();
        let length = lookup.key_length.to_string();
        let row = self.fmt.entry();
        row.is_materialized_from_subquery = true;
        row.table_name = Some("<materialized_subquery>".into());
        row.using_temporary = true;
        row.join_type = Some("eq_ref");
        row.key = Some("<auto_key>".into());
        row.key_len = Some(length);
        row.reference = reference;
        row.rows = Some(1);
        (row.is_dependent, row.is_uncacheable) = (true, true);
    }

    /// `Explain_setop_result`
    fn setop_result(&mut self, term: QueryTermId, ctx: Ctx) {
        let t = &self.lex()[term];
        let block = t.query_block;
        let join = self.lex()[block].join.as_ref().expect("the caller looked");
        let (sorts, limited) = (!join.order.is_empty(), self.lex()[block].select_limit.is_some());
        let name = match t.term_type {
            QueryTermType::Union => "union",
            QueryTermType::Intersect => "intersect",
            QueryTermType::Except => "except",
            _ if sorts && limited => "ordered/limited",
            _ if limited => "limited",
            _ => "ordered",
        };
        let number = |c: &QueryTermId| self.lex()[self.lex()[*c].query_block].select_number.to_string();
        let ids: Vec<String> = t.children.iter().map(number).collect();
        // Not longer than a name can be: the numbers in the middle are left out.
        const NAME_CHAR_LEN: usize = 64;
        let last = ids.last().map_or("", String::as_str);
        let mut text = format!("<{name}");
        let mut rest = ids.iter().map(|i| format!("{i},")).peekable();
        let mut previous = 0;
        while let Some(part) = rest.peek() {
            if text.len() + name.len() + 1 + last.len() >= NAME_CHAR_LEN {
                text.truncate(text.len() - previous);
                text += &format!("...,{last},");
                break;
            }
            previous = part.len();
            text += part;
            rest.next();
        }
        text.pop();
        text.push('>');
        self.send(block, ctx, None, |e| {
            e.id_and_type(block, true);
            let hierarchical = e.fmt.is_hierarchical();
            let row = e.fmt.entry();
            row.table_name = Some(text);
            row.join_type = Some("ALL");
            if !hierarchical {
                e.push_extra(ExtraTag::UsingTemporary);
            }
            if sorts {
                e.push_extra(ExtraTag::UsingFilesort);
            }
            e.fmt.flush_entry();
        });
    }

    fn query_block_id_for_explain(&self, table: TableId) -> u32 {
        let lex = self.lex();
        let first = |t: TableId| {
            let query = lex[t].derived?;
            Some(lex[lex[query].query_blocks[0]].select_number)
        };
        let shared = lex[table].common_table_expr.and_then(|(with, element)| {
            let cte = &lex.with_clauses[with as usize].list[element as usize];
            cte.tmp_tables.first().copied()
        });
        shared.and_then(first).or_else(|| first(table)).unwrap_or(0)
    }

    /// `make_used_partitions_str`
    fn partitions(&self, table: TableId) -> Vec<String> {
        let parts = self.r.tables[table].part_info.as_ref();
        parts.map_or(Vec::new(), |p| {
            p.read_partitions.iter().map(|i| p.info.leaf_name(i)).collect()
        })
    }

    /// `store_table_name`
    fn table_name(&self, table: TableId) -> String {
        let t = &self.lex()[table];
        let id = self.query_block_id_for_explain(table);
        match id != 0 && t.is_view_or_derived() && !self.fmt.is_hierarchical() {
            true => format!("<derived{id}>"),
            false => String::from_utf8_lossy(&t.alias).into_owned(),
        }
    }

    fn flags_of(&self, block: QueryBlockId, join: &Join, clause: SortClause) -> SortFlags {
        let has = |p: SortProperty| join.explain_flags.contains(&(clause, p));
        let b = &self.lex()[block];
        let asked = match clause {
            SortClause::OrderBy => b.is_ordered(),
            SortClause::GroupBy => b.is_explicitly_grouped(),
            SortClause::Distinct => b.is_distinct(),
            SortClause::Windowing => !b.windows.is_empty(),
            SortClause::BufferResult => false,
        };
        SortFlags {
            using_filesort: has(SortProperty::UsingFilesort),
            using_tmptable: has(SortProperty::UsingTmptable),
            exists: asked || join.explain_flags.iter().any(|f| f.0 == clause),
        }
    }

    /// `Explain_join`
    fn join(&mut self, block: QueryBlockId) {
        self.send(block, Ctx::Join, None, |e| {
            let join = e.r.lex[block].join.take().expect("the caller looked");
            e.shallow_join(block, &join);
            e.r.lex[block].join = Some(join);
        });
    }

    fn shallow_join(&mut self, block: QueryBlockId, join: &Join) {
        use SortClause::*;
        self.fmt.entry().read_cost = Some(join.best_read);
        if self.lex()[block].recursive_reference.is_some() {
            self.push_extra(ExtraTag::Recursive);
        }
        if let Some(table) = self.insert_table_of(block) {
            self.begin(Ctx::QepTab);
            self.id_and_type(block, true);
            let (mod_type, _) = self.command_type();
            let name = self.table_name(table);
            let row = self.fmt.entry();
            (row.table_name, row.join_type, row.mod_type) = (Some(name), Some("ALL"), mod_type);
            self.fmt.flush_entry();
            self.fmt.end_context(Ctx::QepTab);
        }
        let top = self.fmt.current();
        let mut opened = Vec::new();
        let (mut order_or_distinct, mut windowing) = (top, None);
        for clause in [OrderBy, Distinct, Windowing, GroupBy, BufferResult] {
            if clause == BufferResult {
                self.sort_cost(join, top, order_or_distinct, windowing);
            }
            let flags = self.flags_of(block, join, clause);
            if flags.exists && (clause != Windowing || join.windowing_steps) {
                let ctx = context_of(clause);
                self.fmt.begin_context(ctx, None, flags);
                opened.push(ctx);
            }
            match clause {
                Distinct => order_or_distinct = self.fmt.current(),
                Windowing if join.windowing_steps => {
                    windowing = Some(self.fmt.current());
                    self.windows(block, join);
                }
                _ => {}
            }
        }
        let mut sorting = (
            join.explain_flags.iter().any(|f| f.1 == SortProperty::UsingTmptable),
            join.explain_flags.iter().any(|f| f.1 == SortProperty::UsingFilesort),
        );
        let count = match self.fmt.is_hierarchical() {
            true => join.primary_tables,
            false => join.tables,
        };
        for i in 0..count {
            self.qep_tab(block, join, i, &mut sorting);
        }
        for ctx in opened.into_iter().rev() {
            self.fmt.end_context(ctx);
        }
    }

    /// Shows what sorting costs at the clauses that sort.
    fn sort_cost(&mut self, join: &Join, top: usize, order_or_distinct: usize, windowing: Option<usize>) {
        if join.sort_cost <= 0.0 {
            return;
        }
        let innermost = self.fmt.current();
        let sorts = |clause| join.explain_flags.contains(&(clause, SortProperty::UsingFilesort));
        let cost = Some(join.sort_cost);
        let Some(windowing) = windowing else {
            self.fmt.entry_of(innermost).read_cost = cost;
            return;
        };
        let by_group = innermost != windowing && sorts(SortClause::GroupBy);
        let by_order = order_or_distinct != top && (sorts(SortClause::OrderBy) || sorts(SortClause::Distinct));
        if by_group {
            self.fmt.entry_of(innermost).read_cost = cost;
        }
        if by_order {
            self.fmt.entry_of(order_or_distinct).read_cost = cost;
        }
        if by_group && by_order {
            self.fmt.entry_of(top).read_cost = Some(join.best_read + join.sort_cost);
        }
    }

    fn windows(&mut self, block: QueryBlockId, join: &Join) {
        let names = QT_NO_DB | QT_NO_TABLE;
        let mut windows = Vec::new();
        for &w in &self.lex()[block].windows {
            let own = &self.lex().windows[w as usize];
            let keys = own.sorting_order.iter().map(|o| {
                let mut out = Vec::new();
                let mut p = Printer::new(self.r.items, self.r.thd, &mut out, names);
                match &o.used_alias {
                    Some(alias) => p.identifier(alias),
                    None => self.r.lex.print_item(&mut p, self.r.items.slot(o.item)),
                }
                let direction = if o.direction == crate::OrderDirection::Desc {
                    " desc"
                } else {
                    ""
                };
                text(&out) + direction
            });
            let functions = own.functions.iter().filter_map(|&f| match &self.r.items[f].kind {
                ItemKind::Sum(s) => Some(s.imp.func_name().to_string()),
                _ => None,
            });
            windows.push(ExplainWindow {
                name: own.printable_name(),
                definition_position: own.definition_position,
                is_last: own.is_last,
                uses_tmp_table: !(own.is_last && join.window_short_circuit),
                filesort_key: keys.collect(),
                frame_buffer: own
                    .needs_buffering
                    .then(|| !self.lex().recomputes_frames(self.r.items, w)),
                functions: functions.collect(),
            });
        }
        if !self.fmt.is_hierarchical() {
            self.r
                .thd
                .push_warning(session::Severity::Note, errors::ER_WINDOW_EXPLAIN_JSON, &[]);
        }
        let entry = self.fmt.entry();
        entry.windows = windows;
        if join.windowing_cost > 0.0 {
            entry.read_cost = Some(join.windowing_cost);
        }
    }

    /// `sjm_query_block_id`: the semijoin whose table these inner tables fill.
    fn materialized_id(&self, tab: &JoinTab) -> Option<u32> {
        let nest = self.lex()[tab.materialized_in?].nested_join.as_ref()?;
        Some(nest.query_block_number)
    }

    /// `explain_qep_tab`
    fn qep_tab(&mut self, block: QueryBlockId, join: &Join, i: usize, sorting: &mut (bool, bool)) {
        let tab = &join.tabs[join.best_ref[i]];
        if tab.position.is_none() {
            return;
        }
        let hierarchical = self.fmt.is_hierarchical();
        if tab.flush_weedout.is_some() {
            self.begin(Ctx::DuplicatesWeedout);
        }
        let exec = tab.sj_mat_exec.as_ref();
        let ctx = match exec {
            Some(_) => Ctx::Materialization,
            None => Ctx::QepTab,
        };
        self.begin(ctx);
        self.id_and_type(block, true);
        if let Some(id) = self.materialized_id(tab) {
            let row = self.fmt.entry();
            (row.id, row.select_type, row.is_top) = (Some(id), "MATERIALIZED", false);
            (row.is_dependent, row.is_uncacheable) = (false, false);
        }
        self.table_columns(block, join, i, sorting);
        let table = tab.table();
        let id = self.lex()[table].derived.map_or(0, |d| {
            let first = self.lex()[d].query_blocks[0];
            self.lex()[first].select_number
        });
        let row = self.fmt.entry();
        row.query_block_id = id;
        if exec.is_some() {
            row.rows = tab.keyuse.map(|_| 1);
        }
        self.fmt.flush_entry();
        self.mark_subqueries(tab.condition);
        if let Some(SemijoinMatExec {
            inner_table_index,
            table_count,
            ..
        }) = exec.filter(|_| hierarchical)
        {
            for inner in *inner_table_index..inner_table_index + table_count {
                self.qep_tab(block, join, inner, sorting);
            }
        }
        self.fmt.end_context(ctx);
        if tab.check_weedout.is_some() {
            self.fmt.end_context(Ctx::DuplicatesWeedout);
        }
    }

    /// The columns of the row of a table in a join.
    fn table_columns(&mut self, block: QueryBlockId, join: &Join, i: usize, sorting: &mut (bool, bool)) {
        let tab = &join.tabs[join.best_ref[i]];
        let table = tab.table();
        let name = self.table_name(table);
        let share = self.r.tables[table].share.clone();
        let names = |keys: u64| {
            let named = share.keys.iter().enumerate().filter(move |(i, _)| keys >> i & 1 != 0);
            named.map(|(_, k)| k.name.to_string()).collect()
        };
        let own = self.lex()[block].master.and_then(|e| self.lex()[e].engine.as_ref());
        let join_type = match own.filter(|e| !e.is_hash && e.table == table) {
            Some(engine) if engine.join_type == JoinType::EqRef => "unique_subquery",
            Some(_) => "index_subquery",
            None => join_type_text(tab.join_type),
        };
        let parts = tab.lookup.items.iter().take(tab.lookup.key_parts as usize).enumerate();
        let reference = parts
            .map(|(i, &item)| tab.lookup.reference(self.r.items, item, i))
            .collect();
        let (command, _) = self.command_type();
        let t = &self.lex()[table];
        let mod_type = match command {
            ModType::Update if t.updated => ModType::Update,
            ModType::Delete if t.deleted => ModType::Delete,
            _ => ModType::None,
        };
        let partitions = self.partitions(table);
        let row = self.fmt.entry();
        row.table_name = Some(name);
        row.partitions = partitions;
        row.join_type = Some(join_type);
        row.possible_keys = names(tab.keys | tab.quick.possible_keys);
        row.reference = reference;
        row.mod_type = mod_type;
        let has_range = tab.range_scan.is_some() && tab.use_quick != QuickType::DynamicRange;
        let mut used_key = None;
        if tab.lookup.key_parts > 0 {
            let key = tab.lookup.key.expect("it has parts");
            self.key_and_len_index(table, key, tab.lookup.key_length, tab.lookup.key_parts);
            used_key = Some(key);
        } else if matches!(tab.join_type, JoinType::IndexScan | JoinType::Ft) {
            let key = &share.keys[tab.index as usize];
            self.key_and_len_index(table, tab.index, key.key_length, key.user_defined_key_parts.into());
            used_key = Some(tab.index);
        } else if has_range {
            let range = &tab.range_scan.as_ref().expect("just asked").kind;
            self.key_and_len_quick(table, range);
            used_key = used_index(range);
        }
        self.rows_and_filtered(tab, table);
        self.join_extra(block, join, i, used_key, sorting);
    }

    /// `explain_rows_and_filtered`
    fn rows_and_filtered(&mut self, tab: &JoinTab, table: TableId) {
        // `rec_buff_length`, with MI_UNIQUE_HASH_LENGTH for a temporary table.
        let extra = if self.lex()[table].is_base_table() { 1 } else { 5 };
        let length = f64::from((self.r.tables[table].share.reclength + extra).next_multiple_of(8));
        let p = tab.pos();
        let row = self.fmt.entry();
        row.rows = Some(p.rows_fetched as u64);
        row.filtered = Some(match p.rows_fetched != 0.0 {
            true => (100.0 * f64::from(p.filter_effect)) as f32,
            false => 0.0,
        });
        row.prefix_rows = Some(p.prefix_rowcount as u64);
        row.cond_cost = Some(row_evaluate_cost(p.prefix_rowcount).max(0.0));
        row.read_cost = Some(p.read_cost.max(0.0));
        row.prefix_cost = Some(p.prefix_cost);
        row.data_size_query = Some(human_readable_num_bytes(p.prefix_rowcount * length));
    }

    /// `explain_key_and_len_index`
    fn key_and_len_index(&mut self, table: TableId, key: u32, length: u32, parts: u32) {
        let share = self.r.tables[table].share.clone();
        let info = &share.keys[key as usize];
        let names = info.key_part.iter().take(parts as usize);
        let names = names
            .map(|p| self.r.field_name_or_expression(table, p.field_index))
            .collect();
        let row = self.fmt.entry();
        row.key_parts = names;
        row.key = Some(info.name.to_string());
        row.key_len = Some(length.to_string());
    }

    /// `explain_key_and_len_quick`
    fn key_and_len_quick(&mut self, table: TableId, range: &AccessPathKind) {
        let share = self.r.tables[table].share.clone();
        if let Some(key) = used_index(range) {
            let info = &share.keys[key as usize];
            let parts = info.key_part.iter().take(used_key_parts(range) as usize);
            let names = parts
                .map(|p| self.r.field_name_or_expression(table, p.field_index))
                .collect();
            self.fmt.entry().key_parts = names;
        }
        let (mut keys, mut lengths) = (Vec::new(), Vec::new());
        add_keys_and_lengths(range, &self.r.tables[table], &mut |key, length| {
            keys.push(share.keys[key as usize].name.to_string());
            lengths.push(length.to_string());
        });
        let row = self.fmt.entry();
        row.key = Some(keys.join(","));
        row.key_len = Some(lengths.join(","));
    }

    /// `Lazy_condition`. The subqueries in it have been optimized before.
    fn print_condition(&self, condition: ItemId) -> String {
        let mut out = Vec::new();
        let mut p = Printer::new(self.r.items, self.r.thd, &mut out, QT_SHOW_SELECT_NUMBER);
        self.r.lex.print_item(&mut p, condition);
        text(&out)
    }

    /// `explain_extra_common`
    fn extra_common(&mut self, t: &TableUse) {
        let hierarchical = self.fmt.is_hierarchical();
        if let Some(pushed) = t.pushed_condition {
            let text = match hierarchical {
                true => self.print_condition(pushed),
                false => String::new(),
            };
            self.push_extra_with(ExtraTag::UsingIndexCondition, text);
        }
        if let Some(
            AccessPathKind::IndexMerge(_) | AccessPathKind::RowIdIntersection(_) | AccessPathKind::RowIdUnion(_),
        ) = t.range
        {
            let text = info_string(t.range.expect("just asked"), &self.r.tables[t.table]);
            match hierarchical {
                true => self.fmt.entry().key = Some(text),
                false => self.push_extra_with(ExtraTag::Using, text),
            }
        }
        if self.lex()[t.table].table_function.is_some() {
            self.push_extra_with(ExtraTag::TableFunction, "json_table".into());
            self.push_extra(ExtraTag::UsingTemporary);
        }
        if let Some(keys) = t.dynamic_range {
            self.push_extra_with(ExtraTag::RangeCheckedForEachRecord, format!("index map: 0x{keys:X}"));
        } else if let Some(condition) = t.condition {
            match hierarchical {
                true => self.fmt.entry().attached_condition = Some(self.print_condition(condition)),
                false => self.push_extra(ExtraTag::UsingWhere),
            }
        }
        let scan = match t.range {
            Some(AccessPathKind::IndexRangeScan(scan)) => Some(scan),
            _ => None,
        };
        if t.reversed_access || scan.is_some_and(|s| s.reverse) {
            self.push_extra(ExtraTag::BackwardScan);
        }
        if t.not_exists {
            self.push_extra(ExtraTag::NotExists);
        }
        if scan.is_some_and(|s| s.shows_mrr()) {
            self.push_extra(ExtraTag::UsingMrr);
        }
    }

    /// `Explain_join::explain_extra`
    fn join_extra(&mut self, block: QueryBlockId, join: &Join, i: usize, key: Option<u32>, sorting: &mut (bool, bool)) {
        let tab = &join.tabs[join.best_ref[i]];
        let table = tab.table();
        let rows = tab.pos().rows_fetched;
        let hierarchical = self.fmt.is_hierarchical();
        match tab.join_type {
            JoinType::System if rows == 0.0 => self.push_extra(ExtraTag::ConstRowNotFound),
            JoinType::Const if rows == 0.0 => self.push_extra(ExtraTag::UniqueRowNotFound),
            JoinType::Const if rows == 1.0 && self.r.tables[table].null_row => {
                self.push_extra(ExtraTag::ImpossibleOnCondition);
            }
            _ => {
                let range = tab.range_scan.as_ref().map(|r| &r.kind);
                let range = range.filter(|_| tab.use_quick != QuickType::DynamicRange);
                let range = range.filter(|_| matches!(tab.join_type, JoinType::Range | JoinType::IndexMerge));
                let pushed = match range {
                    Some(AccessPathKind::IndexRangeScan(scan)) => scan.index_condition,
                    _ => tab.lookup.index_condition,
                };
                self.extra_common(&TableUse {
                    table,
                    range,
                    condition: tab.condition,
                    dynamic_range: (tab.use_quick == QuickType::DynamicRange).then_some(tab.keys),
                    reversed_access: tab.reversed_access,
                    pushed_condition: pushed,
                    not_exists: join.not_exists_optimize.contains(&table) && tab.first_inner.is_some(),
                });
                if tab.join_type == JoinType::Ft
                    && self.r.tables[table].state.cached_table_flags & handler::HA_CAN_FULLTEXT_HINTS != 0
                {
                    let func = tab.ft_func.and_then(|f| self.r.items.as_match(f));
                    let hints = ft_hints(&func.expect("the plan has chosen it").hints.get());
                    if !hints.is_empty() {
                        self.push_extra_with(ExtraTag::FtHints, hints);
                    }
                }
                let t = &self.lex()[table];
                let covering = match key {
                    Some(k) if t.uses_materialization() && tab.sj_mat_exec.is_none() => {
                        let open = &self.r.tables[table];
                        let parts = open.share.keys[k as usize].user_parts();
                        let used = (0..open.share.fields.len() as u16).filter(|&i| open.read_set.is_set(i.into()));
                        used.into_iter().all(|i| parts.iter().any(|p| p.field_index == i))
                    }
                    Some(k) => t.covering_keys >> k & 1 != 0,
                    None => false,
                };
                match range {
                    Some(AccessPathKind::GroupIndexSkipScan(scan)) if covering => {
                        let how = if scan.is_index_scan { "scanning" } else { "" };
                        self.push_extra_with(ExtraTag::UsingIndexForGroupBy, how.into());
                    }
                    Some(AccessPathKind::IndexSkipScan(_)) if covering => {
                        self.push_extra(ExtraTag::UsingIndexForSkipScan)
                    }
                    Some(AccessPathKind::RowIdIntersection(scan)) if !scan.retrieve_full_rows => {
                        self.push_extra(ExtraTag::UsingIndex);
                    }
                    _ if covering => self.push_extra(ExtraTag::UsingIndex),
                    _ => {}
                }
                let (need_tmp_table, need_sort) = std::mem::take(sorting);
                if need_tmp_table && !hierarchical {
                    self.push_extra(ExtraTag::UsingTemporary);
                }
                if need_sort && !hierarchical {
                    self.push_extra(ExtraTag::UsingFilesort);
                }
                if tab.not_used_in_distinct && self.flags_of(block, join, SortClause::Distinct).exists {
                    self.push_extra(ExtraTag::Distinct);
                }
                if tab.loose_scan.is_some() {
                    self.push_extra(ExtraTag::LooseScan);
                }
                if tab.flush_weedout.is_some() && !hierarchical {
                    self.push_extra(ExtraTag::StartTemporary);
                }
                if tab.check_weedout.is_some() {
                    if !hierarchical {
                        self.push_extra(ExtraTag::EndTemporary);
                    }
                } else if let Some(back) = tab.firstmatch_return {
                    let name = back.map(|i| self.table_name(join.tabs[join.best_ref[i]].table()));
                    self.push_extra_with(ExtraTag::FirstMatch, name.unwrap_or_default());
                }
                let depending = self.lateral_tables_of(join, i);
                if !depending.is_empty() {
                    self.push_extra_with(ExtraTag::Rematerialize, depending.join(","));
                }
                if tab.lookup.has_guarded_conds() {
                    self.push_extra(ExtraTag::FullScanOnNullKey);
                }
                match tab.use_join_cache {
                    JoinCache::None => {}
                    JoinCache::Bnl => self.push_extra_with(ExtraTag::UsingJoinBuffer, "hash join".into()),
                    JoinCache::Bka => self.push_extra_with(ExtraTag::UsingJoinBuffer, "Batched Key Access".into()),
                }
            }
        }
        if hierarchical {
            let open = &self.r.tables[table];
            let used = |&i: &u16| open.read_set.is_set(i.into()) || open.write_set.is_set(i.into());
            let columns: Vec<u16> = (0..open.share.fields.len() as u16).filter(used).collect();
            let names = columns.iter().map(|&i| self.r.field_name_or_expression(table, i));
            self.fmt.entry().used_columns = names.collect();
        }
    }

    /// `lateral_derived_tables_depend_on_me`: the tables that are made again for each row of this one, the last they depend on.
    fn lateral_tables_of(&self, join: &Join, i: usize) -> Vec<String> {
        let map = |i: usize| self.lex()[join.tabs[join.best_ref[i]].table()].map;
        let mut found = Vec::new();
        for k in i + 1..join.primary_tables {
            let table = join.tabs[join.best_ref[k]].table();
            let Some(deps) = self.lex()[table].derived.map(|d| self.lex()[d].m_lateral_deps) else {
                continue;
            };
            if (join.const_tables..k).rev().find(|&p| map(p) & deps != 0) == Some(i) {
                found.push(self.table_name(table));
            }
        }
        found
    }

    /// `Explain_table`
    fn changed_table(&mut self, block: QueryBlockId, plan: &ModificationPlan) {
        let table = plan.table;
        self.send(block, Ctx::Join, None, |e| {
            let has_order = e.lex()[block].is_ordered();
            let hierarchical = e.fmt.is_hierarchical();
            let flags = SortFlags {
                exists: true,
                using_filesort: plan.need_sort,
                using_tmptable: !plan.used_key_is_modified && plan.need_tmp_table,
            };
            if has_order {
                e.fmt.begin_context(Ctx::OrderBy, None, flags);
            }
            e.begin(Ctx::QepTab);
            e.id_and_type(block, true);
            let range = plan.range_scan.as_ref().map(|r| &r.kind);
            let join_type = match range {
                Some(range) => calc_join_type(range),
                None if plan.key.is_some() => JoinType::IndexScan,
                None => JoinType::All,
            };
            e.fmt.entry().message = plan.message;
            let alias = String::from_utf8_lossy(&e.lex()[table].alias).into_owned();
            let share = e.r.tables[table].share.clone();
            let keys = share.keys.iter().enumerate();
            let keys = keys.filter(|(i, _)| plan.possible_keys >> i & 1 != 0);
            let partitions = e.partitions(table);
            let row = e.fmt.entry();
            row.mod_type = plan.mod_type;
            row.table_name = Some(alias);
            row.partitions = partitions;
            row.join_type = Some(join_type_text(join_type));
            row.possible_keys = keys.map(|(_, k)| k.name.to_string()).collect();
            if let Some(range) = range {
                row.reference = vec!["const".into(); used_key_parts(range) as usize];
                e.key_and_len_quick(table, range);
            } else if let Some(key) = plan.key {
                let info = &share.keys[key as usize];
                e.key_and_len_index(table, key, info.key_length, info.user_defined_key_parts.into());
            }
            if !matches!(plan.mod_type, ModType::Insert | ModType::Replace) {
                let row = e.fmt.entry();
                (row.rows, row.filtered) = (Some(plan.examined_rows), Some(100.0));
            }
            if plan.message.is_none() {
                e.extra_common(&TableUse {
                    table,
                    range,
                    condition: plan.condition,
                    dynamic_range: None,
                    reversed_access: false,
                    pushed_condition: None,
                    not_exists: false,
                });
                if plan.need_tmp_table && (!hierarchical || plan.used_key_is_modified) {
                    let why = if hierarchical { "for update" } else { "" };
                    e.push_extra_with(ExtraTag::UsingTemporary, why.into());
                }
                if plan.need_sort && !hierarchical {
                    e.push_extra(ExtraTag::UsingFilesort);
                }
            }
            e.fmt.flush_entry();
            e.mark_subqueries(e.lex()[block].where_cond);
            e.fmt.end_context(Ctx::QepTab);
            if has_order {
                e.fmt.end_context(Ctx::OrderBy);
            }
        });
    }
}

impl Resolver<'_> {
    /// `get_field_name_or_expression`
    pub(crate) fn field_name_or_expression(&self, table: TableId, index: u16) -> String {
        let field = &self.tables[table].share.fields[index as usize];
        let gcol = field
            .gcol_info
            .as_ref()
            .filter(|_| field.is_field_for_functional_index());
        match gcol {
            Some(gcol) => text(&gcol.expr),
            None => field.field_name.to_string(),
        }
    }
}

/// `calc_join_type`
pub(crate) fn calc_join_type(range: &AccessPathKind) -> JoinType {
    match range {
        AccessPathKind::IndexRangeScan(_)
        | AccessPathKind::IndexSkipScan(_)
        | AccessPathKind::GroupIndexSkipScan(_) => JoinType::Range,
        _ => JoinType::IndexMerge,
    }
}

/// `used_index`
pub(crate) fn used_index(range: &AccessPathKind) -> Option<u32> {
    match range {
        AccessPathKind::IndexRangeScan(scan) => Some(scan.index),
        AccessPathKind::IndexSkipScan(scan) => Some(scan.index),
        AccessPathKind::GroupIndexSkipScan(scan) => Some(scan.index),
        _ => None,
    }
}

/// `get_used_key_parts`
pub(crate) fn used_key_parts(range: &AccessPathKind) -> u32 {
    match range {
        AccessPathKind::IndexRangeScan(scan) => scan.num_used_key_parts,
        AccessPathKind::IndexSkipScan(scan) => scan.num_used_key_parts,
        AccessPathKind::GroupIndexSkipScan(scan) => scan.num_used_key_parts,
        _ => 0,
    }
}

/// `add_keys_and_lengths`
fn add_keys_and_lengths(range: &AccessPathKind, table: &Table, add: &mut dyn FnMut(u32, u32)) {
    match range {
        AccessPathKind::IndexRangeScan(scan) => {
            let length = |r: &QuickRange| r.min_key.len().max(r.max_key.len()) as u32;
            add(scan.index, scan.ranges.iter().map(length).max().unwrap_or(0));
        }
        AccessPathKind::IndexSkipScan(scan) => add(scan.index, scan.max_used_key_length),
        AccessPathKind::GroupIndexSkipScan(scan) => add(scan.index, scan.max_used_key_length),
        _ => merged_paths(range, table)
            .iter()
            .for_each(|child| add_keys_and_lengths(&child.kind, table, add)),
    }
}

/// The paths of which one that merges indexes consists, as EXPLAIN shows them: the clustered primary key last.
pub(crate) fn merged_paths<'a>(range: &'a AccessPathKind, table: &Table) -> Vec<&'a AccessPath> {
    match range {
        AccessPathKind::IndexMerge(merge) => {
            let is_primary = |path: &&AccessPath| {
                table.file.primary_key_is_clustered() && used_index(&path.kind) == Some(table.share.primary_key)
            };
            let (primary, mut others): (Vec<_>, Vec<_>) = merge.children.iter().partition(is_primary);
            others.extend(primary);
            others
        }
        AccessPathKind::RowIdIntersection(merge) => merge.children.iter().chain(&merge.cpk_child).collect(),
        AccessPathKind::RowIdUnion(merge) => merge.children.iter().collect(),
        _ => Vec::new(),
    }
}

/// `add_info_string`
fn info_string(range: &AccessPathKind, table: &Table) -> String {
    let what = match range {
        AccessPathKind::IndexMerge(_) => "sort_union",
        AccessPathKind::RowIdIntersection(_) => "intersect",
        AccessPathKind::RowIdUnion(_) => "union",
        _ => {
            let key = used_index(range).expect("it reads one index");
            return table.share.keys[key as usize].name.clone();
        }
    };
    let paths = merged_paths(range, table);
    let names: Vec<_> = paths.iter().map(|path| info_string(&path.kind, table)).collect();
    format!("{what}({})", names.join(","))
}

/// `get_fields_used`
pub(crate) fn get_fields_used(path: &AccessPath, table: &Table, used: &mut Bitmap) {
    if let Some(key) = used_index(&path.kind) {
        let parts = &table.share.keys[key as usize].key_part[..used_key_parts(&path.kind) as usize];
        parts.iter().for_each(|p| used.set(p.field_index.into()));
    }
    for path in merged_paths(&path.kind, table) {
        get_fields_used(path, table, used);
    }
}
