// Copyright (c) 2011, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/opt_explain.cc, sql/opt_explain_traditional.cc.

//! EXPLAIN FORMAT=TRADITIONAL: a row for each table of the plan, read from `Join` and `JoinTab`.
//! Not here: FORMAT=TREE and JSON, EXPLAIN ANALYZE, statements that change rows, what semijoins and index merge say.

use crate::range_optimizer::QuickRange;
use crate::sql_lex::*;
use crate::sql_opt_exec_shared::{JoinCache, JoinTab, JoinType, QuickType};
use crate::{Join, SortProperty, UNCACHEABLE_DEPENDENT};
use item::{ItemId, ItemKind, Items, OpenTables, QueryBlockId, QueryExpressionId};

/// One row; the columns are those of the answer.
#[derive(Clone, Debug, Default)]
pub struct ExplainRow {
    pub id: Option<u64>,
    pub select_type: &'static str,
    pub table: Option<String>,
    pub join_type: Option<&'static str>,
    pub possible_keys: Option<String>,
    pub key: Option<String>,
    pub key_len: Option<String>,
    pub reference: Option<String>,
    pub rows: Option<u64>,
    pub filtered: Option<f64>,
    pub extra: Option<String>,
}

struct Explain<'a> {
    lex: &'a Lex,
    items: &'a Items,
    tables: &'a OpenTables,
    rows: Vec<ExplainRow>,
}

fn text(name: &[u8]) -> String {
    String::from_utf8_lossy(name).into_owned()
}

/// `join_type_str`
fn join_type_text(t: JoinType) -> &'static str {
    match t {
        JoinType::Unknown => "UNKNOWN",
        JoinType::System => "system",
        JoinType::Const => "const",
        JoinType::EqRef => "eq_ref",
        JoinType::Ref => "ref",
        JoinType::All => "ALL",
        JoinType::Range => "range",
        JoinType::IndexScan => "index",
        JoinType::Ft => "fulltext",
        JoinType::RefOrNull => "ref_or_null",
        JoinType::IndexMerge => "index_merge",
    }
}

/// The rows for the statement's query, once it is optimized.
pub fn explain_traditional(lex: &Lex, items: &Items, tables: &OpenTables) -> Vec<ExplainRow> {
    let mut e = Explain {
        lex,
        items,
        tables,
        rows: Vec::new(),
    };
    let unit = lex.unit.expect("the statement has a query");
    let has_inner = lex.query_blocks.iter().any(|b| !b.inner_query_expressions.is_empty());
    let first = match lex.is_simple(unit) && !has_inner {
        true => "SIMPLE",
        false => "PRIMARY",
    };
    e.query(unit, first);
    e.rows
}

impl Explain<'_> {
    /// `explain_query_term` of the whole: the operands, each with the queries in it, then the result of the set operation.
    fn query(&mut self, expression: QueryExpressionId, first: &'static str) {
        let term = self.lex[expression]
            .query_term
            .expect("the query expression is complete");
        self.term(term, first, &mut true);
    }

    fn term(&mut self, term: QueryTermId, first: &'static str, is_first: &mut bool) {
        let t = &self.lex[term];
        if t.term_type == QueryTermType::QueryBlock {
            let depends = self.lex[t.query_block].uncacheable & UNCACHEABLE_DEPENDENT != 0;
            let select_type = match (std::mem::take(is_first), depends) {
                (true, _) => first,
                (false, true) => "DEPENDENT UNION",
                (false, false) => "UNION",
            };
            self.block(t.query_block, select_type);
            return;
        }
        for &child in &t.children {
            self.term(child, first, is_first);
        }
        if !t.is_materialized {
            return;
        }
        let ids: Vec<_> = (t.children.iter())
            .map(|&c| self.lex[self.lex[c].query_block].select_number.to_string())
            .collect();
        let (name, select_type) = match t.term_type {
            QueryTermType::Union => ("union", "UNION RESULT"),
            QueryTermType::Intersect => ("intersect", "INTERSECT RESULT"),
            QueryTermType::Except => ("except", "EXCEPT RESULT"),
            _ => ("unary", "UNARY RESULT"),
        };
        let sorts = self.lex[t.query_block].join.as_ref().is_some_and(|j| self.sorts(j));
        self.rows.push(ExplainRow {
            id: Some(self.lex[t.query_block].select_number.into()),
            select_type,
            table: Some(format!("<{name}{}>", ids.join(","))),
            join_type: Some("ALL"),
            extra: Some(
                if sorts {
                    "Using temporary; Using filesort"
                } else {
                    "Using temporary"
                }
                .into(),
            ),
            ..Default::default()
        });
    }

    fn sorts(&self, join: &Join) -> bool {
        join.explain_flags
            .iter()
            .any(|(_, p)| *p == SortProperty::UsingFilesort)
    }

    fn block(&mut self, block: QueryBlockId, select_type: &'static str) {
        let b = &self.lex[block];
        let row = ExplainRow {
            id: Some(b.select_number.into()),
            select_type,
            ..Default::default()
        };
        let join = b.join.as_ref().expect("the query was optimized");
        let message = match join.zero_result_cause {
            Some(cause) => Some(cause),
            None if join.tabs.is_empty() => Some("No tables used"),
            None => None,
        };
        if let Some(message) = message {
            self.rows.push(ExplainRow {
                extra: Some(message.into()),
                ..row
            });
        } else {
            for i in 0..join.primary_tables {
                let tab = self.table(join, i, &row);
                self.rows.push(tab);
            }
        }
        for &inner in &b.inner_query_expressions {
            let e = &self.lex[inner];
            let depends = e.uncacheable & UNCACHEABLE_DEPENDENT != 0;
            let select_type = match (e.derived_table.is_some(), depends, e.uncacheable != 0) {
                (true, true, _) => "DEPENDENT DERIVED",
                (true, ..) => "DERIVED",
                (_, true, _) => "DEPENDENT SUBQUERY",
                (_, _, true) => "UNCACHEABLE SUBQUERY",
                _ => "SUBQUERY",
            };
            self.query(inner, select_type);
        }
    }

    fn table(&self, join: &Join, i: usize, row: &ExplainRow) -> ExplainRow {
        let tab = &join.tabs[join.best_ref[i]];
        let id = tab.table();
        let t = &self.lex[id];
        let share = &self.tables[id].share;
        let mut row = row.clone();
        row.table = Some(match t.derived.filter(|_| t.uses_materialization()) {
            Some(query) => {
                let first = self.lex[query].query_blocks[0];
                format!("<derived{}>", self.lex[first].select_number)
            }
            None => text(&t.alias),
        });
        let is_const = matches!(tab.join_type, JoinType::Const | JoinType::System);
        row.join_type = Some(join_type_text(tab.join_type));
        let names = |keys: u64| {
            let named = share.keys.iter().enumerate().filter(|(i, _)| keys >> i & 1 != 0);
            named.map(|(_, k)| k.name.as_str()).collect::<Vec<_>>().join(",")
        };
        row.possible_keys = Some(names(tab.keys)).filter(|n| !n.is_empty());
        let mut used_key = None;
        if tab.lookup.key_parts > 0 {
            used_key = tab.lookup.key.map(|k| (k, tab.lookup.key_length));
            row.reference = Some(self.reference(tab)).filter(|r| !r.is_empty());
        } else if tab.join_type == JoinType::IndexScan {
            used_key = Some((tab.index, share.keys[tab.index as usize].key_length));
        } else if let Some(range) = tab.index_range().filter(|_| tab.use_quick != QuickType::DynamicRange) {
            let length = |r: &QuickRange| r.min_key.len().max(r.max_key.len()) as u32;
            used_key = Some((range.index, range.ranges.iter().map(length).max().unwrap_or(0)));
        }
        if let Some((key, length)) = used_key {
            row.key = Some(share.keys[key as usize].name.clone());
            row.key_len = Some(length.to_string());
        }
        let (rows, filtered) = match &tab.position {
            Some(p) if !is_const && p.rows_fetched > 0.0 => (p.rows_fetched as u64, 100.0 * f64::from(p.filter_effect)),
            Some(_) if !is_const => (0, 0.0),
            _ => (1, 100.0),
        };
        (row.rows, row.filtered) = (Some(rows), Some(filtered));
        row.extra = Some(self.extra(join, i, used_key.map(|k| k.0))).filter(|e| !e.is_empty());
        row
    }

    /// The columns and constants a key is looked up with.
    fn reference(&self, tab: &JoinTab) -> String {
        let of_part = |(item, copy): (&ItemId, bool)| {
            let real = self.items.real_item(*item);
            match &self.items[real].kind {
                _ if !copy || self.items[*item].base.const_for_execution() => "const".into(),
                ItemKind::Field(f) => {
                    let part = |n: &Option<Box<[u8]>>| n.as_deref().map(text).filter(|n| !n.is_empty());
                    let names = [part(&f.ident.db_name), part(&f.ident.table_name)];
                    let names = names.into_iter().flatten().chain([text(&f.ident.field_name)]);
                    names.collect::<Vec<_>>().join(".")
                }
                _ => "func".into(),
            }
        };
        let lookup = &tab.lookup;
        let copies = lookup
            .key_copy
            .iter()
            .map(|c| c.is_some())
            .chain(std::iter::repeat(true));
        let parts = lookup.items.iter().zip(copies).map(of_part);
        parts.collect::<Vec<String>>().join(",")
    }

    fn extra(&self, join: &Join, i: usize, key: Option<u32>) -> String {
        let tab = &join.tabs[join.best_ref[i]];
        let id = tab.table();
        let mut extra: Vec<String> = Vec::new();
        if tab.use_quick == QuickType::DynamicRange {
            extra.push(format!("Range checked for each record (index map: 0x{:X})", tab.keys));
        } else if tab.condition.is_some() {
            extra.push("Using where".into());
        }
        if join.not_exists_optimize.contains(&id) && tab.first_inner.is_some() {
            extra.push("Not exists".into());
        }
        let reversed = tab.reversed_access || tab.index_range().is_some_and(|r| r.reverse);
        if reversed {
            extra.push("Backward index scan".into());
        }
        if key.is_some_and(|k| self.lex[id].covering_keys >> k & 1 != 0) && !self.lex[id].uses_materialization() {
            extra.push("Using index".into());
        }
        if self.lex[id].table_function.is_some() {
            extra.push("Table function: json_table".into());
            extra.push("Using temporary".into());
        }
        if i == join.const_tables {
            let has = |p: SortProperty| join.explain_flags.iter().any(|(_, q)| *q == p);
            if has(SortProperty::UsingTmptable) {
                extra.push("Using temporary".into());
            }
            if has(SortProperty::UsingFilesort) {
                extra.push("Using filesort".into());
            }
        }
        if tab.not_used_in_distinct && i > join.const_tables {
            extra.push("Distinct".into());
        }
        if tab.use_join_cache == JoinCache::Bnl {
            extra.push("Using join buffer (hash join)".into());
        }
        extra.join("; ")
    }
}
