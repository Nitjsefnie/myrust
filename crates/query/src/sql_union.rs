// Copyright (c) 2001, 2026, Oracle and/or its affiliates.
// Ported from MySQL 9.7.4, sql/sql_union.cc (Query_expression::execute, ExecuteIteratorQuery), sql/item_subselect.cc (exec).

//! Runs an optimized statement.

use crate::item_buff::{CachedItem, update_item_cache_if_changed};
use crate::iterators::RowIterator;
use crate::range_optimizer::{RangeContext, RangeOptimizer, RangeRequest, RangeResult};
use crate::status_variables::collect_status_variables;
use crate::{
    AccessPath, HA_POS_ERROR, Lex, OrderDirection, QueryResult, QuickStats, SubqueryEngine, UNCACHEABLE_DEPENDENT,
};
use errors::{ER_SUBQUERY_NO_1_ROW, HaError};
use handler::{HA_STATS_RECORDS_IS_EXACT, HA_STATUS_VARIABLE, Inited, RkeyFunction};
use item::{
    CachedValue, EvalContext, ExprServices, ItemId, ItemKind, ItemSubselect, Items, MaxMin, OpenTables, QueryBlockId,
    QueryExpressionId, SubselectKind, TableId, Val,
};
use protocol::{SEND_EOF, SEND_NUM_ROWS};
use session::{Reported, Thd};
use std::any::Any;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

/// The running statement: the iterators of its queries, each made when it is first needed.
pub struct Executor<'a> {
    lex: &'a Lex,
    /// `m_root_iterator` of each query expression. It is taken out while it runs.
    roots: RefCell<Vec<Option<Box<dyn RowIterator>>>>,
    /// The subqueries of IN whose rows were put into a table.
    in_tables: RefCell<HashMap<QueryExpressionId, InTable>>,
    /// `is_executed`: the queries whose plans were counted.
    executed: RefCell<HashSet<QueryExpressionId>>,
}

/// What `subselect_hash_sj_engine` and the cache of the left operand know.
struct InTable {
    left: Vec<CachedItem>,
    /// What came of it the last time.
    value: Option<bool>,
    has_rows: bool,
    /// `mat_table_has_nulls`
    has_nulls: Option<bool>,
}

/// Whether the materialized table has a row: what the engine knows, or what reading it says.
fn has_rows(cx: &mut EvalContext, id: TableId) -> Result<bool, Reported> {
    let (thd, table) = (&mut *cx.thd, &mut cx.tables[id]);
    let found = table.info(thd, HA_STATUS_VARIABLE).and_then(|()| {
        if table.state.cached_table_flags & HA_STATS_RECORDS_IS_EXACT != 0 {
            return Ok(table.file.stats().records != 0);
        }
        table.ha_index_or_rnd_end()?;
        table.ha_rnd_init(thd, true)?;
        let found = match table.ha_rnd_next(thd) {
            Err(HaError::END_OF_FILE) => false,
            read => read.map(|()| true)?,
        };
        table.ha_index_or_rnd_end()?;
        Ok(found)
    });
    found.map_err(|e| cx.tables[id].print_error(cx.thd, e))
}

fn bool_value(value: Option<bool>) -> CachedValue {
    value.map_or(CachedValue::Null, |v| CachedValue::Int(v.into()))
}

impl<'a> Executor<'a> {
    pub fn new(lex: &'a Lex) -> Executor<'a> {
        Executor {
            lex,
            roots: RefCell::default(),
            in_tables: RefCell::default(),
            executed: RefCell::default(),
        }
    }

    fn take_root(&self, tables: &OpenTables, expression: QueryExpressionId) -> Box<dyn RowIterator> {
        let place = expression.0 as usize;
        let mut roots = self.roots.borrow_mut();
        if roots.len() <= place {
            roots.resize_with(place + 1, || None);
        }
        roots[place].take().unwrap_or_else(|| {
            let e = &self.lex[expression];
            let path = e.materialized_path.as_deref().or(e.root_access_path.as_ref());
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
        self.count_plan(thd, expression);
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

    /// The plan of a query that runs for the first time. UPDATE and DELETE of one table have none in their `JOIN`, and do not count.
    fn count_plan(&self, thd: &mut Thd, expression: QueryExpressionId) {
        let e = &self.lex[expression];
        let of_join = self.lex[e.query_blocks[0]].join.as_ref();
        let of_join = of_join.and_then(|join| join.root_access_path.as_ref());
        if let Some(of_join) = of_join
            && self.executed.borrow_mut().insert(expression)
        {
            // A subquery that is a lookup has no path of its own any more.
            let path = e.root_access_path.as_ref().unwrap_or(of_join);
            collect_status_variables(self.lex, thd, path, self.lex.global_parameters(expression));
        }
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
    /// `ExecuteExistsQuery`: whether there is a row.
    fn has_row(&self, cx: &mut EvalContext, query: QueryExpressionId) -> Result<bool, Reported> {
        let mut found = false;
        self.count_plan(cx.thd, query);
        self.each_row(cx, query, &mut |_| {
            found = true;
            Ok(false)
        })?;
        Ok(found)
    }

    /// `Item_in_optimizer::val_int`: the value of IN, ALL and ANY before what the predicate says about it.
    fn value_of_in(
        &self,
        cx: &mut EvalContext,
        query: QueryExpressionId,
        left: ItemId,
        s: &ItemSubselect,
    ) -> Val<bool> {
        let items = cx.items;
        cx.bring_value(left)?;
        let mut nulls = Vec::with_capacity(s.left_caches.len());
        for (i, &slot) in s.left_caches.iter().enumerate() {
            let cache = &items[items.slot(slot)];
            let value = cx.value_to_cache(items.element_index(left, i), &cache.base)?;
            nulls.push(matches!(value, CachedValue::Null));
            if let ItemKind::Cache(c) = &cache.kind {
                *c.value.borrow_mut() = Some(value);
            }
        }
        cx.thd.check_error()?;
        if !nulls.contains(&true) {
            return self.find_left(cx, query, left, s);
        }
        if !s.process_nulls() {
            return Ok(None);
        }
        let all_null = !nulls.contains(&false);
        if all_null
            && !s.dependent_before
            && let Some(is_null) = s.result_for_null.get()
        {
            return Ok((!is_null).then_some(false));
        }
        for (guard, null) in s.guards.iter().zip(nulls) {
            guard.set(!null);
        }
        let value = self.find_left(cx, query, left, s);
        s.guards.iter().for_each(|guard| guard.set(true));
        // A row that the other columns match leaves it open.
        let value = value?.filter(|&found| !found);
        if all_null {
            s.result_for_null.set(Some(value.is_none()));
        }
        Ok(value)
    }

    /// `Item_in_subselect::val_bool_naked`
    fn find_left(&self, cx: &mut EvalContext, query: QueryExpressionId, left: ItemId, s: &ItemSubselect) -> Val<bool> {
        if self.lex[query].engine.as_ref().is_some_and(|e| e.is_hash) {
            return self.find_in_table(cx, query, left, s);
        }
        s.was_null.set(false);
        let found = self.has_row(cx, query)?;
        Ok((found || !s.was_null.get()).then_some(found))
    }

    /// `subselect_hash_sj_engine::exec`, with the value of the last time while the left operand stays the same.
    fn find_in_table(
        &self,
        cx: &mut EvalContext,
        query: QueryExpressionId,
        left: ItemId,
        s: &ItemSubselect,
    ) -> Val<bool> {
        let engine = self.lex[query].engine.as_ref().expect("the caller looked");
        let known = self.in_tables.borrow_mut().remove(&query);
        let is_first = known.is_none();
        let mut state = known.unwrap_or_else(|| InTable {
            left: (0..s.left_caches.len())
                .map(|i| CachedItem::new(cx.items.element_index(left, i)))
                .collect(),
            value: None,
            has_rows: true,
            has_nulls: None,
        });
        let changed = update_item_cache_if_changed(&mut state.left, cx)?.is_some();
        let result = self.look_up(cx, query, engine, &mut state, is_first, changed || is_first);
        self.in_tables.borrow_mut().insert(query, state);
        result
    }

    fn look_up(
        &self,
        cx: &mut EvalContext,
        query: QueryExpressionId,
        engine: &SubqueryEngine,
        state: &mut InTable,
        is_first: bool,
        changed: bool,
    ) -> Val<bool> {
        if !changed {
            return Ok(state.value);
        }
        if is_first {
            let mut root = self.take_root(cx.tables, query);
            let filled = root.init(cx);
            self.put_root(query, root);
            filled?;
            state.has_rows = has_rows(cx, engine.table)?;
        }
        if !state.has_rows {
            state.value = Some(false);
            return Ok(state.value);
        }
        if cx.is_null(engine.lookup.items[0])? {
            // Who asks makes unknown of it.
            state.value = Some(true);
            return Ok(state.value);
        }
        let found = self.has_row(cx, query)?;
        state.value = Some(found);
        if let Some(at) = engine.lookup.null_ref_key.filter(|_| !found) {
            let has_nulls = match state.has_nulls {
                Some(known) => known,
                None => {
                    let mut key = engine.lookup.key_buff.buf.to_vec();
                    key[at as usize] = 1;
                    let table = &mut cx.tables[engine.table];
                    let range = table.share.clone().keys[0].range(&key, 1, RkeyFunction::ReadKeyExact);
                    let read = match table.state.inited {
                        Inited::None => table.ha_index_init(cx.thd, 0, false),
                        _ => Ok(()),
                    };
                    read.and_then(|()| table.ha_index_read(cx.thd, range)).is_ok()
                }
            };
            state.has_nulls = Some(has_nulls);
            if has_nulls {
                state.value = None;
            }
        }
        Ok(state.value)
    }

    /// `Query_result_max_min_subquery::send_data`: whether `new` takes the place of `old`.
    fn is_better(&self, cx: &EvalContext, field: ItemId, how: MaxMin, new: &CachedValue, old: &CachedValue) -> bool {
        use CachedValue::*;
        let order = match (new, old) {
            (Null, _) | (_, Null) => {
                let of = if how.ignore_nulls { new } else { old };
                return !matches!(of, Null);
            }
            (Int(a), Int(b)) => a.cmp(b),
            (Real(a), Real(b)) => a.total_cmp(b),
            (Decimal(a), Decimal(b)) => mysys::my_decimal::my_decimal_cmp(a, b),
            (String(a), String(b)) => strings::sortcmp(a, b, cx.items[field].base.collation.collation).cmp(&0),
            (Date(a), Date(b)) => a.for_comparison().cmp(&b.for_comparison()),
            (Time(a), Time(b)) => a.for_comparison().cmp(&b.for_comparison()),
            (Datetime(a), Datetime(b)) => mysys::my_time::my_time_compare(a, b),
            _ => return false,
        };
        order == if how.is_max { Ordering::Greater } else { Ordering::Less }
    }
}

/// What reads a range: `None` if no row is in it.
pub(crate) type RangeOfRow = Option<Box<dyn RowIterator>>;

impl ExprServices for Executor<'_> {
    fn range_of_row(&self, cx: &mut EvalContext, block: QueryBlockId, tab: usize) -> Result<Box<dyn Any>, Reported> {
        let lex = self.lex;
        let j = lex[block].join.as_ref().expect("it was optimized");
        let t = &j.tabs[tab];
        let request = RangeRequest {
            tab,
            keys_to_use: t.keys,
            prev_tables: j.found_const_table_map,
            read_tables: t.prefix_tables & !t.added_tables,
            limit: HA_POS_ERROR,
            force_quick_range: false,
            direction: OrderDirection::NotRelevant,
        };
        let mut ranges = RangeOptimizer {
            r: RangeContext::Running { cx, lex },
            j,
            block,
            quick: QuickStats::default(),
            needed_reg: 0,
        };
        let path = match ranges.test_quick_select(request, t.condition)? {
            RangeResult::Impossible => return Ok(Box::new(RangeOfRow::None)),
            RangeResult::None => AccessPath::table_scan(t.table()),
            RangeResult::Path(path) => *path,
        };
        cx.thd.check_error()?;
        let rows: RangeOfRow = Some(path.create_iterator(lex, cx.tables, block));
        Ok(Box::new(rows))
    }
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
                self.count_plan(cx.thd, query);
                self.each_row(cx, query, &mut |cx| {
                    if let Some(how) = subselect.max_min {
                        let mut fields = self.lex.get_field_list(query).iter();
                        let field = *fields.find(|&&f| !items[f].base.hidden).expect("it has a column");
                        let new = cx.val_native(field)?;
                        if !found || self.is_better(cx, field, how, &new, &values[0]) {
                            values = vec![new];
                        }
                        found = true;
                        return Ok(true);
                    }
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
                subselect.has_rows.set(found);
                if !found {
                    values.resize(subselect.columns as usize, item::CachedValue::Null);
                }
                for (&column, value) in subselect.columns_of_row.iter().zip(&values) {
                    if let ItemKind::Cache(cache) = &items[column].kind {
                        *cache.value.borrow_mut() = Some(value.clone());
                    }
                }
                *subselect.row.borrow_mut() = values;
            }
            SubselectKind::Exists => {
                let value = subselect.return_value(Some(self.has_row(cx, query)?));
                *subselect.row.borrow_mut() = vec![bool_value(value)];
                found = true;
            }
            SubselectKind::In { left } | SubselectKind::AllAny { left, .. } => {
                let value = subselect.return_value(self.value_of_in(cx, query, left, subselect)?);
                *subselect.row.borrow_mut() = vec![bool_value(value)];
                found = true;
                if self.lex[query].engine.is_some() {
                    return Ok(found);
                }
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
