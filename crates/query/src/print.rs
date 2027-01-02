// Copyright (c) 2000, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_lex.cc (Query_expression::print, Query_block::print, Table_ref::print), sql/query_term.cc (print_order),
// sql/item_subselect.cc (print), sql/window.cc (print), sql/parse_tree_nodes.cc (PT_with_clause::print).

//! A query written back as text: the definition of a view, and the note of EXPLAIN.

use crate::sql_lex::*;
use crate::{JoinType, SubqueryEngine};
use handler::{MdlType, ThrLockType};
use item::{
    BoolTest, EvalContext, ExprServices, Functype, ItemField, ItemId, ItemKind, ItemSubselect, NoServices, Printer,
    QT_DERIVED_TABLE_ONLY_ALIAS, QT_IGNORE_QB_NAME, QT_NO_DATA_EXPANSION, QT_NO_DB, QT_NO_DEFAULT_DB,
    QT_NORMALIZED_FORMAT, QT_ONLY_QB_NAME, QT_SHOW_SELECT_NUMBER, QT_SUBSELECT_AS_ONLY_SELECT_NUMBER, QueryBlockId,
    QueryExpressionId, SubqueryStrategy, SubselectKind, TableId,
};
use parser::{
    INDEX_HINT_MASK_ALL, INDEX_HINT_MASK_GROUP, INDEX_HINT_MASK_JOIN, INDEX_HINT_MASK_ORDER, IndexHint, IndexHintType,
    WindowBorderType, WindowFrameUnit,
};
use session::query_options::*;
use session::{Reported, Sqlcom};
use strings::{my_charset_utf8mb3_bin, my_charset_utf8mb3_general_ci as system_charset_info};

/// Puts the texts of subqueries and windows into those of expressions.
struct OfLex<'a>(&'a Lex);

impl OfLex<'_> {
    /// `subselect_indexsubquery_engine::print`, `subselect_hash_sj_engine::print`
    fn print_engine(&self, p: &mut Printer, _: ItemId, query: QueryExpressionId, engine: &SubqueryEngine) {
        if engine.is_hash {
            p.text(" <materialize> (");
            self.0.print_expression(p, query);
            p.text(" ), ");
        }
        p.text(match engine.join_type {
            JoinType::EqRef => "<primary_index_lookup>(",
            _ => "<index_lookup>(",
        });
        p.item(engine.lookup.items[0]);
        p.text(" in ");
        p.bytes(&engine.table_name);
        p.text(" on ");
        p.text(&engine.key_name);
        if engine.join_type == JoinType::RefOrNull {
            p.text(" checking NULL");
        }
        for (what, item) in [(" where ", engine.cond), (" having ", engine.having)] {
            if let Some(item) = item {
                p.text(what);
                p.item(item);
            }
        }
        p.text(")");
    }
}

impl ExprServices for OfLex<'_> {
    fn exec_subquery(&self, cx: &mut EvalContext, query: QueryExpressionId, item: ItemId) -> Result<bool, Reported> {
        NoServices.exec_subquery(cx, query, item)
    }

    /// `Item_subselect::print` and those of its subclasses
    fn print_subquery(&self, p: &mut Printer, id: ItemId, s: &ItemSubselect) {
        let transform = s.value_transform;
        let by_exists = matches!(s.strategy, SubqueryStrategy::In2ExistsOrMat | SubqueryStrategy::Exists);
        let in_optimizer = by_exists || s.strategy == SubqueryStrategy::Materialization;
        // `Item_in_optimizer::print`
        if let SubselectKind::In { left } | SubselectKind::AllAny { left, .. } = s.kind
            && in_optimizer
        {
            p.text("<in_optimizer>(");
            p.item(left);
            p.text(",");
        }
        let mut closing = "";
        match s.kind {
            SubselectKind::SingleRow => {
                if let Some(how) = s.max_min {
                    p.text(if how.is_max { "<max>" } else { "<min>" });
                }
            }
            SubselectKind::Exists => {
                if matches!(transform, BoolTest::IsFalse | BoolTest::Negated | BoolTest::NotTrue) {
                    p.text("(not ");
                    closing = ")";
                }
                p.text("exists");
            }
            SubselectKind::In { left } => {
                let negated = transform == BoolTest::Negated || s.implicit_is_op && transform == BoolTest::IsFalse;
                if by_exists {
                    if negated {
                        p.text("not ");
                    }
                    p.text("<exists>");
                } else {
                    p.item(left);
                    p.text(if negated { " not in " } else { " in " });
                }
            }
            SubselectKind::AllAny { .. } if by_exists => p.text("<exists>"),
            SubselectKind::AllAny { left, op, all } => {
                p.item(left);
                p.text(match op {
                    Functype::Eq => " = ",
                    Functype::Ne => " <> ",
                    Functype::Lt => " < ",
                    Functype::Le => " <= ",
                    Functype::Gt => " > ",
                    Functype::Ge => " >= ",
                    _ => unreachable!("only comparisons take ALL and ANY"),
                });
                p.text(if all { "all " } else { "any " });
            }
        }
        p.text("(");
        if p.has(QT_SUBSELECT_AS_ONLY_SELECT_NUMBER) {
            let first = self.0[s.query].query_blocks[0];
            p.text(&format!("select #{}", self.0[first].select_number));
        } else if let Some(engine) = &self.0[s.query].engine {
            self.print_engine(p, id, s.query, engine);
        } else {
            self.0.print_expression(p, s.query);
        }
        p.text(")");
        p.text(closing);
        if matches!(s.kind, SubselectKind::In { .. }) && !s.implicit_is_op && s.ignore_unknown() {
            p.text(" ");
            p.text(transform.name());
        }
        if in_optimizer && matches!(s.kind, SubselectKind::In { .. } | SubselectKind::AllAny { .. }) {
            p.text(")");
        }
    }

    /// `Item_field::print`: the value of a column whose table was found to be a constant.
    fn print_const_field(&self, p: &mut Printer, field: &ItemField) -> bool {
        let value = field
            .table
            .and_then(|t| self.0.const_values.get(&(t, field.field_index)));
        match value {
            Some(Some(value)) => {
                p.text("'");
                p.bytes(value);
                p.text("'");
            }
            Some(None) => p.text("NULL"),
            None => return false,
        }
        true
    }

    /// `Window::print`
    fn print_window(&self, p: &mut Printer, window: u32) {
        let w = &self.0.windows[window as usize];
        match &w.name {
            Some(name) => p.identifier(name),
            None => self.0.print_window(p, w),
        }
    }
}

/// `print_derived_column_names`
fn print_derived_column_names(p: &mut Printer, names: &[Box<[u8]>]) {
    p.text(" (");
    for (i, name) in names.iter().enumerate() {
        p.text(if i > 0 { "," } else { "" });
        p.identifier(name);
    }
    p.text(")");
}

/// `Index_hint::print`
fn print_index_hint(p: &mut Printer, hint: &IndexHint) {
    p.text(match hint.hint_type {
        IndexHintType::Ignore => "IGNORE INDEX",
        IndexHintType::Use => "USE INDEX",
        IndexHintType::Force => "FORCE INDEX",
    });
    p.text(match hint.clause {
        INDEX_HINT_MASK_JOIN => " FOR JOIN",
        INDEX_HINT_MASK_ORDER => " FOR ORDER BY",
        INDEX_HINT_MASK_GROUP => " FOR GROUP BY",
        INDEX_HINT_MASK_ALL => "",
        _ => "",
    });
    p.text(" (");
    match &hint.key_name {
        Some(name) if system_charset_info.strnncoll(name, b"PRIMARY", false) == 0 => p.text("PRIMARY"),
        Some(name) => p.identifier(name),
        None => {}
    }
    p.text(")");
}

/// `print_select_options`
fn print_select_options(p: &mut Printer, options: u64) {
    for (option, text) in [
        (SELECT_STRAIGHT_JOIN, "straight_join "),
        (SELECT_HIGH_PRIORITY, "high_priority "),
        (SELECT_DISTINCT, "distinct "),
        (SELECT_SMALL_RESULT, "sql_small_result "),
        (SELECT_BIG_RESULT, "sql_big_result "),
        (OPTION_BUFFER_RESULT, "sql_buffer_result "),
        (OPTION_FOUND_ROWS, "sql_calc_found_rows "),
    ] {
        p.text(if options & option != 0 { text } else { "" });
    }
}

impl Lex {
    /// The text of a subquery for whoever prints an expression on its own.
    pub(crate) fn print_subquery(&self, p: &mut Printer, item: ItemId, subselect: &ItemSubselect) {
        OfLex(self).print_subquery(p, item, subselect);
    }

    /// `Query_expression::print` with the subqueries in it. `p.services` need not be set.
    pub fn print(&self, p: &mut Printer, expression: QueryExpressionId) {
        self.with_services(p, |inner| self.print_expression(inner, expression));
    }

    /// `Item::print` with the subqueries in it.
    pub(crate) fn print_item(&self, p: &mut Printer, item: ItemId) {
        self.with_services(p, |inner| inner.item(item));
    }

    fn with_services(&self, p: &mut Printer, print: impl FnOnce(&mut Printer)) {
        let services = OfLex(self);
        let mut inner = Printer {
            items: p.items,
            out: p.out,
            query_type: p.query_type,
            quote: p.quote,
            quote_only_if_needed: p.quote_only_if_needed,
            default_db: p.default_db,
            services: Some(&services),
        };
        print(&mut inner);
    }

    /// `Query_expression::print`
    fn print_expression(&self, p: &mut Printer, expression: QueryExpressionId) {
        if let Some(with) = self[expression].with_clause {
            self.print_with(p, &self.with_clauses[with as usize]);
        }
        let term = self[expression].query_term.expect("the query expression is complete");
        if self.is_simple(expression) {
            self.print_block(p, self[term].query_block);
        } else {
            self.print_set_operation(p, term, 0);
        }
    }

    /// `PT_with_clause::print`, `PT_common_table_expr::print`
    fn print_with(&self, p: &mut Printer, with: &WithClause) {
        let mut first = true;
        for element in &with.list {
            // One that no reference keeps as a query of its own is not told.
            let query = |&&t: &&TableId| !self[t].is_merged() && self[t].derived.is_some();
            let Some(&table) = element.references.iter().find(query) else {
                continue;
            };
            p.text(match (first, with.recursive) {
                (true, true) => "with recursive ",
                (true, false) => "with ",
                (false, _) => ", ",
            });
            first = false;
            p.identifier(&element.name);
            if !element.column_names.is_empty() {
                print_derived_column_names(p, &element.column_names);
            }
            p.text(" as (");
            self.print_expression(p, self[table].derived.expect("just looked at"));
            p.text(")");
        }
        p.text(if first { "" } else { " " });
    }

    /// `print_set_operation`
    fn print_set_operation(&self, p: &mut Printer, term: QueryTermId, level: u32) {
        let t = &self[term];
        let block = &self[t.query_block];
        if t.term_type == QueryTermType::QueryBlock {
            let parens = block.has_limit() || block.is_ordered();
            p.text(if parens { "(" } else { "" });
            self.print_block(p, t.query_block);
            p.text(if parens { ")" } else { "" });
            return;
        }
        p.text(if level > 0 { "(" } else { "" });
        for (i, &child) in t.children.iter().enumerate() {
            self.print_set_operation(p, child, level + 1);
            if i + 1 < t.children.len() {
                p.text(match t.term_type {
                    QueryTermType::Union => " union ",
                    QueryTermType::Intersect => " intersect ",
                    QueryTermType::Except => " except ",
                    QueryTermType::Unary | QueryTermType::QueryBlock => unreachable!("it has one operand"),
                });
                p.text(if i + 1 > t.last_distinct { "all " } else { "" });
            }
        }
        if block.is_ordered() {
            p.text(" order by ");
            self.print_order(p, &block.order_list);
        }
        self.print_limit(p, t.query_block);
        p.text(if level > 0 { ")" } else { "" });
    }

    /// `Query_term::print_order`, `Item::print_for_order`
    fn print_order(&self, p: &mut Printer, list: &[Order]) {
        for (i, order) in list.iter().enumerate() {
            p.text(if i > 0 { "," } else { "" });
            let item = p.items.slot(order.item);
            let item = *self.expressions_of_gc_items.get(&item).unwrap_or(&item);
            if p.has(QT_NORMALIZED_FORMAT) {
                p.text("?");
            } else if let Some(alias) = &order.used_alias {
                p.identifier(alias);
            } else if matches!(&p.items[item].kind, ItemKind::Literal(l) if !l.typed && matches!(l.value, item::CachedValue::Int(_)))
            {
                // A number would mean a column of the select list.
                p.text("''");
            } else {
                p.item(item);
            }
            p.text(if order.direction == OrderDirection::Desc {
                " desc"
            } else {
                ""
            });
        }
    }

    /// `Query_block::print_limit`
    fn print_limit(&self, p: &mut Printer, block: QueryBlockId) {
        let b = &self[block];
        let expression = b.master.expect("it is part of a query");
        if let Some(item) = self[expression].item
            && self.global_parameters(expression) == block
            && !matches!(&p.items[item].kind, ItemKind::Subselect(s) if s.kind == SubselectKind::SingleRow)
        {
            return;
        }
        let Some(limit) = b.select_limit.filter(|_| !b.m_internal_limit) else {
            return;
        };
        p.text(" limit ");
        if let Some(offset) = b.offset_limit {
            p.item(offset);
            p.text(",");
        }
        p.item(limit);
    }

    /// `Query_block::print`
    fn print_block(&self, p: &mut Printer, block: QueryBlockId) {
        let b = &self[block];
        if let Some(change) = self.data_change.as_ref().filter(|_| b.select_number == 1) {
            match self.sql_command {
                Sqlcom::Update | Sqlcom::UpdateMulti => return self.print_update(p, block, change),
                Sqlcom::Delete | Sqlcom::DeleteMulti => return self.print_delete(p, block),
                Sqlcom::Insert | Sqlcom::InsertSelect | Sqlcom::Replace | Sqlcom::ReplaceSelect => {
                    return self.print_insert(p, block, change);
                }
                _ => {}
            }
        }
        if let (true, Some(rows)) = (b.is_table_value_constructor, &b.row_value_list) {
            p.text("values ");
            for (i, row) in rows.iter().enumerate() {
                p.text(if i > 0 { ",row(" } else { "row(" });
                p.args(row);
                p.text(")");
            }
            return;
        }
        self.print_query_block(p, block);
    }

    fn lock_type(&self, block: QueryBlockId) -> ThrLockType {
        let first = self[block].table_list.first();
        first.map_or(ThrLockType::ReadDefault, |&t| self[t].lock_type)
    }

    /// What a statement changes, with what selects the rows.
    fn print_changed_table(&self, p: &mut Printer, block: QueryBlockId, print_list: impl FnOnce(&mut Printer)) {
        let b = &self[block];
        match matches!(self.sql_command, Sqlcom::Update | Sqlcom::Delete) {
            true => {
                let table = b.table_list[0];
                self.print_table(p, table);
                print_list(p);
                self.print_join_cond(p, table);
            }
            false => {
                self.print_join(p, &b.table_nest);
                print_list(p);
            }
        }
        self.print_where_cond(p, block);
        if b.is_ordered() {
            p.text(" order by ");
            self.print_order(p, &b.order_list);
        }
        self.print_limit(p, block);
    }

    /// `Query_block::print_update`
    fn print_update(&self, p: &mut Printer, block: QueryBlockId, change: &DataChange) {
        p.text("update ");
        self.print_hints(p, block);
        let low = self.lock_type(block) == ThrLockType::WriteLowPriority;
        p.text(if low { "low_priority " } else { "" });
        p.text(if self.ignore { "ignore " } else { "" });
        self.print_changed_table(p, block, |p| {
            p.text(" set ");
            print_update_list(p, change);
        });
    }

    /// `Query_block::print_delete`
    fn print_delete(&self, p: &mut Printer, block: QueryBlockId) {
        let b = &self[block];
        p.text("delete ");
        self.print_hints(p, block);
        let low = b
            .table_list
            .first()
            .is_some_and(|&t| self[t].mdl_type == MdlType::SharedWriteLowPrio);
        p.text(if low { "low_priority " } else { "" });
        p.text(if b.active_options & OPTION_QUICK != 0 {
            "quick "
        } else {
            ""
        });
        p.text(if self.ignore { "ignore " } else { "" });
        if self.sql_command == Sqlcom::DeleteMulti {
            let changed = b.leaf_tables.iter().filter(|&&t| self[t].deleted);
            for (i, &table) in changed.enumerate() {
                p.text(if i > 0 { ", " } else { "" });
                let t = &self[table];
                if !p.has(QT_NO_DB) && !(p.has(QT_NO_DEFAULT_DB) && p.default_db == Some(&*t.db)) {
                    p.identifier(&t.db);
                    p.text(".");
                }
                p.identifier(&t.table_name);
            }
            p.text(" ");
        }
        p.text("from ");
        self.print_changed_table(p, block, |_| ());
    }

    /// `Query_block::print_insert`
    fn print_insert(&self, p: &mut Printer, block: QueryBlockId, change: &DataChange) {
        p.text(if self.replaces { "replace " } else { "insert " });
        // That of the query block comes with its SELECT.
        let query_type = p.query_type;
        p.query_type |= QT_IGNORE_QB_NAME;
        self.print_hints(p, block);
        p.query_type = query_type;
        p.text(match self.insert_table.map(|t| self[t].lock_type) {
            Some(ThrLockType::WriteLowPriority) => "low_priority ",
            Some(ThrLockType::Write) => "high_priority ",
            _ => "",
        });
        p.text(if self.ignore { "ignore " } else { "" });
        p.text("into ");
        if let Some(table) = self.insert_table_leaf {
            self.print_table(p, table);
        }
        if !change.insert_field_list.is_empty() {
            p.text(" (");
            p.args(&change.insert_field_list);
            p.text(")");
        }
        p.text(" ");
        if matches!(self.sql_command, Sqlcom::Insert | Sqlcom::Replace) {
            p.text("values ");
            for (i, row) in change.insert_many_values.iter().enumerate() {
                p.text(if i > 0 { ",(" } else { "(" });
                p.args(row);
                p.text(")");
            }
        } else {
            p.query_type |= QT_ONLY_QB_NAME;
            self.print_query_block(p, block);
            p.query_type = query_type;
        }
        if !change.update_field_list.is_empty() {
            p.text(" on duplicate key update ");
            print_update_list(p, change);
        }
    }

    /// `Query_block::print_where_cond`
    fn print_where_cond(&self, p: &mut Printer, block: QueryBlockId) {
        let b = &self[block];
        // Once the block is optimized the conditions are those of the plan.
        let where_cond = b.join.as_ref().map_or(b.where_cond, |join| join.where_cond);
        let cause = b.join.as_ref().and_then(|join| join.zero_result_cause);
        if cause == Some("Impossible WHERE") {
            p.text(" where false");
        } else if let Some(cond) = where_cond {
            p.text(" where ");
            p.item(cond);
        } else if b.where_cond.is_some() {
            // What was true was taken away.
            p.text(" where true");
        }
    }

    /// `Query_block::print_query_block`
    fn print_query_block(&self, p: &mut Printer, block: QueryBlockId) {
        let b = &self[block];
        if p.has(QT_SHOW_SELECT_NUMBER) {
            p.text(&format!("/* select#{} */ ", b.select_number));
        }
        p.text("select ");
        self.print_hints(p, block);
        print_select_options(p, b.active_options);
        self.print_item_list(p, block);
        if !b.table_nest.is_empty() {
            p.text(" from ");
            self.print_join(p, &b.table_nest);
        } else if b.where_cond.is_some() {
            p.text(" from DUAL ");
        }
        self.print_where_cond(p, block);
        let cause = b.join.as_ref().and_then(|join| join.zero_result_cause);
        if b.is_explicitly_grouped() {
            p.text(match b.olap {
                OlapType::Cube => " group by cube (",
                OlapType::GroupingSets => " group by grouping sets (",
                _ => " group by ",
            });
            self.print_order(p, &b.group_list);
            p.text(match b.olap {
                OlapType::Rollup => " with rollup",
                OlapType::Cube | OlapType::GroupingSets => ")",
                OlapType::Unspecified => "",
            });
        }
        let of_join = b.join.as_ref().map(|j| j.having_for_explain.or(j.having_cond));
        if cause == Some("Impossible HAVING") {
            p.text(" having false");
        } else if let Some(cond) = of_join.unwrap_or(b.having_cond) {
            p.text(" having ");
            p.item(cond);
        }
        let named = b.windows.iter().map(|&w| &self.windows[w as usize]);
        for (i, (w, name)) in named.filter_map(|w| Some((w, w.name.as_ref()?))).enumerate() {
            p.text(if i > 0 { ", " } else { " window " });
            p.identifier(name);
            p.text(" AS ");
            self.print_window(p, w);
        }
        if let Some(cond) = b.qualify_cond {
            p.text(" qualify ");
            p.item(cond);
        }
        if b.is_ordered() {
            p.text(" order by ");
            self.print_order(p, &b.order_list);
        }
        self.print_limit(p, block);
    }

    /// `Query_block::print_item_list`, `Item::print_item_w_name`
    fn print_item_list(&self, p: &mut Printer, block: QueryBlockId) {
        let is_subquery = self[self[block].master.expect("it is part of a query")].item.is_some();
        let visible = self[block].fields.iter().filter(|&&i| !p.items[i].base.hidden);
        for (i, &item) in visible.enumerate() {
            p.text(if i > 0 { "," } else { "" });
            p.item(item);
            if !(is_subquery && p.items[item].base.item_name.is_autogenerated) {
                p.item_name(item);
            }
        }
    }

    /// `print_join`, `print_table_array`: the lists have the last table first.
    fn print_join(&self, p: &mut Printer, tables: &[TableId]) {
        let is_shown = |&&t: &&TableId| {
            let table = &self[t];
            !table.alias.is_empty() && (p.has(QT_NO_DATA_EXPANSION) || !table.optimized_away)
        };
        let shown: Vec<TableId> = tables.iter().rev().filter(is_shown).copied().collect();
        if shown.is_empty() {
            return p.text("dual");
        }
        for (i, &t) in shown.iter().enumerate() {
            let table = &self[t];
            let op = if table.is_aj_nest() {
                " anti join "
            } else if table.is_sj_nest() {
                " semi join "
            } else if table.outer_join {
                " left join "
            } else if i > 0 || table.join_cond.is_some() {
                if table.straight { " straight_join " } else { " join " }
            } else {
                ""
            };
            p.text(if i == 0 && !op.is_empty() {
                "<constant table>"
            } else {
                ""
            });
            p.text(op);
            self.print_table(p, t);
            self.print_hints_of_view(p, t);
            self.print_join_cond(p, t);
        }
    }

    fn print_join_cond(&self, p: &mut Printer, table: TableId) {
        if let Some(cond) = self[table].join_cond {
            p.text(" on(");
            p.item(cond);
            p.text(")");
        }
    }

    /// `Table_ref::print`
    fn print_table(&self, p: &mut Printer, table: TableId) {
        let t = &self[table];
        if let Some(nest) = &t.nested_join {
            p.text("(");
            self.print_join(p, &nest.tables);
            return p.text(")");
        }
        let is_own_query = t.is_derived() && t.common_table_expr.is_none();
        let mut name: &[u8] = &t.table_name;
        if is_own_query && !t.is_merged() {
            if !p.has(QT_DERIVED_TABLE_ONLY_ALIAS) {
                let query = t.derived.expect("it is derived");
                p.text(if self[query].m_lateral_deps != 0 {
                    "lateral ("
                } else {
                    "("
                });
                self.print_expression(p, query);
                p.text(")");
            }
            name = b"";
        } else if let Some(function) = &t.table_function {
            function.print(p);
        } else {
            let is_default = p.has(QT_NO_DEFAULT_DB) && p.default_db == Some(&t.db);
            if !t.db.is_empty() && !p.has(QT_NO_DB) && !is_default {
                p.identifier(&t.db);
                p.text(".");
            }
            p.identifier(&t.table_name);
            if let Some(partitions) = t.partition_names.as_ref().filter(|names| !names.is_empty()) {
                for (i, partition) in partitions.iter().enumerate() {
                    p.text(if i > 0 { "," } else { " PARTITION (" });
                    p.identifier(partition);
                }
                p.text(")");
            }
        }
        let lower_case = session::GLOBAL.lower_case_table_names.get();
        let table_alias_charset = if lower_case != 0 {
            system_charset_info
        } else {
            my_charset_utf8mb3_bin
        };
        if table_alias_charset.strcasecmp(name, &t.alias) != 0 {
            let mut alias = t.alias.to_vec();
            if lower_case == 1 {
                system_charset_info.casedn(&mut alias);
            }
            p.text(" ");
            p.identifier(&alias);
        }
        if let (true, Some(names)) = (is_own_query, &t.derived_column_names) {
            print_derived_column_names(p, names);
        }
        for hint in &t.index_hints {
            p.text(" ");
            print_index_hint(p, hint);
        }
    }

    /// `Window::print` of the definition
    fn print_window(&self, p: &mut Printer, w: &Window) {
        p.text("(");
        if let Some(ancestor) = &w.inherit_from {
            p.identifier(ancestor);
            p.text(" ");
        }
        for (list, text) in [(&w.partition_by, "PARTITION BY "), (&w.order_by, "ORDER BY ")] {
            if !list.is_empty() {
                p.text(text);
                self.print_order(p, list);
                p.text(" ");
            }
        }
        if let Some(frame) = w.frame.as_ref().filter(|f| !f.originally_absent) {
            p.text(match frame.unit {
                WindowFrameUnit::Rows => "ROWS BETWEEN ",
                WindowFrameUnit::Range => "RANGE BETWEEN ",
                WindowFrameUnit::Groups => "GROUPS BETWEEN ",
            });
            print_border(p, &frame.from);
            p.text(" AND ");
            print_border(p, &frame.to);
        }
        p.text(") ");
    }
}

/// `Window::print_border`
fn print_border(p: &mut Printer, border: &WindowBorder) {
    if let Some(value) = border.value {
        p.text(if border.int_type.is_some() { "INTERVAL " } else { "" });
        p.item(value);
        if let Some(interval) = border.int_type {
            p.text(" ");
            p.text(item::item_timefunc::INTERVAL_NAMES[interval as usize]);
            p.text(" ");
        }
    }
    p.text(match border.border_type {
        WindowBorderType::CurrentRow => "CURRENT ROW",
        WindowBorderType::ValuePreceding => " PRECEDING",
        WindowBorderType::ValueFollowing => " FOLLOWING",
        WindowBorderType::UnboundedPreceding => "UNBOUNDED PRECEDING",
        WindowBorderType::UnboundedFollowing => "UNBOUNDED FOLLOWING",
    });
}

/// `Query_block::print_update_list`
fn print_update_list(p: &mut Printer, change: &DataChange) {
    let pairs = change.update_field_list.iter().zip(&change.update_value_list);
    for (i, (&column, &value)) in pairs.enumerate() {
        p.text(if i > 0 { "," } else { "" });
        p.item(column);
        p.text(" = ");
        let query_type = p.query_type;
        p.query_type &= !QT_NO_DATA_EXPANSION;
        p.item(value);
        p.query_type = query_type;
    }
}
