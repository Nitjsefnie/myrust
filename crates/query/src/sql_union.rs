// Copyright (c) 2001, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_union.cc (Query_expression::execute, ExecuteIteratorQuery), sql/item_subselect.cc (exec).

//! Runs an optimized statement.

use crate::iterators::{RowIterator, SavedRows};
use crate::{Lex, QueryResult, UNCACHEABLE_DEPENDENT};
use errors::ER_SUBQUERY_NO_1_ROW;
use item::{
    CachedValue, EvalContext, ExprServices, ItemId, ItemKind, Items, OpenTables, QueryExpressionId, SubselectKind, Val,
};
use protocol::{SEND_EOF, SEND_NUM_ROWS};
use session::{Reported, Thd};
use std::cell::RefCell;
use std::collections::HashMap;

/// The running statement: the iterators of its queries, each made when it is first needed.
pub struct Executor<'a> {
    lex: &'a Lex,
    /// `m_root_iterator` of each query expression. It is taken out while it runs.
    roots: RefCell<Vec<Option<Box<dyn RowIterator>>>>,
    /// The rows of subqueries that IN, ANY and ALL compare with, where they stay the same.
    kept_rows: RefCell<HashMap<QueryExpressionId, (SavedRows, Vec<Vec<u8>>)>>,
}

impl<'a> Executor<'a> {
    pub fn new(lex: &'a Lex) -> Executor<'a> {
        Executor {
            lex,
            roots: RefCell::default(),
            kept_rows: RefCell::default(),
        }
    }

    fn take_root(&self, tables: &OpenTables, expression: QueryExpressionId) -> Box<dyn RowIterator> {
        let place = expression.0 as usize;
        let mut roots = self.roots.borrow_mut();
        if roots.len() <= place {
            roots.resize_with(place + 1, || None);
        }
        roots[place].take().unwrap_or_else(|| {
            let path = self.lex[expression].root_access_path.as_ref();
            let block = self.lex.global_parameters(expression);
            path.expect("the query was optimized")
                .create_iterator(self.lex, tables, block)
        })
    }

    fn put_root(&self, expression: QueryExpressionId, root: Box<dyn RowIterator>) {
        self.roots.borrow_mut()[expression.0 as usize] = Some(root);
    }

    /// `Query_expression::execute`: the statement's own query.
    pub fn execute(
        &self,
        thd: &mut Thd,
        items: &Items,
        tables: &mut OpenTables,
        result: &mut dyn QueryResult,
    ) -> Result<(), Reported> {
        let expression = self.lex.unit.expect("the statement has a query");
        let fields = self.lex.get_field_list(expression);
        result.start_execution(thd)?;
        result.send_result_set_metadata(thd, items, fields, SEND_NUM_ROWS | SEND_EOF)?;
        thd.da().current_row_for_condition = 1;
        let mut root = self.take_root(tables, expression);
        let cx = &mut EvalContext {
            thd,
            items,
            tables,
            services: self,
        };
        let done = self.send_rows(cx, &mut *root, fields, result);
        // What the destructors of the iterators do.
        for table in cx.tables.tables.iter_mut().flatten() {
            let _ = table.ha_index_or_rnd_end();
            table.set_keyread(false);
        }
        done?;
        result.send_eof(cx.thd)
    }

    fn send_rows(
        &self,
        cx: &mut EvalContext,
        root: &mut dyn RowIterator,
        fields: &[ItemId],
        result: &mut dyn QueryResult,
    ) -> Result<(), Reported> {
        root.init(cx)?;
        let mut send_records = 0;
        while root.read(cx)? {
            cx.thd.check_error()?;
            cx.thd.check_killed()?;
            send_records += 1;
            result.send_data(cx, fields)?;
            cx.thd.da().current_row_for_condition += 1;
            if result.is_done() {
                break;
            }
        }
        cx.thd.check_error()?;
        cx.thd.current_found_rows = send_records + root.skipped_rows();
        Ok(())
    }

    /// The rows of a subquery, each given to `row`, until that returns `false`.
    fn each_row(
        &self,
        cx: &mut EvalContext,
        expression: QueryExpressionId,
        row: &mut dyn FnMut(&mut EvalContext) -> Result<bool, Reported>,
    ) -> Result<(), Reported> {
        let mut root = self.take_root(cx.tables, expression);
        // It is put back after an error, too: a handler may make the error a warning, and the subquery is asked again.
        let mut run = || {
            root.init(cx)?;
            while root.read(cx)? {
                cx.thd.check_error()?;
                cx.thd.check_killed()?;
                if !row(cx)? {
                    break;
                }
            }
            cx.thd.check_error()
        };
        let result = run();
        self.put_root(expression, root);
        result
    }
}

impl Executor<'_> {
    /// Compares the left operand of IN, ANY or ALL with the rows of the subquery until one decides: the first that gives `decides`. Without
    /// one the answer is the other value, or unknown if a NULL was among them.
    /// shortcut: what MySQL does by in-to-exists, materialization or a semijoin; port item_subselect.cc for its plans and their speed.
    fn compare_with_rows(
        &self,
        cx: &mut EvalContext,
        query: QueryExpressionId,
        comparisons: &[ItemId],
        decides: bool,
    ) -> Val<bool> {
        let mut unknown = false;
        let mut decided = false;
        let mut compare = |cx: &mut EvalContext| {
            let mut of_row = Some(true);
            for &comparison in comparisons {
                match cx.val_bool(comparison)? {
                    Some(true) => {}
                    Some(false) => {
                        of_row = Some(false);
                        break;
                    }
                    None => of_row = None,
                }
            }
            unknown |= of_row.is_none();
            decided = of_row == Some(decides);
            Ok(!decided)
        };
        // What an aggregate has gathered is in no row of a table.
        let has_sums = self.lex[query].query_blocks.iter().any(|&b| {
            let join = self.lex[b].join.as_ref();
            join.is_some_and(|j| !j.sum_funcs.is_empty())
        });
        if has_sums || self.lex[query].uncacheable != 0 {
            self.each_row(cx, query, &mut compare)?;
        } else {
            // It is taken out while the rows are compared, since the left operand may be a subquery, too.
            let known = self.kept_rows.borrow_mut().remove(&query);
            let (saved, rows) = match known {
                Some(known) => known,
                None => {
                    let path = self.lex[query]
                        .root_access_path
                        .as_ref()
                        .expect("the query was optimized");
                    let saved = SavedRows::new(path.collect_tables(self.lex, cx.tables));
                    let mut rows = Vec::new();
                    self.each_row(cx, query, &mut |cx| {
                        rows.push(saved.store(cx));
                        Ok(true)
                    })?;
                    (saved, rows)
                }
            };
            let result = rows.iter().try_for_each(|row| {
                saved.load(cx, row);
                match compare(cx) {
                    Ok(true) => Ok(()),
                    Ok(false) => Err(None),
                    Err(e) => Err(Some(e)),
                }
            });
            self.kept_rows.borrow_mut().insert(query, (saved, rows));
            if let Err(Some(e)) = result {
                return Err(e);
            }
        }
        Ok(if decided {
            Some(decides)
        } else {
            (!unknown).then_some(!decides)
        })
    }
}

impl ExprServices for Executor<'_> {
    fn pfs_thread_id(&self, processlist_id: i64) -> Option<i64> {
        psi::find_session(processlist_id as u64).map(|thread| thread.thread_internal_id as i64)
    }
    /// `Item_subselect::exec` with the query results that belong to it (`Query_result_scalar_subquery`,
    /// `Query_result_exists_subquery`).
    fn exec_subquery(&self, cx: &mut EvalContext, query: QueryExpressionId, item: ItemId) -> Result<bool, Reported> {
        cx.thd.check_error()?;
        cx.thd.check_killed()?;
        let items = cx.items;
        let ItemKind::Subselect(subselect) = &items[item].kind else {
            unreachable!("the caller has a subquery");
        };
        subselect.row.borrow_mut().clear();
        let mut found = false;
        match subselect.kind {
            SubselectKind::SingleRow => {
                let mut values = Vec::new();
                self.each_row(cx, query, &mut |cx| {
                    if found {
                        return Err(cx.thd.my_error(ER_SUBQUERY_NO_1_ROW, &[]));
                    }
                    for &field in self
                        .lex
                        .get_field_list(query)
                        .iter()
                        .filter(|&&f| !items[f].base.hidden)
                    {
                        values.push(cx.val_native(field)?);
                    }
                    found = true;
                    Ok(true)
                })?;
                if !found {
                    values.resize(subselect.columns as usize, item::CachedValue::Null);
                }
                for (&column, value) in subselect.comparisons.iter().zip(&values) {
                    if let ItemKind::Cache(cache) = &items[column].kind {
                        *cache.value.borrow_mut() = Some(value.clone());
                    }
                }
                *subselect.row.borrow_mut() = values;
            }
            SubselectKind::Exists { negated } => {
                self.each_row(cx, query, &mut |_| {
                    found = true;
                    Ok(false)
                })?;
                let value = (found != negated) as i64;
                *subselect.row.borrow_mut() = vec![item::CachedValue::Int(value)];
            }
            SubselectKind::In { .. } | SubselectKind::AllAny { .. } => {
                for left in items.children(item) {
                    cx.bring_value(left)?;
                }
                let is_all = matches!(subselect.kind, SubselectKind::AllAny { all: true, .. });
                let negated = matches!(subselect.kind, SubselectKind::In { negated: true, .. });
                let decided = self.compare_with_rows(cx, query, &subselect.comparisons, !is_all)?;
                let value = decided.map(|v| v != negated);
                *subselect.row.borrow_mut() = vec![value.map_or(CachedValue::Null, |v| CachedValue::Int(v.into()))];
                found = true;
                // The left operand may be another one the next time.
                return Ok(found);
            }
        }
        // One that depends on the row around it is executed again for the next one.
        subselect.assigned.set(self.lex[query].uncacheable == 0);
        debug_assert!(self.lex[query].uncacheable & UNCACHEABLE_DEPENDENT == 0 || !subselect.assigned.get());
        Ok(found)
    }

    fn print_subquery(&self, p: &mut item::Printer, item: ItemId, s: &item::ItemSubselect) {
        self.lex.print_subquery(p, item, s);
    }
}
