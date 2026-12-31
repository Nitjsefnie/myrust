// Copyright (c) 2001, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_union.cc (Query_expression::execute, ExecuteIteratorQuery), sql/item_subselect.cc (exec).

//! Runs an optimized statement.

use crate::iterators::RowIterator;
use crate::{Lex, QueryResult, UNCACHEABLE_DEPENDENT};
use errors::ER_SUBQUERY_NO_1_ROW;
use item::{EvalContext, ExprServices, ItemId, ItemKind, Items, OpenTables, QueryExpressionId, SubselectKind, Val};
use protocol::{SEND_EOF, SEND_NUM_ROWS};
use session::{Reported, Thd};
use std::cell::RefCell;

/// The running statement: the iterators of its queries, each made when it is first needed.
pub struct Executor<'a> {
    lex: &'a Lex,
    /// `m_root_iterator` of each query expression. It is taken out while it runs.
    roots: RefCell<Vec<Option<Box<dyn RowIterator>>>>,
}

impl<'a> Executor<'a> {
    pub fn new(lex: &'a Lex) -> Executor<'a> {
        Executor {
            lex,
            roots: RefCell::default(),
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
            let block = self.lex[expression].query_blocks[0];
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
        let block = self.lex[expression].query_blocks[0];
        let fields = &self.lex[block].fields;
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

impl ExprServices for Executor<'_> {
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
        let block = self.lex[query].query_blocks[0];
        let mut found = false;
        match subselect.kind {
            SubselectKind::SingleRow => {
                let mut values = Vec::new();
                self.each_row(cx, query, &mut |cx| {
                    if found {
                        return Err(cx.thd.my_error(ER_SUBQUERY_NO_1_ROW, &[]));
                    }
                    for &field in self.lex[block].fields.iter().filter(|&&f| !items[f].base.hidden) {
                        values.push(cx.val_native(field)?);
                    }
                    found = true;
                    Ok(true)
                })?;
                if !found {
                    values.resize(subselect.columns as usize, item::CachedValue::Null);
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
                let what = "IN, ANY, SOME and ALL with a subquery".into();
                return Err(cx.thd.my_error(errors::ER_NOT_SUPPORTED_YET, &[what]));
            }
        }
        // One that depends on the row around it is executed again for the next one.
        subselect.assigned.set(self.lex[query].uncacheable == 0);
        debug_assert!(self.lex[query].uncacheable & UNCACHEABLE_DEPENDENT == 0 || !subselect.assigned.get());
        Ok(found)
    }

    fn call_function(&self, cx: &mut EvalContext, _: ItemId) -> Val<()> {
        Err(cx
            .thd
            .my_error(errors::ER_NOT_SUPPORTED_YET, &["a stored function".into()]))
    }
}
